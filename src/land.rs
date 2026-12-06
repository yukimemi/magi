//! Landing the winner: watch the pull request, fix what it complains about,
//! and merge it.
//!
//! Opening the pull request used to be where magi stopped and the operator
//! started: watch the checks, read what the review bots found, push a fix,
//! wait again, merge. That loop is mechanical, it takes an hour of wall-clock
//! time per pull request, and doing it by hand six times in one session is how
//! a queue that drains unattended stops being unattended. So it lives here.
//!
//! # Shape
//!
//! [`PrState`] is one observation of a pull request and [`decide`] is the whole
//! policy as a *pure* function of it. Nothing in [`decide`] talks to `gh`,
//! which is what makes "green with an unresolved comment is a fix, not a merge"
//! an assertion in a test rather than a claim in a comment. [`land`] is the
//! only part that performs I/O: observe, decide, act, repeat.
//!
//! # What it refuses to do
//!
//! Merging is the one irreversible thing magi can do to a repository, so the
//! loop is built to stop rather than to guess:
//!
//! * A red pull request is never merged. When the budget runs out the pull
//!   request is left open with a comment naming what is still failing, because
//!   a magi that force-merges a red pull request is worse than one that stops.
//! * A pull request whose checks cannot be read at all (`gh` reported no
//!   rollup) is not merged either. Landing is for repositories with CI; with no
//!   signal there is nothing to be green.
//! * A pull request a human merged or closed underneath us is
//!   [`Step::Done`] - the person won, and their decision is not an error.
//!
//! # Why `--subject` is not optional
//!
//! A candidate branch holds one commit whose subject is
//! `magi: candidate A (uncommitted work)`, and `gh pr merge --squash` prefers a
//! single commit's message over the pull request title. Merging without
//! [`merge_argv`]'s explicit `--subject` therefore writes a `main` history that
//! says nothing about what landed. `AGENTS.md` records the trap; this module is
//! where it is prevented.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::agent::{self, Invocation, SeatState};
use crate::ask;
use crate::config::MergeMode;
use crate::git;
use crate::proc::Quiet as _;
use crate::prompt;
use crate::run::{
    ContestedHandoff, LandApproval, LandReruns, MergeOutcome, RunState, RunStatus, tail,
};

/// How often the pull request is re-read while its checks are still running.
///
/// Thirty seconds: a CI matrix takes minutes, so anything shorter is spent
/// entirely on `gh` invocations, and anything much longer adds latency to every
/// single round of a loop that already waits for agents.
pub const POLL: Duration = Duration::from_secs(30);

/// How long one wait may last before landing gives up on the checks finishing.
///
/// A workflow that has not settled in forty-five minutes is stuck on a runner
/// queue, a missing approval, or a hung job - none of which more polling fixes,
/// and all of which a person needs to see.
pub const WAIT_CEILING: Duration = Duration::from_secs(45 * 60);

/// How long the checks may stay unreadable before landing gives up on them.
///
/// GitHub registers a workflow run some seconds after the branch is pushed, so
/// immediately after a pull request is opened "no checks" and "no CI in this
/// repository" look identical. Measured on run 01c2: magi opened pull request
/// 22, read `unknown` four seconds later, refused to merge on a guess and
/// marked the run blocked - and every check on that pull request was green
/// minutes afterwards, with the whole competition then re-run from scratch for
/// a task that was already finished. Three minutes is well past the observed
/// registration delay and still bounded, so a repository that genuinely has no
/// checks costs one three-minute wait and then says so.
pub const CHECKS_GRACE: Duration = Duration::from_secs(3 * 60);

/// Bytes of failing log kept per check. The fixer needs the assertion and the
/// frame around it, not the forty thousand lines of `cargo` output above it.
const LOG_TAIL: usize = 4_000;

/// Failing checks whose logs are fetched. Beyond a handful the failures share a
/// cause, and fetching each one costs a `gh` round trip.
const MAX_LOGS: usize = 3;

/// Marker carried by every comment magi posts on a pull request.
///
/// Without it magi's own "still failing" comment is indistinguishable from a
/// reviewer's, and the next observation would hand magi's own prose to the
/// fixer as a finding.
pub const MARKER: &str = "<!-- magi:land -->";

/// Markers a bot puts in a comment to say that the comment is not a review.
///
/// CodeRabbit labels its own machinery in HTML comments - the trigger notice,
/// the walkthrough summary, the "thanks for using" footer - and its actual
/// findings arrive as *inline* review comments with a path and a line. Taking
/// the bot at its word is more honest than guessing from prose, and it is the
/// difference between a fix round that has something to fix and one that asks
/// an agent to act on a quota notice.
const NOT_A_REVIEW: [&str; 3] = [
    "skip review by coderabbit.ai",
    "summarize by coderabbit.ai",
    "<!-- tips_start -->",
];

/// Where a pull request is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrLifecycle {
    /// Still ours to land.
    Open,
    /// Already merged, by us or by a person.
    Merged,
    /// Closed without merging.
    Closed,
}

/// The aggregate verdict of a pull request's checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checks {
    /// At least one check has not finished.
    Pending,
    /// Every check passed (a skipped check counts as passed: the review
    /// workflow skips release and bot pull requests by design).
    Green,
    /// At least one check finished without passing.
    Red,
    /// Nothing readable - no rollup at all, or a status magi does not know.
    Unknown,
}

impl PrLifecycle {
    /// Stable lower-case name, as the API and the reports spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
}

impl Checks {
    /// Stable lower-case name, as the API and the reports spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Green => "green",
            Self::Red => "red",
            Self::Unknown => "unknown",
        }
    }
}

/// One outstanding review comment, human or bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewComment {
    /// Login of whoever wrote it.
    pub author: String,
    /// File it was left on, for inline review comments.
    pub path: Option<String>,
    /// Line it was left on, when the comment is inline and still anchored.
    pub line: Option<u64>,
    /// The comment itself, as written.
    pub body: String,
}

/// One observation of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrState {
    /// Pull request url, as `gh` reports it.
    pub url: String,
    /// Pull request number.
    pub number: u64,
    /// Open, merged, or closed.
    pub state: PrLifecycle,
    /// Aggregate check verdict.
    pub checks: Checks,
    /// Names of the checks that finished without passing.
    pub failing: Vec<String>,
    /// Comments that still want an answer, human and bot.
    pub review_comments: Vec<ReviewComment>,
    /// Whether the forge itself considers the failures blocking.
    pub blocking: Blocking,
}

/// Whether a failing check actually stands between the pull request and
/// `main`, according to the forge.
///
/// The rollup lists every check equally, so `coverage` going red on a
/// repository that deliberately does not require it looked exactly like a
/// broken build - and magi answered by spending a fix round on a change that
/// was fine. Pull request 37 had to be merged by hand for that reason: the
/// only red check was `editorconfig`, which was failing because the *action*
/// could not fetch its own binary, and which the repository does not require.
///
/// `mergeStateStatus` is where GitHub applies the required-check set, so it
/// is the one field that can tell the difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocking {
    /// Required checks are satisfied and the branch merges cleanly.
    No,
    /// Something required is failing or missing.
    Yes,
    /// The branch no longer merges: the base moved under it.
    Conflict,
    /// The forge requires the head to include the current base.
    Behind,
    /// The forge did not say - an older `gh`, or a token without the scope.
    /// Treated as `Yes`, because refusing to guess is the rule everywhere
    /// else in this module.
    Unsaid,
}

impl Blocking {
    /// Read `mergeStateStatus`, which is upper-case in `gh`'s output.
    fn of(raw: &str) -> Self {
        match raw.to_ascii_uppercase().as_str() {
            // Mergeable. `UNSTABLE` is the interesting one: mergeable, with a
            // non-required check failing or still running.
            "CLEAN" | "UNSTABLE" | "HAS_HOOKS" => Self::No,
            "DIRTY" => Self::Conflict,
            "BEHIND" => Self::Behind,
            "" | "UNKNOWN" => Self::Unsaid,
            // BLOCKED, DRAFT: something has to change first.
            _ => Self::Yes,
        }
    }

    /// Does this stand between the pull request and the base branch?
    #[must_use]
    pub fn stops_a_merge(self) -> bool {
        !matches!(self, Self::No)
    }
}

/// What the loop decided to do next. Pure, so the policy is testable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Checks are still running; re-read the pull request after [`POLL`].
    Wait,
    /// The base moved and the branch no longer merges: rebase it.
    ///
    /// Not a fix round. Nothing is wrong with the change - a competition
    /// that runs for two hours against a repository merging pull requests
    /// all day conflicts on the way in, and that is arithmetic rather than a
    /// defect. Pull requests 35 and 37 were both rebased by hand for exactly
    /// this.
    Rebase,
    /// Red checks or unresolved comments; run a fix round.
    Fix {
        /// What is unhappy, in one line, for the run log and the fix prompt.
        reason: String,
    },
    /// Green and nothing outstanding; merge it.
    Merge,
    /// The pull request left our hands.
    Done {
        /// Did it land, or was it closed?
        merged: bool,
    },
    /// Stop and leave the pull request to a person.
    GiveUp {
        /// Why magi stopped, in one line.
        reason: String,
    },
}

/// The outcome to record when `gh pr merge` exits non-zero, given what the
/// pull request looked like immediately afterwards.
///
/// `gh pr merge` merges server-side first and only then does local work -
/// deleting the branch, switching back to a base branch - so a non-zero exit
/// does not mean the merge did not happen. In a jj-colocated repository it
/// reliably does not mean that: git HEAD is detached, and `--delete-branch`
/// ends with "could not determine current branch: not on any branch" *after*
/// the merge has landed. Run ec12 merged pull request 28 into `main` and
/// recorded `ok: false`, and its task was held waiting for a merge that was
/// already done.
///
/// So the forge is asked, and its answer wins - the same authority [`decide`]
/// gives the pull request's own state over everything else. The recorded
/// detail carries both facts, because "the command failed and the merge
/// happened anyway" is exactly what someone reading the run later needs to
/// know.
///
/// `None` means the merge really did not happen, including when the pull
/// request could not be read at all: an unreadable answer is not evidence of
/// success.
pub(crate) fn merged_after_all(
    argv: &[String],
    stderr: &str,
    after: Option<PrLifecycle>,
) -> Option<MergeOutcome> {
    if after? != PrLifecycle::Merged {
        return None;
    }
    Some(MergeOutcome {
        mode: MergeMode::Pr,
        ok: true,
        detail: format!(
            "gh {} (the command reported `{}`, but the pull request is merged)",
            argv.join(" "),
            stderr.trim()
        ),
        empty: false,
    })
}

/// Decide the next step. No I/O.
///
/// `round` counts the fix rounds already spent, so `round == budget` means the
/// budget is gone. A wait never spends a round: waiting is free, and a slow CI
/// must not consume the allowance meant for actual fixes.
///
/// The order of the tests is the policy:
///
/// 1. **The pull request's own state wins.** A merge or a close that happened
///    underneath us is the end of the story regardless of what the checks say.
/// 2. **Pending beats red.** A check that is still running may yet fail, and one
///    fix round that addresses every failure is cheaper than two that each
///    address half - the fix pushes and restarts the whole suite anyway.
/// 3. **Comments outrank green.** An unresolved comment holds the merge even
///    when CI is happy; that is what a review is for.
/// 4. **Unreadable is not absent.** Checks that cannot be read yet are waited
///    on for [`CHECKS_GRACE`], because a pull request opened a moment ago has
///    not been given its workflow runs yet. Past the grace they are treated as
///    genuinely missing and magi stops rather than merge on a guess.
pub fn decide(pr: &PrState, round: usize, budget: usize, waited: Duration) -> Step {
    decide_with(pr, round, budget, waited, CiExpectation::Expected)
}

/// Whether the repository's CI is expected to report on this pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiExpectation {
    /// Checks will come: wait for them, judge them (the default, and what
    /// [`decide`] always uses).
    Expected,
    /// The repository explicitly disables CI expectations with `[merge] ci = "none"`.
    /// Ignore all check statuses while retaining conflicts and review comments.
    Absent,
}

/// [`decide`] with the CI expectation made explicit. `Absent` ignores the
/// rollup, but still requires conflicts and review comments to be resolved.
pub fn decide_with(
    pr: &PrState,
    round: usize,
    budget: usize,
    waited: Duration,
    ci: CiExpectation,
) -> Step {
    match pr.state {
        PrLifecycle::Merged => return Step::Done { merged: true },
        PrLifecycle::Closed => return Step::Done { merged: false },
        PrLifecycle::Open => {}
    }

    // Before the checks: every check on a branch that cannot land is an
    // answer about a state that cannot land.
    if matches!(pr.blocking, Blocking::Conflict | Blocking::Behind) {
        return Step::Rebase;
    }

    let spent = round >= budget;
    let checks = match ci {
        CiExpectation::Expected => pr.checks,
        CiExpectation::Absent => Checks::Green,
    };
    match checks {
        Checks::Pending => Step::Wait,
        Checks::Unknown if waited < CHECKS_GRACE => Step::Wait,
        Checks::Unknown => Step::GiveUp {
            reason: format!(
                "no check status is readable on the pull request after {} minute(s); \
                 refusing to merge on a guess",
                CHECKS_GRACE.as_secs() / 60
            ),
        },
        // Red, but the forge says it does not stand in the way: the failing
        // checks are ones this repository chose not to require. Spending a fix
        // round on them asks an agent to repair something nobody is gating on
        // - and pull request 37's only red check was an *action* that could
        // not fetch its own binary. Merge, and name them so the record is
        // honest about what was red when it landed.
        Checks::Red if pr.blocking == Blocking::Unsaid && waited < CHECKS_GRACE => Step::Wait,
        Checks::Red if !pr.blocking.stops_a_merge() && pr.review_comments.is_empty() => Step::Merge,
        Checks::Red => {
            let what = format!(
                "{} check(s) failing: {}",
                pr.failing.len(),
                pr.failing.join(", ")
            );
            if spent {
                Step::GiveUp {
                    reason: format!("{what} — still red after {budget} fix round(s)"),
                }
            } else {
                Step::Fix { reason: what }
            }
        }
        Checks::Green if pr.review_comments.is_empty() => Step::Merge,
        Checks::Green => {
            let what = format!(
                "{} but {} review comment(s) are unresolved: {}",
                if ci == CiExpectation::Absent {
                    "CI is not expected"
                } else {
                    "checks are green"
                },
                pr.review_comments.len(),
                authors(&pr.review_comments)
            );
            if spent {
                Step::GiveUp {
                    reason: format!("{what} — still unresolved after {budget} fix round(s)"),
                }
            } else {
                Step::Fix { reason: what }
            }
        }
    }
}

/// Distinct comment authors, in the order they first appear.
fn authors(comments: &[ReviewComment]) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for c in comments {
        if !seen.contains(&c.author.as_str()) {
            seen.push(&c.author);
        }
    }
    seen.join(", ")
}

/// The argv magi merges with, minus the program name.
///
/// `--subject` is the point of this function existing: see the module docs.
pub fn merge_argv(number: u64, subject: &str) -> Vec<String> {
    vec![
        "pr".to_owned(),
        "merge".to_owned(),
        number.to_string(),
        "--squash".to_owned(),
        "--delete-branch".to_owned(),
        "--subject".to_owned(),
        subject.to_owned(),
    ]
}

/// [`merge_argv`] pinned to the commit the decision was made about.
///
/// `--match-head-commit` makes the forge refuse the merge if the branch moved
/// after it was observed, so a push landing between the look and the merge is
/// never merged unseen.
pub fn merge_argv_at(number: u64, subject: &str, head: &str) -> Vec<String> {
    let mut argv = merge_argv(number, subject);
    argv.push("--match-head-commit".to_owned());
    argv.push(head.to_owned());
    argv
}

/// Take auto-merge back. magi no longer arms auto-merge, but a run recorded by
/// an older build may still have one standing on the forge, so the disarm
/// paths (and `RunState::land_armed_head`) stay. Run before anything that changes the head, so an
/// armed merge never outlives the commit that was approved for it.
pub fn disable_automerge_argv(number: u64) -> Vec<String> {
    ["pr", "merge", &number.to_string(), "--disable-auto"]
        .map(str::to_owned)
        .to_vec()
}

/// May the direct merge go ahead, judged from a fresh read?
///
/// The pull request must still be open on the approved head, the checks must
/// have been read for that very head, and the policy must still say merge.
/// Pure, so the head guard is asserted without a forge.
fn direct_merge_is_safe(
    fresh: Option<&Seen>,
    approved_head: &str,
    shown: &BTreeSet<String>,
    round: usize,
    budget: usize,
    waited: Duration,
    ci: CiExpectation,
) -> bool {
    let Some(fresh) = fresh else {
        return false;
    };
    if fresh.pr.state != PrLifecycle::Open {
        return false;
    }
    let Some(bound) = bound_head(&fresh.head, &fresh.rollup_head, None) else {
        return false;
    };
    if !bound.eq_ignore_ascii_case(approved_head) {
        return false;
    }
    let mut pr = fresh.pr.clone();
    pr.review_comments.retain(|c| !shown.contains(&c.body));
    decide_with(&pr, round, budget, waited, ci) == Step::Merge
}

/// What GitHub is still waiting for, for the stop reason when an armed merge
/// does not happen in time. No I/O.
///
/// Required checks that are pending or failing are named. A check whose
/// required-ness could not be read is never assumed optional: every unsettled
/// check is listed and the reason says so.
fn waiting_on(
    merge_state: &str,
    contexts: &[CheckInfo],
    required_set: Option<&BTreeSet<String>>,
) -> String {
    let state = if merge_state.is_empty() {
        "unknown"
    } else {
        merge_state
    };
    let tag = |c: &CheckInfo| match c.verdict {
        Verdict::Fail => "failed",
        _ => "pending",
    };
    let unsettled: Vec<&CheckInfo> = contexts
        .iter()
        .filter(|c| c.verdict != Verdict::Pass)
        .collect();
    let required: Vec<String> = unsettled
        .iter()
        .filter(|c| c.required == Some(true))
        .map(|c| format!("{} ({})", c.label, tag(c)))
        .collect();
    let unknown: Vec<String> = unsettled
        .iter()
        .filter(|c| c.required.is_none())
        .map(|c| format!("{} ({})", c.label, tag(c)))
        .collect();
    // Required contexts the rollup never listed: nothing reported them, so no
    // pending/failing entry exists to name. Matched case-insensitively against
    // the labels as the rollup spells them, and no further.
    let never: Vec<&str> = required_set
        .map(|set| {
            set.iter()
                .filter(|name| !contexts.iter().any(|c| c.label.eq_ignore_ascii_case(name)))
                .map(String::as_str)
                .collect()
        })
        .unwrap_or_default();
    let mut out = format!("merge state: {state}");
    if !never.is_empty() {
        let _ = write!(
            out,
            "; required checks never reported: {}",
            never.join(", ")
        );
    }
    if !required.is_empty() {
        let _ = write!(
            out,
            "; required checks not passing: {}",
            required.join(", ")
        );
    }
    if !unknown.is_empty() {
        let _ = write!(
            out,
            "; whether these are required could not be read, so they may be: {}",
            unknown.join(", ")
        );
    }
    if required.is_empty() && unknown.is_empty() && never.is_empty() {
        if required_set.is_some() {
            out.push_str(
                "; no required check is pending, failing or unreported, so GitHub is probably \
                 waiting for a review or another branch rule",
            );
        } else {
            out.push_str(
                "; the required check list could not be read, so a required check that was \
                 never reported cannot be ruled out",
            );
        }
    }
    out
}

/// The squash subject to merge under.
///
/// The pull request title, unless it is empty or is a candidate branch's commit
/// subject that leaked into the title - in which case the task's own first line
/// is used, because `magi: candidate A (uncommitted work)` in `main` tells a
/// reader nothing about what landed.
pub fn merge_subject(pr_title: &str, instruction: &str) -> String {
    let title = pr_title.trim();
    if !title.is_empty() && !title.starts_with("magi: candidate") {
        return title.to_owned();
    }
    let first = instruction
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("magi: land the winning candidate");
    first.trim_start_matches(['#', ' ']).to_owned()
}

/// The choice that lets the merge happen, verbatim as the owner taps it.
pub const APPROVE: &str = "merge";

/// The choice that leaves the pull request open.
pub const HOLD: &str = "hold";

/// A bounded repair followed by a new review and a fresh owner decision.
pub const REPAIR: &str = "fix findings and re-review";

/// Whether review evidence offers a meaningful repair choice. This does not
/// decide whether owner approval is required.
pub fn repair_available(state: &RunState) -> bool {
    state.reviews.last().is_some_and(|r| {
        state.open_findings().iter().any(|f| f.severity.blocks())
            || r.final_votes()
                .iter()
                .any(|(_, _, v)| *v == crate::verdict::ReviewVote::Reject)
    })
}

/// All applicable reasons for consulting the owner, independent of repair choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalReason {
    /// Universal owner approval is enabled for every merge.
    EveryMerge,
    /// Contested-merge approval is enabled and blocking findings remain open.
    OpenBlockingFindings,
    /// Contested-merge approval is enabled and a final reviewer vote rejects.
    FinalReject,
    /// An existing owner decision must be honored even if controls change.
    ExistingDecision,
    /// Merge repair requires a fresh owner decision, even on the same head.
    AfterRepair,
    /// An explicitly authorized landing synchronization recovery requires fresh approval.
    AfterLandingRecovery,
}

/// Disabling fresh approval controls never bypasses an existing owner decision
/// or the fresh decision owed after repair, even if repair kept the same head.
pub fn approval_reasons(state: &RunState) -> Vec<ApprovalReason> {
    let mut reasons = Vec::new();
    if state.owner_hold(crate::config::OwnerHold::LandApproval) {
        reasons.push(ApprovalReason::EveryMerge);
    }
    if state.owner_hold(crate::config::OwnerHold::HoldContestedMerge) {
        if state.open_findings().iter().any(|f| f.severity.blocks()) {
            reasons.push(ApprovalReason::OpenBlockingFindings);
        }
        if state.reviews.last().is_some_and(|r| {
            r.final_votes()
                .iter()
                .any(|(_, _, v)| *v == crate::verdict::ReviewVote::Reject)
        }) {
            reasons.push(ApprovalReason::FinalReject);
        }
    }
    if state.land_approval.is_some() {
        reasons.push(ApprovalReason::ExistingDecision);
    }
    if !state.merge_repairs.is_empty() || !state.repair_grants.is_empty() {
        reasons.push(ApprovalReason::AfterRepair);
    }
    if state
        .land_sync_recovery
        .authorizations
        .iter()
        .any(|auth| auth.consumed && auth.invalidated.is_none())
    {
        reasons.push(ApprovalReason::AfterLandingRecovery);
    }
    reasons
}

/// Bound free-form approval evidence by characters, including an explicit
/// ellipsis when abbreviated. Keep UTF-8 text intact in questions and panels.
fn approval_excerpt(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let mut excerpt: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        excerpt.push('…');
        excerpt
    }
}

/// Persisted verbatim in the question and panel at creation. Deputies and
/// resumed questions use that snapshot, never reconstruct past policy from
/// today's settings. Fixer claims and successful gates are not resolutions.
fn approval_evidence(state: &RunState) -> String {
    const TITLE_CHARS: usize = 100;
    const REASON_CHARS: usize = 300;
    let reason = |text: &str| approval_excerpt(text, REASON_CHARS);
    let ja = words(&state.config.graph.language).html_lang == "ja";
    let mut s = if ja {
        "承認が必要な理由:\n"
    } else {
        "Approval required because:\n"
    }
    .to_owned();
    for reason in approval_reasons(state) {
        let label = match (reason, ja) {
            (ApprovalReason::EveryMerge, false) => {
                "land_approval=true: owner approval for every merge"
            }
            (ApprovalReason::EveryMerge, true) => {
                "land_approval=true: すべてのマージに所有者の承認が必要"
            }
            (ApprovalReason::OpenBlockingFindings, false) => {
                "hold_contested_merge=true: open Major-or-above internal findings"
            }
            (ApprovalReason::OpenBlockingFindings, true) => {
                "hold_contested_merge=true: Major 以上の内部指摘が未解決"
            }
            (ApprovalReason::FinalReject, false) => {
                "hold_contested_merge=true: final reviewer reject after reconsideration (even without Major findings)"
            }
            (ApprovalReason::FinalReject, true) => {
                "hold_contested_merge=true: 再考後の最終票が reject（Major 指摘がなくても承認が必要）"
            }
            (ApprovalReason::ExistingDecision, false) => {
                "existing owner decision: changing controls cannot bypass it"
            }
            (ApprovalReason::ExistingDecision, true) => {
                "既存の所有者判断: 設定変更では迂回できません"
            }
            (ApprovalReason::AfterRepair, false) => {
                "fresh owner approval after merge repair, even with an unchanged head"
            }
            (ApprovalReason::AfterRepair, true) => {
                "マージ修復後の新しい所有者承認（head に変更がなくても必要）"
            }
            (ApprovalReason::AfterLandingRecovery, false) => {
                "fresh owner approval after landing synchronization recovery"
            }
            (ApprovalReason::AfterLandingRecovery, true) => {
                "着地同期の復旧後に新しい所有者承認が必要"
            }
        };
        let control = match reason {
            ApprovalReason::EveryMerge => Some(crate::config::OwnerHold::LandApproval),
            ApprovalReason::OpenBlockingFindings | ApprovalReason::FinalReject => {
                Some(crate::config::OwnerHold::HoldContestedMerge)
            }
            _ => None,
        };
        let source = control
            .filter(|c| !c.base_value(&state.config.graph))
            .and_then(|c| state.branch_owner_holds.iter().find(|h| h.control == c));
        if let Some(source) = source {
            if ja {
                let _ = writeln!(
                    s,
                    "- {}=true（レビュー対象ブランチの {} 由来, {}）",
                    source.control.key(),
                    source.file,
                    source.head
                );
            } else {
                let _ = writeln!(
                    s,
                    "- {}=true from the reviewed branch's {} ({})",
                    source.control.key(),
                    source.file,
                    source.head
                );
            }
        }
        let _ = writeln!(s, "- {label}");
    }
    s.push_str(if ja {
        "\n再考後の各レビュアーの最終票:\n"
    } else {
        "\nFinal reviewer votes after reconsideration:\n"
    });
    if let Some(round) = state.reviews.last() {
        let votes = round.final_votes();
        for r in &round.reviews {
            let vote = votes
                .iter()
                .find(|(seat, _, _)| *seat == r.reviewer)
                .map(|(_, _, v)| v.label())
                .unwrap_or(if ja { "記録なし" } else { "not recorded" });
            let _ = writeln!(s, "#{} ({}): {vote}", r.reviewer, r.agent);
            let rv = round
                .reconsideration
                .iter()
                .find(|rv| rv.reviewer == r.reviewer);
            if let Some(rv) = rv.filter(|rv| rv.vote.is_some()) {
                let initial = r.vote.map(|v| v.label()).unwrap_or("?");
                let _ = writeln!(
                    s,
                    "  {}: {initial} → {vote}",
                    if ja { "再考" } else { "reconsideration" }
                );
                let _ = writeln!(
                    s,
                    "  {}: {}",
                    if ja { "理由" } else { "reason" },
                    reason(if rv.reason.trim().is_empty() {
                        if ja { "記録なし" } else { "not recorded" }
                    } else {
                        &rv.reason
                    })
                );
            } else {
                let _ = writeln!(
                    s,
                    "  {}: {}",
                    if ja {
                        "初回票を保持・理由"
                    } else {
                        "initial vote retained; reason"
                    },
                    reason(if r.summary.trim().is_empty() {
                        if ja { "記録なし" } else { "not recorded" }
                    } else {
                        &r.summary
                    })
                );
                if let Some(rv) = rv {
                    let _ = writeln!(
                        s,
                        "  {}: {}",
                        if ja {
                            "再投票の回答なし"
                        } else {
                            "no reconsideration vote"
                        },
                        reason(rv.failed.as_deref().unwrap_or(if ja {
                            "理由の記録なし"
                        } else {
                            "reason not recorded"
                        }))
                    );
                }
            }
            if let Some(failed) = &r.failed {
                let _ = writeln!(
                    s,
                    "  {}: {}",
                    if ja { "回答なし" } else { "no answer" },
                    reason(failed)
                );
            }
        }
    } else {
        s.push_str(if ja {
            "レビュー記録なし\n"
        } else {
            "No review recorded\n"
        });
    }
    s.push_str(if ja { "\n内部レビュー指摘（最終ラウンド）: 採用申告や gate 成功だけでは個別指摘の解決確認にはなりません。\n" } else { "\nInternal review findings (last round): adoption claims or a passing gate alone do not confirm individual resolution.\n" });
    let findings = state.last_round_findings();
    for f in &findings {
        let _ = writeln!(
            s,
            "[{}] {} {}:{}: {}\n{}",
            f.id,
            f.severity,
            f.file.as_deref().unwrap_or("?"),
            f.line.map(|l| l.to_string()).unwrap_or_else(|| "?".into()),
            approval_excerpt(&f.title, TITLE_CHARS),
            reason(&f.detail)
        );
        let mut evidence = false;
        for fix in state.reviews.iter().filter_map(|r| r.fix.as_ref()).chain(
            state
                .operator_fixes
                .iter()
                .filter_map(|request| request.fix.as_ref()),
        ) {
            if fix.addressed.contains(&f.id) {
                evidence = true;
                let _ = writeln!(
                    s,
                    "  {} ({}): {}",
                    if ja {
                        "採用申告（解決未確認）"
                    } else {
                        "claimed addressed (resolution unconfirmed)"
                    },
                    fix.agent,
                    reason(&fix.notes)
                );
            }
            for rejection in fix.rejected.iter().filter(|r| r.id == f.id) {
                evidence = true;
                let _ = writeln!(
                    s,
                    "  {}: {}",
                    if ja { "不採用理由" } else { "declined" },
                    reason(&rejection.why)
                );
            }
        }
        if !evidence {
            s.push_str(if ja {
                "  採用・解決確認の記録なし\n"
            } else {
                "  No adoption or resolution evidence recorded\n"
            });
        }
    }
    if findings.is_empty() {
        s.push_str(if ja {
            "最終ラウンドに指摘の記録なし\n"
        } else {
            "No findings recorded in the last round\n"
        });
    }
    s
}

/// Shared choices for web, CLI and consultation questions.
pub fn approval_choices(state: &RunState) -> Vec<String> {
    let mut choices = vec![
        APPROVE.to_owned(),
        HOLD.to_owned(),
        REPAIR.to_owned(),
        crate::merge_decision::WITHDRAW.to_owned(),
        crate::merge_decision::DISMISS.to_owned(),
    ];
    choices.extend(
        state
            .config
            .agents
            .iter()
            .map(|a| format!("{}{id}", crate::merge_decision::REIMPLEMENT, id = a.id)),
    );
    choices
}

/// Extend unanswered legacy cards in place. Answered cards keep their choices;
/// a legacy repair answer gains only its missing dispatch action.
pub fn upgrade_repair_choice(q: &mut ask::Question, state: &RunState) -> bool {
    if q.node != APPROVAL_NODE
        || !state
            .land_approval
            .as_ref()
            .is_some_and(|a| a.question == q.id)
    {
        return false;
    }
    let before = (q.choices.clone(), q.actions.clone(), q.merge_target.clone());
    if q.status.open() {
        // Older cards attached Resume to hold; a hold must remain answerable
        // without dispatching a question action.
        q.actions.remove(HOLD);
        for choice in approval_choices(state) {
            if !q.choices.contains(&choice) {
                q.choices.push(choice);
            }
        }
        if q.merge_target.is_none() {
            q.merge_target = state.pr.as_ref().map(|pr| crate::merge_decision::Target {
                pr: pr.url.clone(),
                head: state.land_approval.as_ref().unwrap().head.clone(),
                language: state.config.graph.language.clone(),
            });
        }
    }
    for choice in q.choices.clone() {
        if (q.status.open()
            && crate::merge_decision::stops(&choice)
            && choice != HOLD
            && choice != crate::merge_decision::DISMISS)
            || (choice == REPAIR && (q.status.open() || q.resolution().as_deref() == Some(REPAIR)))
        {
            q.actions.insert(
                choice,
                ask::ChoiceAction::Resume {
                    run: state.id.clone(),
                },
            );
        }
    }
    before != (q.choices.clone(), q.actions.clone(), q.merge_target.clone())
}

/// Graph node recorded on the approval question.
///
/// The phone keys its high-stakes card off this rather than off the choice
/// strings, so renaming a button cannot silently downgrade the card that
/// guards the one irreversible action magi takes.
pub const APPROVAL_NODE: &str = "land-approval";

/// Unified diff lines carried in the panel before it is truncated.
///
/// Four hundred: the panel is read on a 390px phone, where a diff line often
/// wraps to two rows, so this is already a few thousand rows of scrolling -
/// past that nobody is reading, and the bytes still count against the panel's
/// 8 MiB cap. A larger diff is not hidden: the note says how many lines were
/// cut and which worktree holds the whole patch.
pub const DIFF_MAX_LINES: usize = 400;

/// What the owner's answer to the approval question means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// The owner said [`APPROVE`]. Merge.
    Merge,
    /// Repair the existing PR, then ask again; never approval to merge.
    Repair,
    /// Anything else, including silence. Leave the pull request open.
    Hold,
}

/// Read the owner's answer, where `None` is an unanswered question.
///
/// Silence is a hold. A timed-out question means the owner never saw it or
/// never decided, and defaulting an irreversible merge to "yes" would make this
/// gate worse than no gate at all: it would merge unattended while claiming to
/// have asked. Only the exact [`APPROVE`] choice merges, so an answer this
/// function does not recognise holds too.
pub fn approval(answer: Option<&str>) -> Approval {
    match answer {
        Some(a) if a.trim().eq_ignore_ascii_case(APPROVE) => Approval::Merge,
        Some(a) if a.trim() == REPAIR => Approval::Repair,
        _ => Approval::Hold,
    }
}

/// What [`approval_gate`] found on one check of the owner's merge decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalGate {
    /// The owner said [`APPROVE`]. Merge.
    Approved,
    /// The owner explicitly requested repair, without authorizing a merge.
    Repair,
    /// The owner said anything else, the question timed out, or it was
    /// closed with no decision recorded.
    Held,
    /// Filed and still waiting - the caller parks rather than blocking on it.
    Pending,
}

/// Escape text for HTML, including both quote characters.
///
/// Every string in the panel is agent-influenced: a branch name, a file path, a
/// commit subject, a review comment. The sandboxed frame stops such text from
/// *running*, but it does not stop a `<` from ending the document early or a
/// `"` from ending an attribute and inventing a new one - the panel would then
/// render a lie, or not render at all. Both quotes are escaped because the same
/// function is used inside attributes, where remembering which quote style the
/// caller used is one mistake away from an injected attribute.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// One row of the diffstat table.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatRow {
    path: String,
    /// `None` for a binary file, which `git` reports as `-`.
    added: Option<u64>,
    removed: Option<u64>,
}

impl StatRow {
    /// Lines touched, for sorting. A binary file counts as zero rather than as
    /// unknown, which puts it at the bottom where it needs no attention.
    fn churn(&self) -> u64 {
        self.added.unwrap_or(0) + self.removed.unwrap_or(0)
    }
}

/// Parse `git diff --numstat` into rows, biggest churn first.
///
/// `--numstat` and not `--stat`: the `+++---` bar in `--stat` is *scaled* to the
/// terminal width, so counting its characters would print fabricated numbers in
/// the one table an operator approves an irreversible action from.
fn parse_numstat(numstat: &str) -> Vec<StatRow> {
    let mut rows: Vec<StatRow> = numstat
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let added = parts.next()?.trim();
            let removed = parts.next()?.trim();
            let path = parts.next()?.trim();
            if path.is_empty() {
                return None;
            }
            Some(StatRow {
                path: path.to_owned(),
                added: added.parse().ok(),
                removed: removed.parse().ok(),
            })
        })
        .collect();
    // Path breaks the tie so the same change always renders the same table; an
    // operator comparing two panels should not see rows shuffle.
    rows.sort_by(|a, b| b.churn().cmp(&a.churn()).then_with(|| a.path.cmp(&b.path)));
    rows
}

/// How one diff line is shown: a gutter character, a style, and the body to
/// print - which is the line minus its marker, so the marker appears exactly
/// once, in the gutter.
///
/// The gutter is why this exists at all. The operator may be colour blind, or
/// reading in sunlight with the screen dimmed, so an added line is never
/// distinguished by its background alone: `+` and `-` sit in a fixed column,
/// the same mark they already read in a terminal.
fn diff_row(line: &str) -> (&'static str, &'static str, &str) {
    if line.starts_with("+++") || line.starts_with("---") {
        (" ", "color:#57606a;font-weight:600", line)
    } else if let Some(body) = line.strip_prefix('+') {
        ("+", "background:#e6ffec;color:#0a3622", body)
    } else if let Some(body) = line.strip_prefix('-') {
        ("-", "background:#ffebe9;color:#5c1a17", body)
    } else if line.starts_with("@@") {
        ("~", "background:#eef2ff;color:#3730a3", line)
    } else if let Some(body) = line.strip_prefix(' ') {
        (" ", "", body)
    } else {
        (" ", "color:#57606a;font-weight:600", line)
    }
}

/// The handful of words the approval panel says in its own voice.
///
/// magi's own text, not an agent's, so `[graph] language` has to reach it too:
/// the operator asked why the merge question spoke English on a repository
/// configured for Japanese, and "because that string is a literal in Rust" is
/// not an answer. Only the languages magi can actually check are translated;
/// anything else falls back to English rather than shipping a guess, and that
/// fallback is deliberate.
struct Words {
    html_lang: &'static str,
    task: &'static str,
    what_changed: &'static str,
    review_verdict: &'static str,
    reviewer: &'static str,
    reviewer_no_answer: &'static str,
    checks: &'static str,
    nothing_failing: &'static str,
    files_changed: &'static str,
    commits: &'static str,
    no_commits: &'static str,
    comments: &'static str,
    no_comments: &'static str,
    diff: &'static str,
    truncated: &'static str,
    lands_as: &'static str,
}

const EN: Words = Words {
    html_lang: "en",
    task: "Task",
    what_changed: "What changed",
    review_verdict: "Review verdict",
    reviewer: "Reviewer",
    reviewer_no_answer: "produced no answer",
    checks: "Checks",
    nothing_failing: "Nothing failing.",
    files_changed: "file(s) changed",
    commits: "Commits being squashed",
    no_commits: "No commit subjects could be read from the branch.",
    comments: "External PR review comments",
    no_comments: "No unaddressed external PR comments at this observation. This does not mean internal findings are resolved.",
    diff: "Diff",
    truncated: "Truncated",
    lands_as: "They land as one commit titled",
};

const JA: Words = Words {
    html_lang: "ja",
    task: "タスク",
    what_changed: "変更内容",
    review_verdict: "レビューの結論",
    reviewer: "レビュアー",
    reviewer_no_answer: "回答なし",
    checks: "チェック",
    nothing_failing: "失敗しているものはありません。",
    files_changed: "ファイル変更",
    commits: "squash されるコミット",
    no_commits: "ブランチからコミット件名を読めませんでした。",
    comments: "外部 PR レビューコメント",
    no_comments: "この時点で未対応の外部 PR コメントはありません。内部指摘の解決を意味するものではありません。",
    diff: "差分",
    truncated: "省略",
    lands_as: "これらは次の件名の1コミットとして入ります:",
};

impl Words {
    /// The clause after the merge subject. Split out because word order moves:
    /// Japanese puts the subject before the verb, so a shared template with a
    /// hole in the middle would read as machine translation.
    fn lands_as_tail(&self) -> &'static str {
        if self.html_lang == "ja" {
            "。この件名も承認の対象です。"
        } else {
            ", which you are approving too."
        }
    }

    /// The question's own one-line summary, which is what a phone shows first.
    fn approval_summary(&self, number: u64, subject: &str) -> String {
        if self.html_lang == "ja" {
            format!("プルリクエスト #{number} をマージ: {subject}")
        } else {
            format!("merge pull request #{number}: {subject}")
        }
    }

    /// The body under the summary, above the panel.
    fn approval_detail(
        &self,
        url: &str,
        base: &str,
        subject: &str,
        contested: Option<&ContestedHandoff>,
    ) -> String {
        let body = if self.html_lang == "ja" {
            format!(
                "{url} はチェックが緑で、`{base}` へ `{subject}` として squash \
                 できる状態です。差分の要約・パッチ・squash されるコミットは\
                 下のパネルにあります。"
            )
        } else {
            format!(
                "{url} is green and ready to squash into `{base}` as `{subject}`. \
                 The panel holds the diffstat, the patch and the commits being squashed."
            )
        };
        match contested {
            Some(c) => format!("{}\n\n{body}", self.contested_reason(url, c)),
            None => body,
        }
    }

    /// Why this question exists although merge approvals are off: the open
    /// blocking findings and who rejected. Short enough for a phone.
    fn contested_reason(&self, url: &str, c: &ContestedHandoff) -> String {
        const SHOWN: usize = 5;
        const TITLE_CHARS: usize = 100;
        let ja = self.html_lang == "ja";
        let mut out = if ja {
            format!(
                "{url} は、マージ承認がオフでも保留しています。レビューが予算切れで終わった\
                 時点で、却下票を伴う重大な未解決の指摘が残っているためです。\n"
            )
        } else {
            format!(
                "{url} is held for approval although merge approvals are off: the \
                 review ended with blocking findings still open and a reviewer \
                 voting reject.\n"
            )
        };
        for f in c.findings.iter().take(SHOWN) {
            let at = match (&f.file, f.line) {
                (Some(file), Some(line)) => format!("{file}:{line}"),
                (Some(file), None) => file.clone(),
                _ => (if ja { "場所未指定" } else { "no location" }).to_owned(),
            };
            let title: String = f.title.chars().take(TITLE_CHARS).collect();
            let _ = writeln!(out, "- {} {} {at}: {title}", f.id, f.severity);
        }
        if c.findings.len() > SHOWN {
            let more = c.findings.len() - SHOWN;
            let _ = writeln!(
                out,
                "{}",
                if ja {
                    format!("- ほか {more} 件")
                } else {
                    format!("- and {more} more")
                }
            );
        }
        let seats: Vec<String> = c
            .rejecters
            .iter()
            .map(|(seat, agent)| format!("#{seat} ({agent})"))
            .collect();
        let _ = write!(
            out,
            "{} {}",
            if ja {
                "却下したレビュアー:"
            } else {
                "Rejected by reviewer:"
            },
            seats.join(", ")
        );
        out
    }

    /// The truncation note, written whole in each language for the same reason.
    fn truncated_note(
        &self,
        omitted: usize,
        total: usize,
        shown: usize,
        where_: &str,
        base: &str,
        head: &str,
    ) -> String {
        if self.html_lang == "ja" {
            format!(
                "先頭 {shown} 行のあと、差分 {total} 行のうち {omitted} 行を省略しました。\
                 全体は <code>{where_}</code>(<code>git diff {base}...{head}</code>)と\
                 プルリクエストにあります。"
            )
        } else {
            format!(
                "{omitted} of {total} diff lines omitted after the first {shown}. \
                 The whole patch is in <code>{where_}</code> \
                 (<code>git diff {base}...{head}</code>) and on the pull request."
            )
        }
    }
}

/// Pick the panel's language. Codes and names both, because `[graph] language`
/// has always accepted either.
fn words(language: &str) -> &'static Words {
    if crate::lang::is_japanese(language) {
        &JA
    } else {
        &EN
    }
}

/// The approval panel's html: what is about to land, and the evidence for it.
///
/// Pure, so the whole document is asserted in tests without `gh`, without a
/// network and without a repository. The caller gathers `diffstat`
/// (`git diff --numstat`), `diff` (the unified patch), `commits` (the subjects
/// being squashed) and `subject` (what the squash will be called) from the
/// winner's worktree.
///
/// It emits no `<script>`, no `<form>` and no remote url, because the frame's
/// content security policy blocks all three: anything of the sort here would be
/// dead markup that misleads the next reader into thinking it works.
pub fn approval_panel(
    state: &RunState,
    pr: &PrState,
    diffstat: &str,
    diff: &str,
    commits: &[String],
    subject: &str,
) -> String {
    let rows = parse_numstat(diffstat);
    let w = words(&state.config.graph.language);
    let mut h = String::with_capacity(4_096 + diff.len().min(200_000));

    let _ = writeln!(
        h,
        "<!doctype html>\n<html lang=\"{}\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">",
        w.html_lang
    );
    let _ = writeln!(
        h,
        "<title>merge #{} — {}</title>\n</head>",
        pr.number,
        esc(subject)
    );
    h.push_str(
        "<body style=\"margin:0;padding:12px;font:15px/1.5 -apple-system,\
         'Segoe UI',system-ui,sans-serif;color:#1f2328;background:#fff;\
         word-break:break-word\">\n",
    );

    // The decision, in the words the operator is approving.
    let _ = writeln!(
        h,
        "<h1 style=\"margin:0 0 4px;font-size:19px\">Merge #{} into \
         <code style=\"background:#f6f8fa;padding:1px 4px;border-radius:4px\">{}</code></h1>\n\
         <p style=\"margin:0 0 4px;font-size:17px;font-weight:600\">{}</p>\n\
         <p style=\"margin:0 0 12px;font-size:13px;color:#57606a\">squash merge · run {} · \
         <a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\" style=\"color:#0969da\">{}</a></p>",
        pr.number,
        esc(&state.base_branch),
        esc(subject),
        esc(&state.id),
        esc(&pr.url),
        esc(&pr.url),
    );

    let _ = writeln!(
        h,
        "<section style=\"padding:12px;background:#fff8c5;border:1px solid #9a6700;border-radius:6px;white-space:pre-wrap\">{}</section>",
        esc(&approval_evidence(state))
    );

    // The task, verbatim: the operator's own words for what was asked, so the
    // panel does not make them reconstruct the request from a diffstat.
    let _ = writeln!(
        h,
        "<h2 style=\"margin:16px 0 6px;font-size:15px\">{}</h2>\n\
         <p style=\"margin:0;font-size:13px;white-space:pre-wrap\">{}</p>",
        w.task,
        esc(&state.instruction)
    );

    // The winner's own account of what it did and why, when there is one.
    if let Some(summary) = state
        .winner()
        .map(|c| c.summary.as_str())
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(
            h,
            "<h2 style=\"margin:16px 0 6px;font-size:15px\">{}</h2>\n\
             <p style=\"margin:0;font-size:13px;white-space:pre-wrap\">{}</p>",
            w.what_changed,
            esc(summary)
        );
    }

    // Only the last round's reviewer prose is current. Its votes and
    // remaining findings are shown explicitly in the evidence above.
    if let Some(round) = state.reviews.last() {
        let _ = writeln!(
            h,
            "<h2 style=\"margin:16px 0 6px;font-size:15px\">{}</h2>",
            w.review_verdict
        );
        for r in &round.reviews {
            // A seat the review loop counted as answered has real prose in
            // `summary`; one it counted against `incomplete` (see
            // `graph::Runner::review_loop`) never produced any and left it
            // empty - which must not be read back as a blank verdict, since
            // an empty box here looks like "nothing to say" rather than
            // "never answered".
            let body = match &r.failed {
                Some(reason) => format!("{}: {}", w.reviewer_no_answer, esc(reason)),
                None => esc(&r.summary),
            };
            let _ = writeln!(
                h,
                "<div style=\"margin:0 0 8px;padding:8px;background:#f6f8fa;\
                 border-radius:6px\">\
                 <div style=\"font-size:12px;color:#57606a\">{} {} · {}</div>\
                 <div style=\"white-space:pre-wrap;font-size:13px\">{}</div></div>",
                w.reviewer,
                r.reviewer,
                esc(&r.agent),
                body,
            );
        }
    }

    let _ = writeln!(
        h,
        "<h2 style=\"margin:16px 0 6px;font-size:15px\">{}: {}</h2>",
        w.checks,
        esc(pr.checks.as_str())
    );
    if pr.failing.is_empty() {
        let _ = writeln!(
            h,
            "<p style=\"margin:0;font-size:13px;color:#57606a\">{}</p>",
            w.nothing_failing
        );
    } else {
        h.push_str("<ul style=\"margin:0;padding-left:20px;font-size:13px\">\n");
        for f in &pr.failing {
            let _ = writeln!(h, "<li>{}</li>", esc(f));
        }
        h.push_str("</ul>\n");
    }

    // Diffstat as a real table, so a phone reads what moved without scrolling
    // sideways through a terminal bar chart.
    let _ = writeln!(
        h,
        "<h2 style=\"margin:16px 0 6px;font-size:15px\">{} {}</h2>",
        rows.len(),
        w.files_changed
    );
    h.push_str(
        "<table style=\"width:100%;border-collapse:collapse;font-size:13px\">\n\
         <thead><tr>\
         <th style=\"text-align:left;border-bottom:1px solid #d0d7de;padding:4px 2px\">file</th>\
         <th style=\"text-align:right;border-bottom:1px solid #d0d7de;padding:4px 2px\">added</th>\
         <th style=\"text-align:right;border-bottom:1px solid #d0d7de;padding:4px 2px\">removed\
         </th></tr></thead>\n<tbody>\n",
    );
    let mut total_added = 0u64;
    let mut total_removed = 0u64;
    for r in &rows {
        total_added += r.added.unwrap_or(0);
        total_removed += r.removed.unwrap_or(0);
        let cell = |n: Option<u64>| match n {
            Some(n) => n.to_string(),
            None => "bin".to_owned(),
        };
        let _ = writeln!(
            h,
            "<tr>\
             <td style=\"padding:4px 2px;border-bottom:1px solid #eaeef2;\
             font-family:ui-monospace,monospace\">{}</td>\
             <td style=\"padding:4px 2px;border-bottom:1px solid #eaeef2;text-align:right;\
             color:#0a3622\">{}</td>\
             <td style=\"padding:4px 2px;border-bottom:1px solid #eaeef2;text-align:right;\
             color:#5c1a17\">{}</td></tr>",
            esc(&r.path),
            cell(r.added),
            cell(r.removed),
        );
    }
    let _ = writeln!(
        h,
        "</tbody>\n<tfoot><tr style=\"font-weight:600\">\
         <td style=\"padding:4px 2px\">total</td>\
         <td style=\"padding:4px 2px;text-align:right\">{total_added}</td>\
         <td style=\"padding:4px 2px;text-align:right\">{total_removed}</td>\
         </tr></tfoot>\n</table>"
    );

    // The commits being squashed, and the subject that replaces them.
    let _ = writeln!(
        h,
        "<h2 style=\"margin:16px 0 6px;font-size:15px\">{}</h2>",
        w.commits
    );
    if commits.is_empty() {
        h.push_str(&format!(
            "<p style=\"margin:0;font-size:13px;color:#57606a\">{}</p>\n",
            w.no_commits
        ));
    } else {
        h.push_str("<ol style=\"margin:0;padding-left:20px;font-size:13px\">\n");
        for c in commits {
            let _ = writeln!(h, "<li>{}</li>", esc(c));
        }
        h.push_str("</ol>\n");
    }
    let _ = writeln!(
        h,
        "<p style=\"margin:8px 0 0;font-size:13px\">{} <strong>{}</strong>{}</p>",
        w.lands_as,
        esc(subject),
        w.lands_as_tail()
    );

    // The review comments that shaped this branch, and who asked for them.
    let _ = writeln!(
        h,
        "<h2 style=\"margin:16px 0 6px;font-size:15px\">{}</h2>",
        w.comments
    );
    if pr.review_comments.is_empty() {
        h.push_str(&format!(
            "<p style=\"margin:0;font-size:13px;color:#57606a\">{}</p>\n",
            w.no_comments
        ));
    } else {
        for c in &pr.review_comments {
            let anchor = match (&c.path, c.line) {
                (Some(p), Some(l)) => format!("{p}:{l}"),
                (Some(p), None) => p.clone(),
                _ => "pull request thread".to_owned(),
            };
            let _ = writeln!(
                h,
                "<div style=\"margin:0 0 8px;padding:8px;background:#f6f8fa;border-radius:6px\">\
                 <div style=\"font-size:12px;color:#57606a\">{} · {}</div>\
                 <div style=\"white-space:pre-wrap;font-size:13px\">{}</div></div>",
                esc(&c.author),
                esc(&anchor),
                esc(&tail(&c.body, 800)),
            );
        }
    }

    // The patch itself.
    let total = diff.lines().count();
    let shown = total.min(DIFF_MAX_LINES);
    let _ = writeln!(
        h,
        "<h2 style=\"margin:16px 0 6px;font-size:15px\">{}</h2>",
        w.diff
    );
    h.push_str(
        "<div style=\"font:12px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace;\
         border:1px solid #d0d7de;border-radius:6px;overflow-x:auto\">\n",
    );
    for line in diff.lines().take(shown) {
        let (gutter, style, body) = diff_row(line);
        let _ = writeln!(
            h,
            "<div style=\"display:flex;{style}\">\
             <span style=\"flex:0 0 1.4em;text-align:center;user-select:none;\
             border-right:1px solid #d0d7de\">{gutter}</span>\
             <span style=\"white-space:pre;padding-left:6px\">{}</span></div>",
            esc(body),
        );
    }
    h.push_str("</div>\n");
    if total > shown {
        let omitted = total - shown;
        let head = state.winner().map_or("HEAD", |w| w.branch.as_str());
        let where_ = state.winner().map_or_else(
            || state.repo.display().to_string(),
            |w| w.worktree.display().to_string(),
        );
        let _ = writeln!(
            h,
            "<p style=\"margin:8px 0 0;padding:8px;background:#fff8c5;border-radius:6px;\
             font-size:13px\">{}: {}</p>",
            w.truncated,
            w.truncated_note(
                omitted,
                total,
                shown,
                &esc(&where_),
                &esc(&state.base_branch),
                &esc(head),
            ),
        );
    }

    h.push_str("</body>\n</html>\n");
    h
}

/// Historical contested hand-off evidence for the question detail. Approval
/// itself is decided by `approval_reasons`, including reject-only cases.
fn contested_to_ask(state: &RunState) -> Option<ContestedHandoff> {
    if state.owner_hold(crate::config::OwnerHold::HoldContestedMerge) {
        state.contested_handoff.clone()
    } else {
        None
    }
}

/// What a merge-approval question's deputy is told: the pull request, the run,
/// what each answer does, and the evidence saved when the question was filed.
///
/// Rebuilt for every deputy turn, it is still a snapshot of that moment, so it
/// says so and points at `magi show` / `gh pr view` for anything current.
/// `state` is `None` for a run that cannot be read; what is missing is named as
/// missing, and no past approval basis is rebuilt from today's state.
pub fn deputy_brief(q: &ask::Question, state: Option<&RunState>) -> String {
    let mut s = format!(
        "This is the merge approval for run {run} (`magi show {run}`). The question's \
         own text above names the pull request. Answering `{APPROVE}` squash-merges \
         it into the base branch; `{HOLD}` leaves the pull request open. Silence is a \
         hold: the owner not answering never merges. When the owner tells you to \
         merge, in whatever words, settle `{APPROVE}`; when they ask for what another \
         offered choice does, settle that one. If you cannot tell what they want, ask \
         with `magi ask --thread`.\n\n\
         This brief is a snapshot from when your turn started: check `magi show {run}` \
         and `gh pr view` (read-only) before telling the owner anything current. The \
         driver carries out the merge, repair, withdrawal or replacement: do not \
         change files, branches or the pull request yourself.",
        run = q.run
    );
    if let Some(target) = &q.merge_target {
        s.push_str(&format!("\n\nThis decision names PR {} at head `{}`. A settled `{APPROVE}` merges exactly that head; a newer head is never merged on this answer. Withdrawal explicitly closes the PR and ends the task. Replacement closes the old PR before dispatching a new attempt with the selected implementer; do not start a separate task for it yourself.", target.pr, target.head));
    }
    if q.choices.iter().any(|c| c == REPAIR) {
        s.push_str("\n\n`fix findings and re-review` requests one repair and bounded re-review on the existing PR. It never approves a merge. The driver performs the repair; do not edit or queue another task for it. Updated review and gate results require a fresh merge decision.");
    }
    if q.detail.contains("Approval required because:") || q.detail.contains("承認が必要な理由:")
    {
        s.push_str("\n\nSaved approval evidence (at question creation):\n");
        s.push_str(&q.detail);
    } else {
        s.push_str("\n\nApproval reasons and final review evidence were not recorded in this legacy question. Do not infer its original trigger from current settings; consult the saved panel and review history.");
    }
    let Some(state) = state else {
        s.push_str(
            "\n\nThe run's record could not be read, so the pull request, the panel \
             summary and any contested findings are not known to you beyond the \
             question's own text. Say so to the owner rather than guessing.",
        );
        return s;
    };
    if let Some(pr) = &state.pr {
        s.push_str(&format!(
            "\n\nPull request #{} {} (recorded state: {}, last seen).",
            pr.number, pr.url, pr.state
        ));
    }
    s.push_str(&format!("\nBase branch: `{}`.", state.base_branch));
    if let Some(w) = state.winner() {
        s.push_str(&format!("\nWinning branch: `{}`.", w.branch));
    }

    s
}

// Releasing a task permits work to resume; it does not renew merge consent.
// Check the persisted operator decision both when reusing a card and at the
// final merge boundary, since a hold/release can arrive between those reads.
fn merge_consent_superseded(state: &RunState, question: &ask::Question) -> Result<bool> {
    if !question.status.open() && approval(question.resolution().as_deref()) != Approval::Merge {
        return Ok(false);
    }
    let Some(task_id) = state
        .origin
        .as_ref()
        .and_then(|origin| origin.task.as_ref())
    else {
        return Ok(false);
    };
    let task = crate::queue::Queue::open()
        .get(task_id)
        .context("cannot verify operator decisions for the merge approval")?;
    Ok(task
        .operator_decided_at
        .is_some_and(|at| at > question.answered_at.unwrap_or(question.asked_at)))
}

/// Ask the owner before merging, with the whole case attached as a panel.
///
/// The evidence is gathered from the winner's own worktree with the `git` CLI,
/// never from the network, so a phone on a slow link gets the diff magi is
/// looking at rather than a link it has to go and open.
///
/// Never blocks. `land` used to sit inside [`ask::ask_and_wait`]'s poll loop
/// for up to a day right here, which held the whole run's task claim - and
/// the daemon's one slot with it - for exactly as long as the owner took to
/// notice their phone. [`ApprovalGate::Pending`] is the answer that lets the
/// caller park the run and hand the slot back instead: the question is on
/// disk either way, so nothing about the wait itself changes, only who is
/// blocked on it.
///
/// Idempotent across resumes: called again for a run already waiting on its
/// own question, this finds that question by [`crate::ask::Questions::list`]
/// rather than filing a second one - asking twice would double the
/// notification for one decision, and leave the first question's panel an
/// orphan nobody's answer ever reaches.
async fn approval_gate(
    state: &mut RunState,
    pr: &PrState,
    subject: &str,
    contested: Option<&ContestedHandoff>,
    head: &str,
) -> Result<ApprovalGate> {
    let _chat_merge = crate::chat_merge::target_lock_wait(&crate::run::home(), &pr.url).await?;
    let store = ask::Questions::open();
    // An answer belongs to the commit its panel showed. A question recorded
    // for another head - or none recorded at all, as for a question filed
    // before heads were tracked - is never reused: a fix or rebase push made
    // a commit the owner has not seen, and their word does not carry over.
    let reusable = state.land_approval.as_ref().and_then(|a| {
        store
            .list_for_effects()
            .into_iter()
            .find(|q| q.id == a.question)
            .filter(|q| {
                q.status != ask::QuestionStatus::Abandoned
                    && state
                        .repair_grants
                        .last()
                        .is_none_or(|g| q.asked_at > g.receipt.at)
                    && state
                        .land_sync_recovery
                        .authorizations
                        .iter()
                        .rev()
                        .find(|auth| auth.consumed && auth.invalidated.is_none())
                        .is_none_or(|auth| q.asked_at > auth.consumed_at.unwrap_or(auth.at))
                    && (a.head.eq_ignore_ascii_case(head)
                        || q.resolution()
                            .as_deref()
                            .is_some_and(crate::merge_decision::stops))
            })
    });
    let reusable = match reusable {
        Some(q) if merge_consent_superseded(state, &q)? => None,
        other => other,
    };
    if reusable.is_none() {
        for stale in store.list_for_effects().into_iter().filter(|q| {
            q.run == state.id
                && q.node == APPROVAL_NODE
                && q.status.open()
                && !store.held_reply(&q.id)
        }) {
            let why =
                "the pull request head or operator decision changed; asked again for approval";
            if let Err(e) = store.update(&stale.id, |q| {
                q.abandon(why);
                Ok(())
            }) {
                tracing::warn!("could not retire the superseded approval question: {e:#}");
            }
        }
    }

    let q = match reusable {
        Some(mut q) => {
            if upgrade_repair_choice(&mut q, state) {
                q = store
                    .update(&q.id, |current| {
                        upgrade_repair_choice(current, state);
                        Ok(())
                    })?
                    .0;
            }
            q
        }
        None => {
            let worktree = match state.winner() {
                Some(w) => w.worktree.clone(),
                None => state.repo.clone(),
            };
            // The diff is built from the commit being approved, not from the
            // branch name, which may already point somewhere else.
            let head = if head.is_empty() {
                state
                    .winner()
                    .map_or_else(|| "HEAD".to_owned(), |w| w.branch.clone())
            } else {
                head.to_owned()
            };
            // The diff is against what the remote's base holds, never the
            // local branch of that name; unreadable means less evidence.
            let remote = &state.config.merge.remote;
            let tracking = format!("{remote}/{}", state.base_branch);
            let base = if git::rev_exists(&worktree, &tracking).await {
                tracking
            } else {
                String::new()
            };
            let range = format!("{base}...{head}");
            // A failed `git` must not decide the merge: the panel degrades to
            // less evidence and the owner still chooses. Merging because the
            // diff could not be read would be the worst of both.
            let numstat = if base.is_empty() {
                String::new()
            } else {
                git::git_raw(&worktree, &["diff", "--numstat", "-M", &range])
                    .await
                    .map(|o| o.stdout)
                    .unwrap_or_default()
            };
            let diff = if base.is_empty() {
                String::new()
            } else {
                git::diff(&worktree, &base, &head).await.unwrap_or_default()
            };
            let commits: Vec<String> = if base.is_empty() {
                Vec::new()
            } else {
                git::git_raw(
                    &worktree,
                    &[
                        "log",
                        "--reverse",
                        "--format=%s",
                        &format!("{base}..{head}"),
                    ],
                )
                .await
                .map(|o| o.stdout)
                .unwrap_or_default()
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(str::to_owned)
                .collect()
            };

            let w = words(&state.config.graph.language);
            let html = approval_panel(state, pr, &numstat, &diff, &commits, subject);
            let mut fresh = ask::Question::new(
                state.id.clone(),
                APPROVAL_NODE.to_owned(),
                "land".to_owned(),
                w.approval_summary(pr.number, subject),
                format!(
                    "{}\n\n{}",
                    approval_evidence(state),
                    w.approval_detail(&pr.url, &state.base_branch, subject, contested)
                ),
                approval_choices(state),
            );
            fresh.merge_target = Some(crate::merge_decision::Target {
                pr: pr.url.clone(),
                head: head.clone(),
                language: state.config.graph.language.clone(),
            });
            if fresh.choices.iter().any(|c| c == REPAIR) {
                fresh.actions.insert(
                    REPAIR.to_owned(),
                    ask::ChoiceAction::Resume {
                        run: state.id.clone(),
                    },
                );
                fresh.detail.push_str("\n\n`fix findings and re-review` runs one repair and bounded review on this PR; it does not approve a merge. A fresh decision follows the updated review and gate.");
            }
            for choice in fresh.choices.clone() {
                if crate::merge_decision::stops(&choice)
                    && choice != HOLD
                    && choice != crate::merge_decision::DISMISS
                {
                    fresh.actions.insert(
                        choice,
                        ask::ChoiceAction::Resume {
                            run: state.id.clone(),
                        },
                    );
                }
            }
            store
                .put_panel(&mut fresh, &html, &[])
                .context("write the merge approval panel")?;
            store
                .put_executable(&mut fresh)
                .context("file the merge approval question")?;
            state.land_approval = Some(LandApproval {
                question: fresh.id.clone(),
                head: head.clone(),
            });
            state.event(
                "land",
                format!("asking for merge approval ({})", fresh.short()),
            );
            state.save()?;
            if let Err(e) = ask::notify(&state.config.notify, &fresh).await {
                // A broken webhook is not a reason to lose the merge: the
                // question is already on disk and the web UI already shows
                // it, so the operator still has a way in.
                tracing::warn!(
                    "could not notify about merge approval question {}: {e:#} - \
                     the web UI is the only surface for it now",
                    fresh.short()
                );
            }
            fresh
        }
    };

    Ok(match q.status {
        ask::QuestionStatus::Open => ApprovalGate::Pending,
        // Nobody answered before `state.config.graph.answer_timeout` passed,
        // or the question was closed with no decision recorded underneath
        // this run - either way there is nothing left to wait on.
        ask::QuestionStatus::Abandoned => ApprovalGate::Held,
        // The merge gate does not speak `--thread`: an owner who talked back
        // instead of choosing never reaches `Answered`, so this arm only
        // ever sees an actual decision.
        ask::QuestionStatus::Answered => match approval(q.resolution().as_deref()) {
            Approval::Merge => ApprovalGate::Approved,
            Approval::Repair if !state.reviews.is_empty() => {
                if !state.merge_repairs.iter().any(|r| r.question == q.id) {
                    state.merge_repairs.push(crate::run::MergeRepair {
                        question: q.id.clone(),
                        head: head.to_owned(),
                        pr: pr.url.clone(),
                        reviews: state.reviews.clone(),
                        gate: state.gate.clone(),
                        gate_head: state.gate_head.clone(),
                        gate_fixes: state.gate_fixes.clone(),
                        pre_gate: state.pre_gate.clone(),
                        phase: crate::run::MergeRepairPhase::Requested,
                        failure: None,
                    });
                    state.land_approval = None;
                    state.event(
                        "repair",
                        "owner requested fix findings and re-review; merge is not approved",
                    );
                    state.save()?;
                }
                ApprovalGate::Repair
            }
            Approval::Repair | Approval::Hold => ApprovalGate::Held,
        },
    })
}

/// Fold a rollup's entries into one verdict plus the failing checks' labels.
/// No I/O. An empty rollup is `Unknown`, never green.
fn rollup_verdict(rollup: &[GhCheck]) -> (Checks, Vec<String>) {
    let mut failing = Vec::new();
    let mut pending = false;
    let mut unknown = false;
    for check in rollup {
        match check.verdict() {
            Verdict::Pass => {}
            Verdict::Pending => pending = true,
            Verdict::Fail => failing.push(check.label()),
            Verdict::Unknown => unknown = true,
        }
    }
    let checks = if rollup.is_empty() {
        Checks::Unknown
    } else if pending {
        Checks::Pending
    } else if !failing.is_empty() {
        Checks::Red
    } else if unknown {
        Checks::Unknown
    } else {
        Checks::Green
    };
    (checks, failing)
}

/// Parse `gh pr view --json url,number,state,statusCheckRollup,reviews,comments`
/// output into a [`PrState`]. No I/O.
pub fn parse_pr(json: &str) -> Result<PrState> {
    let raw: GhPr = serde_json::from_str(json).context("parse `gh pr view --json ...` output")?;
    let state = match raw.state.to_ascii_uppercase().as_str() {
        "OPEN" => PrLifecycle::Open,
        "MERGED" => PrLifecycle::Merged,
        "CLOSED" => PrLifecycle::Closed,
        other => bail!("unknown pull request state `{other}`"),
    };

    let (checks, failing) = rollup_verdict(&raw.status_check_rollup);

    let mut review_comments = Vec::new();
    for r in raw.reviews {
        push_if_outstanding(
            &mut review_comments,
            ReviewComment {
                author: r.author.login,
                path: None,
                line: None,
                body: r.body,
            },
        );
    }
    for c in raw.comments {
        push_if_outstanding(
            &mut review_comments,
            ReviewComment {
                author: c.author.login,
                path: None,
                line: None,
                body: c.body,
            },
        );
    }

    Ok(PrState {
        url: raw.url,
        number: raw.number,
        state,
        checks,
        failing,
        review_comments,
        blocking: Blocking::of(&raw.merge_state_status),
    })
}

/// One rollup entry as the release watcher reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckView {
    pub name: String,
    pub verdict: Verdict,
    /// Workflow run behind the check, when its url names one.
    pub run: Option<String>,
    pub url: Option<String>,
}

/// A pull request's lifecycle, head commit and per-check verdicts, without
/// [`rollup_verdict`]'s aggregation (a pending check anywhere hides a failure
/// from it, which is exactly what the release watcher must not inherit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RollupView {
    pub url: String,
    pub number: u64,
    pub state: PrLifecycle,
    pub head: String,
    pub checks: Vec<CheckView>,
}

/// Parse `gh pr view --json url,number,state,headRefOid,statusCheckRollup`
/// output. No I/O.
pub(crate) fn parse_rollup(json: &str) -> Result<RollupView> {
    let raw: GhPr = serde_json::from_str(json).context("parse `gh pr view --json ...` output")?;
    let state = match raw.state.to_ascii_uppercase().as_str() {
        "OPEN" => PrLifecycle::Open,
        "MERGED" => PrLifecycle::Merged,
        "CLOSED" => PrLifecycle::Closed,
        other => bail!("unknown pull request state `{other}`"),
    };
    let checks = raw
        .status_check_rollup
        .iter()
        .map(|c| CheckView {
            name: c.label(),
            verdict: c.verdict(),
            run: c.url().and_then(run_of),
            url: c.url().map(str::to_owned),
        })
        .collect();
    Ok(RollupView {
        url: raw.url,
        number: raw.number,
        state,
        head: raw.head_ref_oid,
        checks,
    })
}

/// Read just a pull request's lifecycle state - open, merged, or closed -
/// with none of the checks/reviews/comments [`land`] itself needs to decide
/// what to do next.
///
/// For a caller that only ever wants one fact and must not risk anything
/// else: `magi fold --merged` uses this to confirm a URL the operator hands
/// it is actually a merged pull request *before* touching a run's state, so a
/// typo or a still-open PR fails loudly instead of quietly recording a merge
/// that never happened.
pub async fn lifecycle(repo: &Path, pr_url: &str) -> Result<PrLifecycle> {
    let view = gh(
        repo,
        &[
            "pr".to_owned(),
            "view".to_owned(),
            pr_url.to_owned(),
            "--json".to_owned(),
            "state".to_owned(),
        ],
    )
    .await?;
    if !view.ok {
        bail!("gh pr view {pr_url}: {}", view.combined());
    }
    // `parse_pr` reads every other field of `GhPr` as its serde default
    // (empty string, empty vec, zero) when this narrower `--json` selection
    // does not carry them - harmless, since only `.state` is read back.
    Ok(parse_pr(&view.stdout)?.state)
}

/// A pull request the operator merged outside of `land::land`'s own loop,
/// found by asking GitHub about the run's own winning branch rather than
/// requiring the operator to go and find the URL themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalMerge {
    /// The pull request's URL, ready to hand to [`correct_manual_merge`].
    pub url: String,
    /// The pull request's number.
    pub number: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhMergedPr {
    url: String,
    number: u64,
    merged_at: String,
    base_ref_name: String,
}

/// Pure half of [`find_external_merge`]: given the raw `gh pr list --head
/// <branch> --state merged --json url,number,mergedAt,baseRefName` output,
/// decide whether exactly one of the pull requests it lists could actually
/// be *this* run's.
///
/// A branch name alone does not prove it: [`RunState::branch_for`] derives it
/// from the run's own short id, so a collision with some other, unrelated
/// task's merged pull request from a same-named branch is rare but not
/// impossible once branches are deleted and ids run out. Filtering on
/// `base_ref_name` (the branch this run actually targets) and `merged_at`
/// (which cannot predate the run itself) rules that case out. More than one
/// survivor is exactly as uninformative as zero — something this run cannot
/// tell apart from another — so only a unique survivor is returned.
fn pick_merged_pr(
    json: &str,
    base_branch: &str,
    created_at: Timestamp,
) -> Result<Option<ExternalMerge>> {
    pick_merged_pr_with(json, base_branch, created_at, false)
}

fn pick_merged_pr_with(
    json: &str,
    base_branch: &str,
    created_at: Timestamp,
    reject_ambiguous: bool,
) -> Result<Option<ExternalMerge>> {
    let raw: Vec<GhMergedPr> =
        serde_json::from_str(json).context("parse `gh pr list ... --json ...` output")?;
    let mut matches: Vec<ExternalMerge> = Vec::new();
    for pr in raw {
        if pr.base_ref_name != base_branch {
            continue;
        }
        let Ok(merged_at) = pr.merged_at.parse::<Timestamp>() else {
            continue;
        };
        if merged_at < created_at {
            continue;
        }
        matches.push(ExternalMerge {
            url: pr.url,
            number: pr.number,
        });
    }
    anyhow::ensure!(
        !reject_ambiguous || matches.len() <= 1,
        "multiple merged pull requests match this run; merge evidence is ambiguous"
    );
    if matches.len() == 1 {
        Ok(matches.pop())
    } else {
        Ok(None)
    }
}

/// What `gh pr list --head <branch> --base <base> --state open` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenPr {
    /// Nothing open: the caller creates one.
    None,
    /// Exactly one: the caller adopts it instead of creating a second.
    One {
        /// The pull request's URL.
        url: String,
        /// Its current title.
        title: String,
    },
    /// More than one: magi does not pick between them.
    Many(Vec<String>),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhOpenPr {
    // `url` and `baseRefName` are required: a record missing either must be a
    // parse error, not a pull request that silently fails the base filter and
    // reads as "none open" (which would go on to create a duplicate).
    url: String,
    #[serde(default)]
    title: String,
    base_ref_name: String,
    // A fork's branch of the same name is not the task head; `gh pr list --head`
    // matches by branch name alone, so the filter has to be ours.
    #[serde(default)]
    is_cross_repository: bool,
}

/// Pure half of [`find_open_pr`]: classify the raw `--json
/// number,url,title,baseRefName` output. Entries whose base is not `base` are
/// dropped even though the query already filtered on it, so a stub or an old
/// `gh` that ignores `--base` cannot get a pull request into the wrong branch
/// adopted.
pub fn pick_open_pr(json: &str, base: &str) -> Result<OpenPr> {
    let raw: Vec<GhOpenPr> =
        serde_json::from_str(json).context("parse `gh pr list ... --json ...` output")?;
    let mut hits: Vec<GhOpenPr> = raw
        .into_iter()
        .filter(|p| p.base_ref_name == base && !p.is_cross_repository)
        .collect();
    Ok(match hits.len() {
        0 => OpenPr::None,
        1 => {
            let p = hits.remove(0);
            OpenPr::One {
                url: p.url,
                title: p.title,
            }
        }
        _ => OpenPr::Many(hits.into_iter().map(|p| p.url).collect()),
    })
}

/// Open pull requests whose head is `branch` and whose base is `base`. A
/// failing `gh` is an error carrying its own output, never "none": guessing
/// there is how a duplicate gets created.
pub async fn find_open_pr(repo: &Path, branch: &str, base: &str) -> Result<OpenPr> {
    find_open_pr_with(Path::new("gh"), repo, branch, base).await
}

pub(crate) async fn find_open_pr_with(
    program: &Path,
    repo: &Path,
    branch: &str,
    base: &str,
) -> Result<OpenPr> {
    let out = gh_with(
        program,
        repo,
        &[
            "pr".to_owned(),
            "list".to_owned(),
            "--head".to_owned(),
            branch.to_owned(),
            "--base".to_owned(),
            base.to_owned(),
            "--state".to_owned(),
            "open".to_owned(),
            "--json".to_owned(),
            "number,url,title,baseRefName,isCrossRepository".to_owned(),
        ],
    )
    .await?;
    if !out.ok {
        bail!("gh pr list failed: {}", out.combined());
    }
    pick_open_pr(&out.stdout, base)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPrHead {
    head_ref_name: String,
    base_ref_name: String,
    state: String,
    // Required, like `GhOpenPr`'s fields: a record that cannot say whether the
    // head lives in a fork must be a parse error, never "same repository".
    is_cross_repository: bool,
    // Required too: it is what ties the pull request to the commits that were
    // actually proven to be on the base.
    head_ref_oid: String,
}

/// Why [`closable`] said no, and whether asking again later could say yes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// A later attempt may succeed (the head moved, the view was unreadable);
    /// `false` means this pull request is simply not the run's to close.
    pub retry: bool,
    /// What was wrong.
    pub why: String,
}

impl Refusal {
    fn final_(why: String) -> Self {
        Self { retry: false, why }
    }
}

/// Pure half of [`close_superseded_pr`]: read `gh pr view --json
/// headRefName,baseRefName,state,isCrossRepository` and say whether closing
/// is safe, `Err` carrying the reason when it is not.
///
/// Closing is outward-facing, so every property is checked on what the forge
/// says now, not on what magi recorded: the head must be exactly `branch` in
/// this repository (a fork's branch of the same name is somebody else's), the
/// base must be `base`, and the pull request must still be open.
pub fn closable(
    json: &str,
    branch: &str,
    base: &str,
    verified: &[String],
) -> std::result::Result<(), Refusal> {
    let pr: GhPrHead = serde_json::from_str(json).map_err(|e| Refusal {
        retry: true,
        why: format!("could not read the pull request ({e})"),
    })?;
    if pr.head_ref_name != branch {
        return Err(Refusal::final_(format!(
            "its head is `{}`, not this run's `{branch}`",
            pr.head_ref_name
        )));
    }
    if pr.is_cross_repository {
        return Err(Refusal::final_("its head lives in a fork".to_owned()));
    }
    if pr.base_ref_name != base {
        return Err(Refusal::final_(format!(
            "it targets `{}`, not `{base}`",
            pr.base_ref_name
        )));
    }
    if !pr.state.eq_ignore_ascii_case("open") {
        return Err(Refusal::final_(format!(
            "it is already {}",
            pr.state.to_ascii_lowercase()
        )));
    }
    // Last, so a pull request that is not this run's at all is reported as
    // such. A head that is this branch but not a commit checked against the
    // base (somebody pushed since) may well get checked next time: retry.
    if !verified.contains(&pr.head_ref_oid) {
        return Err(Refusal {
            retry: true,
            why: format!(
                "its head {} is not a commit this run checked against the base",
                crate::already::short_sha(&pr.head_ref_oid)
            ),
        });
    }
    Ok(())
}

/// Does `remote` point at something a forge could host - a URL or an scp-style
/// `user@host:path` - rather than a filesystem path or nothing at all? Judged
/// from the URL alone, so it answers the same on every machine, whatever `gh`
/// happens to be installed or logged in to.
async fn remote_is_forge(repo: &Path, remote: &str) -> bool {
    let Ok(url) = git::git(repo, &["remote", "get-url", remote]).await else {
        return false;
    };
    is_forge_url(url.trim())
}

fn is_forge_url(url: &str) -> bool {
    url.contains("://") && !url.starts_with("file://")
        || url
            .split_once(':')
            .is_some_and(|(host, _)| host.contains('@') && !host.contains(['/', '\\']))
}

/// Does this `gh` failure mean there is no GitHub to ask, as opposed to a
/// request that failed?
fn forge_unavailable(message: &str) -> bool {
    message.contains("known GitHub host") || message.contains("spawn gh")
}

/// The comment left on a pull request closed because its change is already on
/// the base.
pub fn superseded_comment(base: &str, evidence: &crate::already::Evidence) -> String {
    let how = match evidence.proof {
        crate::already::Proof::PatchId => format!(
            "carried by commit {} on `{base}` with the same patch",
            evidence.names()
        ),
        crate::already::Proof::Ancestry => {
            format!("already in the history of `{base}` as {}", evidence.names())
        }
        crate::already::Proof::Tree => format!(
            "already part of `{base}` (merging this branch changes nothing at {})",
            crate::already::short_sha(&evidence.tip)
        ),
    };
    format!(
        "Closing: everything this branch adds is {how}, so there is nothing left to \
         land. This pull request was closed automatically after that was verified; \
         reopen it if you disagree."
    )
}

/// Close the open pull request for `branch`, if there is one and it is
/// provably this run's, with a comment naming what supersedes it. `Ok(Ok(url))` is
/// the URL closed; `Ok(Err(why))` is a final "nothing to close" (no pull request,
/// not this run's, no forge); `Err` is anything a later attempt could resolve (a
/// failed `gh` call, a head that moved since it was checked), which the caller
/// must not treat as settled.
///
/// The recorded `state.pr` is preferred, else the forge is asked for an open
/// pull request on `branch`; either way the candidate is re-read and passed
/// through [`closable`] before anything is written; `verified` lists the
/// commits proven to be on the base, and the pull request's head must be one.
pub async fn close_superseded_pr(
    state: &mut RunState,
    branch: &str,
    evidence: &crate::already::Evidence,
    verified: &[String],
) -> Result<std::result::Result<String, String>> {
    let repo = state.repo.clone();
    let base = state.base_branch.clone();
    let url = match state.pr.as_ref().filter(|p| p.state == "open") {
        Some(p) => p.url.clone(),
        // No recorded pull request. A forge that cannot be asked at all (no
        // GitHub remote, no `gh`) says nothing about this run, so that is
        // "none found"; any other lookup failure is an error, because "could
        // not look" is not "nothing there" and the caller must retry.
        None if !remote_is_forge(&repo, &state.config.merge.remote).await => {
            return Ok(Err(
                "the remote is not a forge, so there is no pull request".to_owned(),
            ));
        }
        None => match find_open_pr(&repo, branch, &base).await {
            Err(e) if forge_unavailable(&format!("{e:#}")) => {
                return Ok(Err(format!("no forge to ask: {e:#}")));
            }
            Err(e) => return Err(e),
            Ok(OpenPr::One { url, .. }) => url,
            Ok(OpenPr::None) => return Ok(Err("no open pull request".to_owned())),
            Ok(OpenPr::Many(urls)) => {
                return Ok(Err(format!(
                    "{} open pull requests name it; not choosing between them",
                    urls.len()
                )));
            }
        },
    };
    let view = gh(
        &repo,
        &[
            "pr".to_owned(),
            "view".to_owned(),
            url.clone(),
            "--json".to_owned(),
            "headRefName,headRefOid,baseRefName,state,isCrossRepository".to_owned(),
        ],
    )
    .await?;
    if !view.ok {
        bail!("gh pr view {url} failed: {}", view.combined());
    }
    if let Err(refusal) = closable(&view.stdout, branch, &base, verified) {
        // A pull request whose head cannot be tied to what was proven is not
        // one to walk away from: the caller keeps the run resumable.
        if refusal.retry {
            bail!("left {url} open: {}", refusal.why);
        }
        return Ok(Err(format!("left {url} open: {}", refusal.why)));
    }
    let out = gh(
        &repo,
        &[
            "pr".to_owned(),
            "close".to_owned(),
            url.clone(),
            "--comment".to_owned(),
            superseded_comment(&base, evidence),
        ],
    )
    .await?;
    if !out.ok {
        bail!("gh pr close {url} failed: {}", out.combined());
    }
    if let Some(p) = state.pr.as_mut().filter(|p| p.url == url) {
        p.state = "closed".to_owned();
    }
    Ok(Ok(url))
}

/// `gh pr edit <url> --title <title>`, for an adopted pull request whose title
/// differs from the one this run computed. Only the title: the body may have
/// been edited by the owner and cannot be compared.
pub async fn set_pr_title(state: &mut RunState, repo: &Path, url: &str, title: &str) -> Result<()> {
    let (title, _) = crate::github_text::prepare(state, title, "");
    edit_pr_title(repo, url, &title).await
}

/// [`set_pr_title`] for a title the owner explicitly chose to post unmodified
/// (`github_text::POST_ORIGINAL` or `github_text::USE_REWRITE`): the posting
/// gate is skipped on purpose.
pub async fn set_pr_title_verbatim(repo: &Path, url: &str, title: &str) -> Result<()> {
    edit_pr_title(repo, url, title).await
}

/// Post both fields of the owner's chosen rewrite to an adopted pull request,
/// unmodified and without the posting gate.
pub async fn set_pr_text_verbatim(repo: &Path, url: &str, title: &str, body: &str) -> Result<()> {
    let out = gh(
        repo,
        &[
            "pr".to_owned(),
            "edit".to_owned(),
            url.to_owned(),
            "--title".to_owned(),
            title.to_owned(),
            "--body".to_owned(),
            body.to_owned(),
        ],
    )
    .await
    .map_err(|_| anyhow::anyhow!("could not run gh pr edit for the chosen rewrite"))?;
    if !out.ok {
        // Command output may echo the chosen text; keep it out of run events.
        bail!("gh pr edit failed while posting the chosen rewrite");
    }
    Ok(())
}

async fn edit_pr_title(repo: &Path, url: &str, title: &str) -> Result<()> {
    let out = gh(
        repo,
        &[
            "pr".to_owned(),
            "edit".to_owned(),
            url.to_owned(),
            "--title".to_owned(),
            title.to_owned(),
        ],
    )
    .await?;
    if !out.ok {
        bail!("gh pr edit failed: {}", out.combined());
    }
    Ok(())
}

/// Ask GitHub whether this run's winning candidate branch was actually merged
/// somewhere `land::land`'s own loop never saw — the gap `magi fold
/// --merged` exists to close, minus the operator having to find the URL by
/// hand.
///
/// `Ok(None)` covers every case where nothing can be said with confidence: no
/// winner decided yet (nothing to check a branch for), no merged pull request
/// found, or [`pick_merged_pr`] found more than one candidate and would not
/// guess between them. Never wired to a weaker, URL-less signal like
/// [`branch_is_ancestor`] — a caller wanting that has to ask for it
/// separately, precisely because it cannot drive an automatic correction on
/// its own (see that function's own doc).
pub async fn find_external_merge(state: &RunState) -> Result<Option<ExternalMerge>> {
    let Some(winner) = state.winner() else {
        return Ok(None);
    };
    find_external_merge_with(
        state,
        state.pr_head.as_deref().unwrap_or(&winner.branch),
        false,
    )
    .await
}

/// Reopening needs proof of absence, not merely failure to identify one PR.
pub(crate) async fn find_external_merge_for_reopen(
    state: &RunState,
) -> Result<Option<ExternalMerge>> {
    let Some(branch) = state.pr_branch() else {
        anyhow::ensure!(
            state.pr.is_none() && state.pr_pushed_head.is_none(),
            "run has public PR evidence but no known branch to check"
        );
        return Ok(None);
    };
    find_external_merge_with(state, branch, true).await
}

async fn find_external_merge_with(
    state: &RunState,
    branch: &str,
    reject_ambiguous: bool,
) -> Result<Option<ExternalMerge>> {
    let out = gh(
        &state.repo,
        &[
            "pr".to_owned(),
            "list".to_owned(),
            "--head".to_owned(),
            branch.to_owned(),
            "--state".to_owned(),
            "merged".to_owned(),
            "--json".to_owned(),
            "url,number,mergedAt,baseRefName".to_owned(),
        ],
    )
    .await?;
    if !out.ok {
        bail!("gh pr list --head {branch}: {}", out.combined());
    }
    if reject_ambiguous {
        pick_merged_pr_with(&out.stdout, &state.base_branch, state.created_at, true)
    } else {
        pick_merged_pr(&out.stdout, &state.base_branch, state.created_at)
    }
}

/// Whether `branch` is, right now, an ancestor of `base_branch` in the local
/// git graph — the weaker, URL-less signal that a branch landed somewhere.
///
/// Deliberately never consulted by [`find_external_merge`]: a base branch
/// that has moved since the run started can make an old, abandoned branch
/// look like an ancestor of the *current* base for reasons that have nothing
/// to do with a merge (a later commit that happens to supersede it, an
/// unrelated squash), and there is no pull request URL here to confirm
/// against or to land through anyway. Its only honest use is a weaker
/// notice — "this looks merged, go check" — never an automatic rewrite of
/// `status`/`merge`.
pub async fn branch_is_ancestor(repo: &Path, branch: &str, base_branch: &str) -> Result<bool> {
    let out = tokio::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", branch, base_branch])
        .current_dir(repo)
        .quiet()
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("spawn git merge-base --is-ancestor")?;
    Ok(out.status.success())
}

/// Parse `host/owner/repo` out of a forge URL, with no network access.
///
/// The host is part of the slug, not discarded: `owner/repo` alone would
/// treat `github.example.com/o/r` and `github.com/o/r` as the same
/// repository, which is exactly the mix-up the same-repo guard exists to
/// catch. Returns `None` for anything that doesn't have a `<host>/<path>`
/// shape at all.
fn forge_slug(url: &str) -> Option<(String, &str)> {
    let rest = url.rsplit("://").next()?;
    let (host, path) = rest.split_once('/')?;
    if host.is_empty() {
        return None;
    }
    Some((host.to_ascii_lowercase(), path))
}

/// Parse `host/owner/repo` out of a GitHub pull request URL, with no network
/// access - the first half of the same-repo guard [`correct_manual_merge`]
/// applies before it writes anything.
///
/// Returns `None` for anything that does not look like
/// `https://<host>/<owner>/<repo>/pull/<n>`, which the caller treats as
/// fail-closed: a URL this cannot make sense of refuses rather than guesses.
pub(crate) fn slug_of_pr_url(url: &str) -> Option<String> {
    let (host, path) = forge_slug(url)?;
    let mut segments = path.split('/');
    let owner = segments.next()?;
    let repo = segments.next()?;
    let kind = segments.next()?;
    if owner.is_empty() || repo.is_empty() || kind != "pull" {
        return None;
    }
    Some(format!("{host}/{owner}/{repo}"))
}

/// Parse `host/owner/repo` out of a plain repository URL (no `/pull/<n>`
/// suffix), the shape `gh repo view --json url` returns - the other half of
/// the same-repo guard, matched against [`slug_of_pr_url`]'s output.
fn slug_of_repo_url(url: &str) -> Option<String> {
    let (host, path) = forge_slug(url)?;
    let mut segments = path.split('/');
    let owner = segments.next()?;
    let repo = segments.next()?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{host}/{owner}/{repo}"))
}

/// Refuse to correct a run against a pull request from a different
/// repository than the one it is recorded against.
///
/// This is the guard the shun/8c75 incident argued for: an operator ran
/// `magi fold --merged <shun PR url>` meaning to correct an old `Blocked` run
/// in a different repository, omitted the run id, and the id defaulted to
/// this machine's most recently created run - an unrelated, still-in-progress
/// run in a completely different repository - which then had its `status`
/// rewritten to `merged` from a pull request it had nothing to do with.
/// `correct_manual_merge` now requires an explicit id (see `magi fold`'s own
/// CLI help), but a mistyped or stale id could still name a run in a
/// different repository than the one the URL belongs to, so this checks that
/// independently rather than trusting the id alone.
///
/// Comparison is case-insensitive - GitHub owner/repo names are - and a
/// mismatch names both slugs rather than just refusing, so an operator whose
/// local checkout's `origin` is a fork of the repository the pull request was
/// opened against (a legitimate setup this cannot tell apart from a genuine
/// mix-up) can judge for themselves rather than being blocked with no way to
/// see why.
pub(crate) fn ensure_same_repo(run_repo_slug: &str, pr_repo_slug: &str) -> Result<()> {
    if run_repo_slug.eq_ignore_ascii_case(pr_repo_slug) {
        return Ok(());
    }
    bail!(
        "refusing to correct this run: it is recorded against {run_repo_slug}, but the pull \
         request URL belongs to {pr_repo_slug} - pass the run id whose repository the URL \
         actually belongs to (or, if `origin` is a fork opened against a different upstream, \
         verify by hand before treating this as a false positive)"
    );
}

/// Ask the forge which `host/owner/repo` a local checkout's `origin` remote
/// actually resolves to, for the same-repo guard in [`correct_manual_merge`].
///
/// Asking `gh` rather than parsing `git remote -v` locally is deliberate: it
/// normalizes case, SSH vs. HTTPS remotes, and a renamed or transferred
/// repository the same way GitHub itself would recognize it, so the
/// comparison in [`ensure_same_repo`] is against the same canonical slug on
/// both sides. Reads `url` rather than `nameWithOwner` so the host is part of
/// the answer too - `nameWithOwner` alone cannot tell a `github.com` repo from
/// a same-named one on a GitHub Enterprise host.
async fn repo_slug(repo: &Path) -> Result<String> {
    let out = gh(
        repo,
        &[
            "repo".to_owned(),
            "view".to_owned(),
            "--json".to_owned(),
            "url".to_owned(),
        ],
    )
    .await?;
    if !out.ok {
        bail!("gh repo view --json url: {}", out.combined());
    }
    #[derive(Debug, Deserialize)]
    struct GhRepo {
        url: String,
    }
    let parsed: GhRepo = serde_json::from_str(&out.stdout)
        .with_context(|| format!("parse `gh repo view` output: {}", out.stdout.trim()))?;
    slug_of_repo_url(&parsed.url)
        .with_context(|| format!("could not parse a host/owner/repo out of {}", parsed.url))
}

/// Confirm `url` is actually a merged pull request, then rewrite `state`'s
/// `status` and `merge` exactly as the automatic land loop (`land::land`)
/// would have written them had magi opened and merged this pull request
/// itself.
///
/// This is `magi fold --merged`'s whole implementation, and also what the
/// web `fold-merged` route calls once it has a URL in hand — an operator
/// recovery path for a merge magi could not finish on its own: a PR title too
/// long for the GraphQL mutation, `gh pr create` unreachable, a stale token -
/// closed by hand with a pull request magi never opened and so never
/// recorded. Reusing `land::land` rather than writing `status`/`merge`
/// directly keeps this one authoritative: a merged pull request decides
/// `Step::Done { merged: true }` on the very first read, before any of
/// `land`'s own checks/fix/rebase machinery can run, which is what makes it
/// safe to call here even though this pull request was never magi's own.
///
/// [`ensure_same_repo`] is checked before anything else: a pull request from
/// a different repository than the one `state` is recorded against is
/// refused outright, regardless of its lifecycle. This is the guard for a
/// URL an *operator* hands in - the CLI or the web route - where a stale or
/// mistyped run id could otherwise get corrected from an unrelated
/// repository's pull request (see the shun/8c75 incident in `magi fold`'s own
/// CLI help). The automatic janitor sweep (`clean::reconcile_external_merges`)
/// goes through [`correct_confirmed_external_merge`] instead, which skips
/// this check: its `url` was never operator-supplied, it comes from
/// [`find_external_merge`] querying `gh` from inside `state.repo` itself, so
/// it is already guaranteed to name a pull request in that same repository -
/// re-deriving and re-checking the repository here would only be a second
/// `gh repo view` call that can fail for reasons that have nothing to do with
/// correctness (a rate limit, a network blip), turning a self-heal that would
/// otherwise have succeeded into a run left `Blocked` for another pass.
///
/// [`lifecycle`] is checked next and separately so a mistyped or still-open
/// URL fails loudly without writing anything, rather than handing an open
/// pull request to the full autonomous loop by accident.
///
/// Correcting `status` this way does not run `bump::after_merge`
/// (`src/bump.rs`): that call is made only from `graph::Runner::run_land`,
/// which this path never goes through. A release version bump the change
/// might have earned is therefore not filed automatically and has to be
/// requested by hand - recorded as an event on the run so the gap is visible
/// to whoever reads it later, not just wherever this was called from. Follow-up
/// tasks for findings the merge left open (`crate::followup`) *are* filed here.
///
/// Returns the status before and after, so every caller (CLI, janitor, web
/// route) can build its own log line or response from the same pair rather
/// than each re-deriving it.
pub async fn correct_manual_merge(
    state: &mut RunState,
    url: &str,
) -> Result<(RunStatus, RunStatus)> {
    let Some(pr_slug) = slug_of_pr_url(url) else {
        bail!(
            "could not parse an owner/repo out of {url}; refusing to guess which repository \
             this pull request belongs to"
        );
    };
    let run_slug = repo_slug(&state.repo).await?;
    ensure_same_repo(&run_slug, &pr_slug)?;
    correct_merge(state, url).await
}

/// The janitor's own entry point into the same correction
/// [`correct_manual_merge`] performs for an operator-supplied URL, minus the
/// same-repo guard - see that function's own doc for why skipping it here is
/// safe rather than a hole: [`clean::reconcile_external_merges`] only ever
/// calls this with a `url` [`find_external_merge`] already found by querying
/// `state.repo`'s own remote, so the guard could never do anything here but
/// fail on its own transient errors.
///
/// [`crate::clean`] is the only caller; `pub(crate)` rather than private only
/// because it lives in a different module.
pub(crate) async fn correct_confirmed_external_merge(
    state: &mut RunState,
    url: &str,
) -> Result<(RunStatus, RunStatus)> {
    correct_merge(state, url).await
}

/// Same pull request, same repository: the url, or the number within one repo.
fn names_same_pr(a: &RunState, url: &str, number: u64, repo: &Path) -> bool {
    let Some(pr) = a.pr.as_ref() else {
        return false;
    };
    if !url.is_empty()
        && pr
            .url
            .trim_end_matches('/')
            .eq_ignore_ascii_case(url.trim_end_matches('/'))
    {
        return true;
    }
    number > 0
        && pr.number == number
        && match (a.repo.canonicalize(), repo.canonicalize()) {
            (Ok(x), Ok(y)) => x == y,
            _ => a.repo == repo,
        }
}

/// Rewrite `pr.state` to a final state on every run record under `home` that
/// `decide` picks, and report how many were rewritten.
///
/// Lifecycle writes through to other runs are deliberately narrow (task-head
/// ownership is recorded separately): only a **terminal** run (never one a
/// driver may still be writing), only a proven-stopped driver with no daemon
/// claim (the shared liveness judge), only a record
/// whose `pr.state` is still `open`, and only `merged` / `closed` ever goes in.
/// The record is read as folding reads it (no schema check: every bump so far
/// only added fields, and the whole struct round-trips) and written through
/// [`RunState::save_under`], the path every record uses, so nothing but
/// `pr.state` and an event line changes (and `updated_at`, as for any save).
/// A run that cannot be read or written is skipped with a warning.
fn rewrite_open_prs(
    home: &Path,
    decide: &mut dyn FnMut(&RunState) -> Option<PrLifecycle>,
) -> usize {
    let now = Timestamp::now();
    let mut changed = 0;
    for id in crate::run::list_ids_in(&home.join("runs")) {
        let path = home.join("runs").join(&id).join("run.json");
        let read = || {
            let body = std::fs::read_to_string(&path).ok()?;
            serde_json::from_str::<RunState>(&body).ok()
        };
        // Do not contend with recovery of unrelated runs. This first read is
        // only a filter; every write still uses the record read under its lock.
        let Some(snapshot) = read() else {
            continue;
        };
        if !snapshot.status.done()
            || snapshot.pr.as_ref().is_none_or(|p| p.state != "open")
            || !matches!(
                decide(&snapshot),
                Some(PrLifecycle::Merged | PrLifecycle::Closed)
            )
        {
            continue;
        }
        let Ok(_owner) = crate::pr_head::owner_lock(home, &id) else {
            continue;
        };
        let Some(mut state) = read() else {
            continue;
        };
        if !state.status.done()
            || state.pr.as_ref().is_none_or(|p| p.state != "open")
            || state.liveness_under(home, crate::daemon::is_working_on(home, &id, now))
                != crate::run::Liveness::Dead
        {
            continue;
        }
        let Some(to @ (PrLifecycle::Merged | PrLifecycle::Closed)) = decide(&state) else {
            continue;
        };
        if let Some(pr) = state.pr.as_mut() {
            pr.state = to.as_str().to_owned();
        }
        let url = state.pr.as_ref().map(|p| p.url.clone()).unwrap_or_default();
        state.event(
            "land",
            format!("recorded {url} as {}: another run settled it", to.as_str()),
        );
        match state.save_under(home) {
            Ok(()) => changed += 1,
            Err(e) => tracing::warn!("write pr state through to run {id}: {e:#}"),
        }
    }
    changed
}

/// A run reached a final state for its pull request: tell every other terminal
/// run in the same repository that names the same pull request (handed-over
/// predecessors, blocked attempts, anything), so their records stop saying
/// `open`. Best effort; `run`'s own record is the caller's.
pub(crate) fn write_pr_state_through(run: &RunState, to: PrLifecycle) {
    if to == PrLifecycle::Open {
        return;
    }
    let Some(home) = crate::run::try_home() else {
        return;
    };
    write_pr_state_through_in(&home, run, to);
}

pub(crate) fn write_pr_state_through_in(home: &Path, run: &RunState, to: PrLifecycle) -> usize {
    let Some(pr) = run.pr.as_ref() else {
        return 0;
    };
    let (url, number) = (pr.url.clone(), pr.number);
    rewrite_open_prs(home, &mut |other| {
        (other.id != run.id && names_same_pr(other, &url, number, &run.repo)).then_some(to)
    })
}

/// Terminal runs whose record still says their pull request is open, as
/// `(run id, repo, url)`, for [`repair_stale_pr_states`].
pub(crate) fn stale_open_prs(home: &Path) -> Vec<(String, PathBuf, String)> {
    let now = Timestamp::now();
    let mut out = Vec::new();
    for id in crate::run::list_ids_in(&home.join("runs")) {
        let path = home.join("runs").join(&id).join("run.json");
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(state) = serde_json::from_str::<RunState>(&body) else {
            continue;
        };
        if let Some(pr) = state.pr.as_ref()
            && state.status.done()
            && pr.state == "open"
            && !pr.url.is_empty()
            && !crate::daemon::is_working_on(home, &id, now)
        {
            out.push((id, state.repo.clone(), pr.url.clone()));
        }
    }
    out
}

/// Apply forge answers (`pr url -> state`) to every stale terminal record.
/// A url with no answer (the forge was unreadable) changes nothing.
pub(crate) fn apply_pr_states(home: &Path, known: &BTreeMap<String, PrLifecycle>) -> usize {
    rewrite_open_prs(home, &mut |s| {
        s.pr.as_ref().and_then(|p| known.get(&p.url)).copied()
    })
}

/// Observe terminal records' open pull requests, with a bounded rotating scan.
/// Rewrite settled PRs and record conclusive stale-base observations separately
/// from the synchronization budget. Unknown answers leave evidence unchanged.
pub async fn repair_stale_pr_states(home: &Path, max_lookups: usize) -> (usize, usize) {
    let mut known = BTreeMap::new();
    let mut failed = 0;
    let mut observed = 0;
    let mut groups = BTreeMap::<String, (PathBuf, Vec<String>)>::new();
    for (id, repo, url) in stale_open_prs(home) {
        groups
            .entry(url)
            .or_insert_with(|| (repo, Vec::new()))
            .1
            .push(id);
    }
    let mut groups = groups.into_iter().collect::<Vec<_>>();
    static CURSOR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if !groups.is_empty() {
        let offset =
            CURSOR.fetch_add(max_lookups, std::sync::atomic::Ordering::Relaxed) % groups.len();
        groups.rotate_left(offset);
    }
    for (url, (repo, ids)) in groups.into_iter().take(max_lookups) {
        let view = gh(
            &repo,
            &[
                "pr".into(),
                "view".into(),
                url.clone(),
                "--json".into(),
                "state,mergeStateStatus,headRefOid,baseRefName".into(),
            ],
        )
        .await
        .and_then(|out| {
            anyhow::ensure!(out.ok, "gh pr view: {}", out.combined());
            let raw: GhPr = serde_json::from_str(&out.stdout)?;
            let state = match raw.state.to_ascii_uppercase().as_str() {
                "OPEN" => PrLifecycle::Open,
                "MERGED" => PrLifecycle::Merged,
                "CLOSED" => PrLifecycle::Closed,
                other => bail!("unknown pull request state `{other}`"),
            };
            Ok((state, raw))
        });
        match view {
            Ok((state, raw)) => {
                for id in ids {
                    if state != PrLifecycle::Open {
                        continue;
                    }
                    let Ok(snapshot) = RunState::load_under(&id, home) else {
                        continue;
                    };
                    if snapshot.status != RunStatus::Ready || snapshot.pr_taken_over_by.is_some() {
                        continue;
                    }
                    let tip = if matches!(
                        Blocking::of(&raw.merge_state_status),
                        Blocking::Conflict | Blocking::Behind
                    ) {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            git::remote_head(
                                &snapshot.repo,
                                &snapshot.config.merge.remote,
                                &snapshot.base_branch,
                            ),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten()
                    } else {
                        None
                    };
                    if let Ok(_lock) = crate::pr_head::owner_lock(home, &id)
                        && let Ok(mut run) = RunState::load_under(&id, home)
                        && run.repo == snapshot.repo
                        && run.config.merge.remote == snapshot.config.merge.remote
                        && run.base_branch == snapshot.base_branch
                        && run.updated_at == snapshot.updated_at
                        && run.status == RunStatus::Ready
                        && run.pr_taken_over_by.is_none()
                        && run.retired_to.is_none()
                        && !run.released()
                        && run
                            .pr
                            .as_ref()
                            .is_some_and(|p| p.url == url && p.state == "open")
                        && run.liveness_under(
                            home,
                            crate::daemon::is_working_on(home, &id, Timestamp::now()),
                        ) == crate::run::Liveness::Dead
                        && raw.base_ref_name == run.base_branch
                        && !raw.head_ref_oid.is_empty()
                    {
                        let recorded = run
                            .base_sync
                            .as_ref()
                            .map_or(run.base_commit.as_str(), |bs| bs.tip.as_str());
                        let next = stale_public_pr(
                            &raw,
                            recorded,
                            tip.as_deref(),
                            run.stale_public_pr.as_ref(),
                        );
                        if run.stale_public_pr != next {
                            run.stale_public_pr = next;
                            match run.save_under(home) {
                                Ok(()) => {
                                    observed += 1;
                                    if let Some(detail) = run.stale_pr_cause() {
                                        crate::notices::raise_in(
                                            home,
                                            crate::notices::Notice::warn(
                                                &format!("stale-pr:{id}"),
                                                detail,
                                            )
                                            .link(crate::notices::Link::Run { id: id.clone() })
                                            .about([id.clone()]),
                                        );
                                    }
                                }
                                Err(e) => tracing::warn!(
                                    "record PR synchronization state for {id}: {e:#}"
                                ),
                            }
                        }
                    }
                }
                known.insert(url, state);
            }
            Err(e) => {
                tracing::warn!("repair pr state of {url}: {e:#}");
                failed += 1;
            }
        }
    }
    (apply_pr_states(home, &known) + observed, failed)
}

pub(crate) fn stale_pr_recovery_command(task: &str, url: &str, head: &str) -> String {
    format!("magi task recover-pr {task} --pr {url} --head {head} --disposition land")
}

fn pr_went_stale(
    recorded_base: &str,
    base_tip: &str,
    state: PrLifecycle,
    blocking: Blocking,
) -> bool {
    state == PrLifecycle::Open
        && !recorded_base.is_empty()
        && !base_tip.is_empty()
        && recorded_base != base_tip
        && matches!(blocking, Blocking::Conflict | Blocking::Behind)
}

fn stale_public_pr(
    raw: &GhPr,
    recorded_base: &str,
    base_tip: Option<&str>,
    previous: Option<&crate::run::StalePublicPr>,
) -> Option<crate::run::StalePublicPr> {
    use crate::run::{PublicBaseState, StalePublicPr};
    let state = match raw.merge_state_status.as_str() {
        "DIRTY" => PublicBaseState::Conflicting,
        "BEHIND" => PublicBaseState::Behind,
        "CLEAN" | "UNSTABLE" => return None,
        _ => return previous.cloned(),
    };
    if raw.head_ref_oid.len() != 40 || !raw.head_ref_oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return previous.cloned();
    }
    let Some(base_tip) = base_tip.filter(|tip| !tip.is_empty() && !recorded_base.is_empty()) else {
        return previous.cloned();
    };
    if !pr_went_stale(
        recorded_base,
        base_tip,
        PrLifecycle::Open,
        Blocking::of(&raw.merge_state_status),
    ) {
        return None;
    }
    Some(StalePublicPr {
        head: raw.head_ref_oid.clone(),
        state,
        recorded_base: recorded_base.into(),
        base_tip: base_tip.into(),
    })
}

#[test]
fn stale_pr_needs_moved_base_and_forge_evidence() {
    use PrLifecycle::{Closed, Merged, Open};
    assert!(pr_went_stale("a", "b", Open, Blocking::Conflict));
    assert!(pr_went_stale("a", "b", Open, Blocking::Behind));
    assert!(!pr_went_stale("a", "a", Open, Blocking::Conflict));
    assert!(!pr_went_stale("a", "b", Open, Blocking::No));
    assert!(!pr_went_stale("a", "b", Open, Blocking::Unsaid));
    assert!(!pr_went_stale("a", "b", Merged, Blocking::Conflict));
    assert!(!pr_went_stale("a", "b", Closed, Blocking::Conflict));
    assert!(!pr_went_stale("a", "", Open, Blocking::Conflict));
    assert!(!pr_went_stale("", "b", Open, Blocking::Conflict));
}

#[test]
fn stale_public_pr_retains_conflict_until_conclusive_observation() {
    use crate::run::PublicBaseState;
    let raw = |status: &str| -> GhPr {
        serde_json::from_value(serde_json::json!({
            "mergeStateStatus": status,
            "headRefOid": "a".repeat(40)
        }))
        .unwrap()
    };
    let conflict = stale_public_pr(&raw("DIRTY"), "a", Some("b"), None).unwrap();
    assert_eq!(conflict.state, PublicBaseState::Conflicting);
    assert_eq!(
        stale_public_pr(&raw("UNKNOWN"), "a", Some("b"), Some(&conflict)),
        Some(conflict.clone())
    );
    assert_eq!(
        stale_public_pr(&raw("DIRTY"), "a", None, Some(&conflict)),
        Some(conflict.clone())
    );
    assert_eq!(stale_public_pr(&raw("DIRTY"), "a", Some("a"), None), None);
    assert_eq!(
        stale_public_pr(&raw("CLEAN"), "a", None, Some(&conflict)),
        None
    );
    assert_eq!(
        stale_public_pr(&raw("BEHIND"), "a", Some("b"), None)
            .unwrap()
            .state,
        PublicBaseState::Behind
    );
}

async fn correct_merge(state: &mut RunState, url: &str) -> Result<(RunStatus, RunStatus)> {
    match lifecycle(&state.repo, url).await? {
        PrLifecycle::Merged => {}
        other => bail!(
            "{url} is {}, not merged; refusing to record {} as merged on a guess",
            other.as_str(),
            state.id
        ),
    }
    let before = state.status;
    if let Err(e) = land(state, url).await {
        // `land` sets `status` to `Landing` and saves before its first read
        // of the pull request — see its own doc — so a failure here (a
        // transient `gh` hiccup between the two forge reads this function
        // makes) can leave the run stuck on that in-between value with
        // nothing left driving it. Land it on the same terminal shape an
        // automated `land` failure lands on instead of leaving it stuck.
        state.status = RunStatus::Blocked;
        state.event("fold", format!("manual-merge correction failed: {e:#}"));
        state.save()?;
        return Err(e).context(format!("confirming the merge of {url}"));
    }
    state.event(
        "fold",
        "operator recorded this pull request as a manual merge; this run never \
         re-entered `land`, so `bump::after_merge` did not run for it - a release \
         bump this change might warrant has to be filed by hand",
    );
    // Unlike the bump, the findings the merge left open are filed on this
    // path too: nothing else would ever carry them forward.
    if state.status == RunStatus::Merged {
        crate::followup::after_merge(state, url).await;
    }
    state.save()?;
    Ok((before, state.status))
}

/// Parse `gh api repos/{owner}/{repo}/pulls/<n>/comments` into inline review
/// comments. No I/O.
///
/// `gh pr view` does not surface inline comments, and inline is exactly where
/// both review bots put their findings - a landing loop that read only the
/// top-level thread would never see the thing it is supposed to fix.
pub fn parse_inline_comments(json: &str) -> Result<Vec<ReviewComment>> {
    let raw: Vec<GhInline> =
        serde_json::from_str(json).context("parse `gh api .../pulls/<n>/comments` output")?;
    let mut out = Vec::new();
    for c in raw {
        push_if_outstanding(
            &mut out,
            ReviewComment {
                author: c.user.login,
                path: c.path,
                line: c.line,
                body: c.body,
            },
        );
    }
    Ok(out)
}

/// Keep a comment only when it asks for something.
///
/// An inline comment always does: it names a file and a line. A top-level
/// comment is dropped when it is empty, when it is magi's own, or when it is
/// [noise](is_noise).
fn push_if_outstanding(out: &mut Vec<ReviewComment>, comment: ReviewComment) {
    if comment.body.trim().is_empty() || comment.body.contains(MARKER) {
        return;
    }
    if comment.path.is_none() && is_noise(&comment.body) {
        return;
    }
    out.push(comment);
}

/// Is this comment body machinery rather than a finding?
///
/// Two tests, both structural, because guessing from prose is how a "looks
/// good to me" turns into a fix round:
///
/// 1. The bot said so - the body carries one of the [`NOT_A_REVIEW`] markers
///    with which CodeRabbit labels its trigger notice, its walkthrough, and its
///    footer.
/// 2. It asks for nothing - once HTML comments, `<details>` blocks, headings,
///    horizontal rules, and the bot's own status banner are removed, every
///    remaining line is a task-list item. That is exactly the shape of the
///    comment the Claude review job posts while it is still working.
///
/// Anything else is input, including bot prose. A bot that writes a paragraph
/// has said something, and the fix prompt tells the fixer it may decline a
/// comment with an argument - a wasted sentence in a prompt is cheaper than a
/// missed finding.
pub fn is_noise(body: &str) -> bool {
    if NOT_A_REVIEW.iter().any(|m| body.contains(m)) {
        return true;
    }
    let mut content = false;
    for line in strip_blocks(body).lines() {
        let line = unquote(line);
        if line.is_empty() || is_checklist(line) || is_decoration(line) || is_banner(line) {
            continue;
        }
        content = true;
        break;
    }
    !content
}

/// Remove HTML comments and collapsed `<details>` blocks.
fn strip_blocks(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    loop {
        let open = ["<!--", "<details>"]
            .iter()
            .filter_map(|tag| rest.find(tag).map(|i| (i, *tag)))
            .min_by_key(|(i, _)| *i);
        let Some((at, tag)) = open else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..at]);
        let after = &rest[at + tag.len()..];
        let close = if tag == "<!--" { "-->" } else { "</details>" };
        match after.find(close) {
            Some(end) => rest = &after[end + close.len()..],
            // Unterminated: the rest of the body is inside the block.
            None => return out,
        }
    }
}

/// Strip blockquote markers, which both bots wrap their callouts in.
fn unquote(line: &str) -> &str {
    let mut s = line.trim();
    while let Some(rest) = s.strip_prefix('>') {
        s = rest.trim_start();
    }
    s.trim()
}

/// `- [ ]` / `- [x]`, in any of the bullet styles GitHub renders.
fn is_checklist(line: &str) -> bool {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or("");
    let rest = rest.trim_start();
    matches!(
        rest.get(..3),
        Some("[ ]") | Some("[x]") | Some("[X]") | Some("[*]")
    )
}

/// A heading, a horizontal rule, or a callout tag - shape, never content.
fn is_decoration(line: &str) -> bool {
    line.starts_with('#')
        || line.starts_with("[!")
        || (line.len() >= 3 && line.chars().all(|c| matches!(c, '-' | '=' | '*' | '_')))
}

/// A line that is nothing but emphasis and links.
///
/// Both review jobs open with a status banner
/// (`**Claude finished ... in 4m 14s** —— [View job](url)`). It reads as prose
/// to a line-based test and asks for nothing, so it is measured the same way a
/// heading is: strip the markup, and if no word survives, it was decoration.
fn is_banner(line: &str) -> bool {
    let plain = drop_spans(line, "**", "**");
    let plain = if plain.contains("](") {
        drop_spans(&plain, "[", ")")
    } else {
        plain
    };
    !plain.chars().any(char::is_alphanumeric)
}

/// Remove every `open` .. `close` span, including the delimiters. An
/// unterminated span swallows the rest of the input, which is what a reader
/// sees too.
fn drop_spans(s: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find(open) {
        out.push_str(&rest[..at]);
        let after = &rest[at + open.len()..];
        match after.find(close) {
            Some(end) => rest = &after[end + close.len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// The landing lane of this run: one per canonical forge repository and
/// target branch, shared by every entry point (see [`crate::landing_lane`]).
async fn lane_key(state: &RunState) -> crate::landing_lane::LaneKey {
    crate::landing_lane::LaneKey::resolve(
        &state.repo,
        state.pr.as_ref().map(|pr| pr.url.as_str()),
        &state.config.merge.remote,
        &state.base_branch,
    )
    .await
}

fn lane_home() -> PathBuf {
    let home = crate::run::home();
    // Unit tests use canned PR URLs across independent fixtures. Scope their
    // ledger to the test, not the run: contenders in one test must share it.
    #[cfg(test)]
    let home = home.join("land-tests").join(
        std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .replace("::", "-"),
    );
    home
}

async fn lane_grant_for(
    state: &RunState,
    key: &crate::landing_lane::LaneKey,
) -> Result<crate::landing_lane::LaneGrant> {
    crate::landing_lane::acquire(
        &lane_home(),
        key,
        &state.id,
        &crate::landing_lane::Wait::standard(),
    )
    .await
}

/// Wait for this run's turn on its lane. Re-entrant for the same run, so a
/// held grant covers the base synchronisation nested inside the merge stage.
/// Waiting costs no attempt or repair budget: expiry is a refunded
/// [`crate::repo_lock::ResourceBlocked`].
pub(crate) async fn lane_grant(state: &RunState) -> Result<crate::landing_lane::LaneGrant> {
    let key = lane_key(state).await;
    lane_grant_for(state, &key).await
}

/// The base branch a pull request targets, as the forge reports it.
pub(crate) async fn pr_base(repo: &Path, url: &str) -> Result<String> {
    let out = gh(
        repo,
        &[
            "pr".into(),
            "view".into(),
            url.into(),
            "--json".into(),
            "baseRefName".into(),
            "--jq".into(),
            ".baseRefName".into(),
        ],
    )
    .await?;
    anyhow::ensure!(
        out.ok,
        "pull request base lookup failed: {}",
        out.combined()
    );
    let base = out.stdout.trim().to_owned();
    anyhow::ensure!(!base.is_empty(), "the forge reported no base branch");
    Ok(base)
}

/// Operation id of one merge submission: the run and the exact head.
fn merge_op(state: &RunState, head: &str) -> String {
    format!("merge-{}-{}", state.id, head.to_ascii_lowercase())
}

/// Submit the squash merge once, under the lane. The caller reconciles any
/// pending receipt before entering the landing loop.
async fn submit_merge<F: Forge>(
    state: &RunState,
    grant: &crate::landing_lane::LaneGrant,
    repo: &Path,
    pr: &PrState,
    argv: &[String],
    head: &str,
    forge: &F,
) -> Result<(bool, String)> {
    use crate::landing_lane::ReceiptState;
    grant.assert_current()?;
    let op = merge_op(state, head);
    let mut receipt =
        grant.begin_receipt_at(&op, &pr.url, head, &state.base_branch, forge.now())?;
    match forge.merge(repo, argv).await {
        Ok(out) => {
            if out.0 {
                grant.mark(&mut receipt, ReceiptState::Accepted)?;
            } else if definitive_merge_refusal(pr.number, &out.1) {
                grant.settle(&receipt);
            } else {
                grant.mark(&mut receipt, ReceiptState::Uncertain)?;
            }
            Ok(out)
        }
        Err(e) => {
            grant.mark(&mut receipt, ReceiptState::Uncertain)?;
            Ok((false, format!("merge command did not finish: {e:#}")))
        }
    }
}

/// GH's explicit pre-submission policy refusal or the merge mutation's
/// exact-head rejection is evidence that no request was accepted. Do not
/// infer a refusal from a readable OPEN PR or an arbitrary nonzero exit.
pub(crate) fn definitive_merge_refusal(number: u64, msg: &str) -> bool {
    let msg = msg.trim();
    msg == format!(
        "X Pull request #{number} is not mergeable: the base branch policy prohibits the merge."
    ) || msg == "GraphQL: Head sha was modified. Review and try the merge again. (mergePullRequest)"
}

/// Only positive terminal evidence settles a submitted operation. Never
/// re-enter ordinary landing decisions (including repairs, rebases, approval
/// waits or another merge) while a request may still be active.
async fn observe_merge_receipt<F: Forge>(
    grant: &crate::landing_lane::LaneGrant,
    mut receipt: crate::landing_lane::Receipt,
    repo: &Path,
    forge: &F,
    mut seen: Option<Seen>,
) -> Result<Option<Seen>> {
    loop {
        if let Some(current) = seen.take()
            && matches!(current.pr.state, PrLifecycle::Merged | PrLifecycle::Closed)
        {
            grant.settle(&receipt);
            return Ok(Some(current));
        }
        if !grant.note_check_at(&mut receipt, forge.now())? {
            return Ok(None);
        }
        forge.poll().await;
        seen = receipt_view(forge, repo, &receipt.pr).await;
    }
}

async fn receipt_view<F: Forge>(forge: &F, repo: &Path, url: &str) -> Option<Seen> {
    tokio::time::timeout(Duration::from_secs(60), forge.view(repo, url))
        .await
        .ok()?
        .ok()
}

fn uncertain_merge_detail(pr_url: &str) -> String {
    format!(
        "a merge submission was never confirmed or refused; this landing lane is \
         quarantined until an owner resolves it ({pr_url})"
    )
}

/// `owner/repo` out of a pull request url, falling back to the checkout's
/// directory name when the url is not the usual `host/owner/repo/pull/N`.
fn repo_label(repo: &Path, pr_url: &str) -> String {
    let parts: Vec<&str> = pr_url.split('/').collect();
    if let Some(at) = parts.iter().rposition(|p| *p == "pull")
        && at >= 2
        && !parts[at - 1].is_empty()
        && !parts[at - 2].is_empty()
    {
        return format!("{}/{}", parts[at - 2], parts[at - 1]);
    }
    repo.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The operator-facing sentence for a merge that went ahead with red checks,
/// or `None` when the checks were not red. Judged on `checks`, not on
/// `failing`, which can be non-empty on a green observation.
fn red_merge_summary(repo_name: &str, pr: &PrState) -> Option<String> {
    (pr.checks == Checks::Red).then(|| {
        let details = crate::notices::format_list(&pr.failing)
            .map(|names| format!(": {names}"))
            .unwrap_or_default();
        format!(
            "Merged {repo_name} PR #{} with red checks{details} ({})",
            pr.number, pr.url
        )
    })
}

/// After a merge that succeeded: record which checks were red and tell the
/// operator. The decision to merge is already made; this only makes it audible.
/// Best-effort - a broken notifier never fails the run.
async fn announce_red_merge(state: &mut RunState, pr: &PrState) {
    let repo_name = repo_label(&state.repo, &pr.url);
    let Some(summary) = red_merge_summary(&repo_name, pr) else {
        return;
    };
    if let Some(rec) = state.pr.as_mut() {
        rec.red_at_merge = pr.failing.clone();
    }
    state.event("land", summary.clone());
    // The notice pages through `[notify]` itself, once, unless a question
    // already carries the cause.
    crate::notices::raise_with(
        crate::notices::merged_red(&state.id, &summary),
        &state.config.notify,
    );
}

/// Run the loop against a real pull request until it merges or the budget runs
/// out.
///
/// The caller decides whether landing happens at all: this is only reached when
/// `graph.land` is on. Returns the last observation, so the caller can report
/// what magi was looking at when it stopped.
pub async fn land(state: &mut RunState, pr_url: &str) -> Result<PrState> {
    land_with(state, pr_url, &GhForge).await
}

/// The forge calls whose timing the loop's decisions depend on, behind a seam
/// so a test can script what the pull request looks like from one observation
/// to the next. Comments, logs and rebases stay on `gh` and `git` directly.
trait Forge {
    async fn close(&self, repo: &Path, pr_url: &str, comment: &str) -> Result<()> {
        let out = gh(
            repo,
            &[
                "pr".into(),
                "close".into(),
                pr_url.into(),
                "--comment".into(),
                comment.into(),
            ],
        )
        .await?;
        if !out.ok {
            bail!("PR closure failed: {}", out.combined());
        }
        Ok(())
    }
    async fn attribution(&self, _state: &RunState, _seen: &Seen) -> Option<CiEvidence> {
        None
    }
    async fn view(&self, repo: &Path, pr_url: &str) -> Result<Seen>;
    async fn merge(&self, repo: &Path, argv: &[String]) -> Result<(bool, String)>;
    async fn poll(&self);
    /// Rerun the failed jobs of one workflow run.
    async fn rerun(&self, repo: &Path, run: &str) -> Result<()>;
    /// Unix seconds, behind the seam so a test owns the clock.
    fn now(&self) -> i64;
    /// The check contexts the base branch requires, for a stop reason only.
    /// `None` when they could not be read, which is not the same as none.
    async fn required_contexts(&self, repo: &Path, base: &str) -> Option<BTreeSet<String>>;
    #[allow(clippy::too_many_arguments)]
    async fn fix(
        &self,
        state: &mut RunState,
        pr: &PrState,
        round: usize,
        budget: usize,
        reason: &str,
        logs: &str,
    ) -> Result<Fixed>;
}

struct GhForge;

impl Forge for GhForge {
    async fn attribution(&self, state: &RunState, seen: &Seen) -> Option<CiEvidence> {
        collect_ci_evidence(state, seen).await
    }
    async fn view(&self, repo: &Path, pr_url: &str) -> Result<Seen> {
        observe(repo, pr_url).await
    }
    async fn merge(&self, repo: &Path, argv: &[String]) -> Result<(bool, String)> {
        let out = gh(repo, argv).await?;
        Ok((out.ok, out.combined()))
    }
    async fn poll(&self) {
        tokio::time::sleep(POLL).await;
    }
    async fn rerun(&self, repo: &Path, run: &str) -> Result<()> {
        let args = [
            "run".to_owned(),
            "rerun".to_owned(),
            run.to_owned(),
            "--failed".to_owned(),
        ];
        let out = gh(repo, &args).await?;
        if !out.ok {
            bail!("gh run rerun {run}: {}", out.combined());
        }
        Ok(())
    }
    fn now(&self) -> i64 {
        jiff::Timestamp::now().as_second()
    }
    async fn required_contexts(&self, repo: &Path, base: &str) -> Option<BTreeSet<String>> {
        required_contexts_of(repo, base).await
    }
    async fn fix(
        &self,
        state: &mut RunState,
        pr: &PrState,
        round: usize,
        budget: usize,
        reason: &str,
        logs: &str,
    ) -> Result<Fixed> {
        fix_round(state, pr, round, budget, reason, logs).await
    }
}

/// Percent-encode a branch name for a URL path segment (`/` included).
fn encode_path_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Read the required contexts of `base` from classic branch protection and
/// from rulesets, once, for a stop reason. Organisation-level rulesets that
/// these two endpoints do not list are missed. Any unreadable source makes the
/// whole answer `None`: a partial set would read as a complete one.
async fn required_contexts_of(repo: &Path, base: &str) -> Option<BTreeSet<String>> {
    let enc = encode_path_segment(base);
    let mut all = BTreeSet::new();
    // Classic protection answers 404 for an unprotected branch, which is
    // "nothing required here", not a failure to read.
    let classic = gh(
        repo,
        &[
            "api".to_owned(),
            format!("repos/{{owner}}/{{repo}}/branches/{enc}/protection/required_status_checks"),
        ],
    )
    .await
    .ok()?;
    if classic.ok {
        all.extend(parse_classic_required(&classic.stdout)?);
    } else if !classic.combined().contains("404") {
        return None;
    }
    let rules = gh(
        repo,
        &[
            "api".to_owned(),
            format!("repos/{{owner}}/{{repo}}/rules/branches/{enc}"),
        ],
    )
    .await
    .ok()?;
    if !rules.ok {
        return None;
    }
    all.extend(parse_ruleset_required(&rules.stdout)?);
    Some(all)
}

/// `required_status_checks` of classic protection: `contexts` plus the
/// `checks[].context` form.
fn parse_classic_required(json: &str) -> Option<BTreeSet<String>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut out = BTreeSet::new();
    for c in v.get("contexts")?.as_array()? {
        out.insert(c.as_str()?.to_owned());
    }
    for c in v
        .get("checks")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(name) = c.get("context").and_then(|n| n.as_str()) {
            out.insert(name.to_owned());
        }
    }
    Some(out)
}

/// `rules/branches/<base>`: every `required_status_checks` rule's contexts.
fn parse_ruleset_required(json: &str) -> Option<BTreeSet<String>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut out = BTreeSet::new();
    for rule in v.as_array()? {
        if rule.get("type").and_then(|t| t.as_str()) != Some("required_status_checks") {
            continue;
        }
        let checks = rule
            .pointer("/parameters/required_status_checks")?
            .as_array()?;
        for c in checks {
            out.insert(c.get("context")?.as_str()?.to_owned());
        }
    }
    Some(out)
}

/// Is the observation older than the commit a fix round pushed?
///
/// The forge takes a few seconds to move the pull request to a new head and
/// attach that head's check runs, and until it has, the rollup is the previous
/// head's - all green, which is exactly what a merge decision must not read.
/// An absent or different head counts as not yet: guessing "close enough"
/// would reopen the hole.
fn awaiting_new_head(awaiting: Option<&str>, observed: &str) -> bool {
    awaiting.is_some_and(|want| !observed.eq_ignore_ascii_case(want))
}

/// The commit an observation may be decided on, or `None` while it cannot be
/// trusted to describe one.
///
/// `None` when a pushed commit is awaited and the pull request is not on it,
/// when the head is unreadable, or when the rollup (`statusCheckRollup` is the
/// last commit's) is not the head's: that is the previous commit's checks. The
/// caller re-polls on `None`. A rollup that cannot be read (including one
/// longer than a page) leaves `rollup_head` empty, so the wait runs to
/// [`WAIT_CEILING`] and stops - a safe failure, never a merge.
fn bound_head<'a>(
    seen_head: &'a str,
    rollup_head: &str,
    awaiting: Option<&str>,
) -> Option<&'a str> {
    if seen_head.is_empty()
        || awaiting_new_head(awaiting, seen_head)
        || !rollup_head.eq_ignore_ascii_case(seen_head)
    {
        return None;
    }
    Some(seen_head)
}

/// What a refused `gh pr merge` means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// An open PR on the observed head has a proven stale base.
    Behind,
    /// The branch policy is not satisfied *yet*: go back to waiting.
    Pending,
    /// Checks have settled and the merge state still says no, seen for the
    /// first time. The forge updates `mergeStateStatus` a moment after the last
    /// check finishes, so one more look is allowed before believing it.
    Recheck,
    /// Nothing is in flight and the policy still refuses: a person has to
    /// supply what it asks for (a review, say).
    Final,
}

/// Once an explicit refusal is established, judge the next action from the
/// pull request's state, not the wording of that refusal.
fn classify_refusal(
    after: Option<&Seen>,
    rechecked: bool,
    observed_head: &str,
    ci: CiExpectation,
) -> Refused {
    let Some(after) = after else {
        // Unreadable is not evidence of anything; the next loop reads again.
        return Refused::Pending;
    };
    if after.pr.state != PrLifecycle::Open {
        return Refused::Final;
    }
    // The branch moved after it was observed (the forge refuses a merge pinned
    // to the old commit): not a verdict on anything, look again.
    if !after.head.eq_ignore_ascii_case(observed_head) {
        return Refused::Pending;
    }
    if Blocking::of(&after.merge_state) == Blocking::Behind {
        return Refused::Behind;
    }
    // The same binding the loop applies: checks of another commit say nothing.
    if bound_head(&after.head, &after.rollup_head, None).is_none() {
        return Refused::Pending;
    }
    let state = after.merge_state.to_ascii_uppercase();
    if (ci == CiExpectation::Expected
        && matches!(after.pr.checks, Checks::Pending | Checks::Unknown))
        || state.is_empty()
        || state == "UNKNOWN"
    {
        return Refused::Pending;
    }
    if rechecked {
        Refused::Final
    } else {
        Refused::Recheck
    }
}

/// Take auto-merge back from the forge and forget that it was armed.
///
/// `Err` carries the forge's message: the caller must not push or move on, as
/// an armed merge left behind could still fire for a commit nobody approved.
async fn disarm<F: Forge>(forge: &F, state: &mut RunState, repo: &Path, number: u64) -> Result<()> {
    let argv = disable_automerge_argv(number);
    let out = {
        let _grant = lane_grant(state).await?;
        forge.merge(repo, &argv).await
    };
    match out {
        Ok((true, _)) => {
            state.land_armed_head = None;
            state.event("land", "auto-merge disabled");
            state.save()?;
            Ok(())
        }
        Ok((false, msg)) => Err(anyhow::Error::msg(msg)),
        Err(e) => Err(e),
    }
}

/// [`stop`], first taking back an armed auto-merge so a pull request magi
/// gave up on does not merge on its own later. A failure to disarm is added
/// to the reason rather than hiding it.
async fn stop_disarmed<F: Forge>(
    forge: &F,
    state: &mut RunState,
    repo: &Path,
    pr: &PrState,
    why: &str,
) -> Result<()> {
    if state.land_armed_head.is_none() {
        return stop(state, repo, pr, why).await;
    }
    match disarm(forge, state, repo, pr.number).await {
        Ok(()) => stop(state, repo, pr, why).await,
        Err(e) if e.is::<crate::repo_lock::ResourceBlocked>() => Err(e),
        Err(e) => {
            let why = format!("{why} (auto-merge could not be disabled and may still fire: {e})");
            stop(state, repo, pr, &why).await
        }
    }
}

/// Check the persisted card again around awaits that can outlive an owner tap.
fn owner_requested_stop(state: &RunState) -> Result<bool> {
    let Some(binding) = &state.land_approval else {
        return Ok(false);
    };
    let q = ask::Questions::open().get_for_effects(&binding.question)?;
    Ok(q.run == state.id
        && q.node == APPROVAL_NODE
        && q.resolution()
            .as_deref()
            .is_some_and(crate::merge_decision::stops))
}

/// Read stop choices before checks, repair or rebase. These are about stopping
/// ownership, so a changed head never cancels them as it cancels merge consent.
async fn owner_stop<F: Forge>(state: &mut RunState, pr: &mut PrState, forge: &F) -> Result<bool> {
    use crate::merge_decision as md;
    let Some(binding) = &state.land_approval else {
        return Ok(false);
    };
    let q = ask::Questions::open().get_for_effects(&binding.question)?;
    let Some(choice) = q.resolution().filter(|c| md::stops(c)) else {
        return Ok(false);
    };
    if q.run != state.id || q.node != APPROVAL_NODE {
        bail!("stop decision names another run");
    }
    let target = q.merge_target.clone().unwrap_or_else(|| md::Target {
        pr: pr.url.clone(),
        head: binding.head.clone(),
        language: state.config.graph.language.clone(),
    });
    if target.pr != pr.url {
        bail!("stop decision names another PR");
    }
    if state.merge_decision.is_none() {
        state.merge_decision = Some(md::Decision {
            question: q.id.clone(),
            target,
            choice: choice.clone(),
            closed: false,
            replacement_run: None,
            replacement_pr: None,
        });
        state.save()?;
    }
    let repo = state.repo.clone();
    // Always disable, including arms left by an older driver.
    if let Err(e) = disarm(forge, state, &repo, pr.number).await {
        if e.is::<crate::repo_lock::ResourceBlocked>() {
            return Err(e);
        }
        stop(state, &repo, pr, &format!("owner stop requested, but auto-merge could not be disabled: {e}; no repair or replacement started")).await?;
        return Ok(true);
    }
    if choice.eq_ignore_ascii_case(HOLD) {
        stop(
            state,
            &repo,
            pr,
            "owner held the decision: PR left open; no further repair or merge work",
        )
        .await?;
        return Ok(true);
    }
    if md::selected_agent(&choice).is_some()
        || state
            .origin
            .as_ref()
            .and_then(|o| o.task.as_ref())
            .is_some()
    {
        let owners: Vec<_> = crate::queue::Queue::open()
            .list()
            .into_iter()
            .filter(|task| task.execution_runs().last() == Some(&state.id))
            .collect();
        let owner = (owners.len() == 1).then(|| &owners[0]);
        if !owner.is_some_and(|task| {
            task.execution_runs().last() == Some(&state.id)
                && (!task
                    .operator_decided_at
                    .is_some_and(|at| at > q.answered_at.unwrap_or(q.asked_at))
                    || task.resumption.as_ref().is_some_and(|release| {
                        release.question_id.as_deref() == Some(q.id.as_str())
                            && task.operator_decided_at == Some(release.at)
                    }))
        }) {
            stop(state, &repo, pr, "replacement requires the current original queue task owner and an unsuperseded answer; PR left open").await?;
            return Ok(true);
        }
    }
    if pr.state == PrLifecycle::Merged {
        stop(
            state,
            &repo,
            pr,
            "PR already merged; withdrawal/replacement cannot be applied",
        )
        .await?;
        return Ok(true);
    }
    let comment = format!(
        "{MARKER}\nOwner decision on question {}: {}. Previous attempt: `{}`. Original instruction and review history remain in the task record.",
        q.id, choice, state.id
    );
    if pr.state == PrLifecycle::Open {
        if let Err(e) = forge.close(&repo, &pr.url, &comment).await {
            stop(
                state,
                &repo,
                pr,
                &format!(
                    "owner requested closure but it failed: {e}; task held, no replacement started"
                ),
            )
            .await?;
            return Ok(true);
        }
    }
    let confirmed = forge.view(&repo, &pr.url).await?;
    if confirmed.pr.state != PrLifecycle::Closed {
        stop(
            state,
            &repo,
            pr,
            "PR closure was not confirmed; task held, no replacement started",
        )
        .await?;
        return Ok(true);
    }
    *pr = confirmed.pr;
    state.merge_decision.as_mut().unwrap().closed = true;
    if let Some(record) = &mut state.pr {
        record.state = "closed".into();
    }
    state.status = RunStatus::Superseded;
    state.merge = Some(MergeOutcome {
        mode: MergeMode::Pr,
        ok: false,
        detail: format!("owner decision: {choice}; PR closure confirmed"),
        empty: false,
    });
    state.event(
        "land",
        format!(
            "{} applied: PR closure confirmed; old execution retired",
            choice
        ),
    );
    state.save()?;
    Ok(true)
}

/// Keep an unstarted verification resumable without charging a task attempt.
fn check_landing_resources(
    state: &mut RunState,
    node: &str,
    outcomes: &[crate::run::CommandOutcome],
) -> Result<()> {
    if let Some(blocked) = outcomes.iter().find(|outcome| outcome.resource_blocked) {
        let detail = format!("{}: {}", blocked.command, blocked.output_tail);
        state
            .resource_block
            .get_or_insert_with(|| crate::run::ResourceBlock {
                cause: crate::run::ResourceBlockCause::Other,
                node: node.into(),
                kind: "shared build cache".into(),
                detail: detail.clone(),
                at: jiff::Timestamp::now(),
            });
        state.event("resource", &detail);
        state.save()?;
        bail!("landing verification could not start: {detail}");
    }
    Ok(())
}

/// Gate the local winner and publish that exact SHA, retaining the saved lease.
/// A push completed before a crash is recoverable only when its SHA was gated.
async fn publish_landing_head<F: Forge>(
    state: &mut RunState,
    observed: &str,
    pr_url: &str,
    forge: &F,
) -> Result<String> {
    crate::pr_head::ensure_owner(state)?;
    let winner = state.winner().cloned().context("landing has no winner")?;
    let head = git::rev_parse(&winner.worktree, "HEAD").await?;
    let expected = state.pr_pushed_head.as_deref().unwrap_or(observed);
    anyhow::ensure!(
        observed == expected
            || (observed == head
                && state.gate_head.as_deref() == Some(&head)
                && state.gate_allows_progress()),
        "public head moved outside this run; refusing to overwrite it"
    );
    anyhow::ensure!(
        git::is_clean(&winner.worktree).await?,
        "landing worktree is dirty"
    );
    // Even without a rebase, verification can change HEAD through gate repair.
    // Persist the start before either verification or repair can run.
    if state.land_sync_unstarted_grant() {
        state.land_sync_attempts += 1;
        state.land_sync_pending = true;
        state.event(
            "land-sync-recovery",
            "started recovery attempt without rebase",
        );
        state.save()?;
    }
    if state.gate_head.as_deref() != Some(&head)
        || !state.gate_ran
        || !state.gate_commands_allow_progress()
    {
        state.reconcile_verification_head(&head);
        state.gate.clear();
        state.gate_head = None;
        state.gate_ran = false;
        state.pre_gate.clear();
        state.pre_gate_commit = None;
        state.save()?;
        let inherited = crate::repo_lock::WaitPolicy::current();
        let wait = crate::repo_lock::WaitPolicy::new(
            Duration::from_secs(state.config.graph.timeout_resource_wait),
            move || inherited.cancelled(),
        );
        let mut outcomes = crate::graph::run_landing_gate(state, &winner, &wait).await?;
        loop {
            if outcomes.iter().any(|outcome| outcome.resource_blocked) {
                state.gate = outcomes.clone();
                check_landing_resources(state, "gate", &outcomes)?;
            }
            if outcomes.iter().all(|o| o.ok()) {
                break;
            }
            match Box::pin(crate::graph::repair_landing_gate(state, &winner, &outcomes)).await? {
                crate::graph::GateFix::Retry => {
                    outcomes = crate::graph::run_landing_gate(state, &winner, &wait).await?;
                }
                crate::graph::GateFix::Stop => break,
                crate::graph::GateFix::Defer => {
                    // The repair checks e2e immediately, before the next gate.
                    // Preserve a cache wait here as well as below; otherwise
                    // the daemon charges an attempt for unstarted verification.
                    if let Some(e2e) = &state.gate_repair_e2e {
                        let outcomes = e2e.outcomes.clone();
                        check_landing_resources(state, "e2e", &outcomes)?;
                    }
                    bail!("landing gate repair deferred");
                }
            }
        }
        state.gate = outcomes;
        state.gate_ran = true;
        state.save()?;
    }
    let inherited = crate::repo_lock::WaitPolicy::current();
    let wait = crate::repo_lock::WaitPolicy::new(
        Duration::from_secs(state.config.graph.timeout_resource_wait),
        move || inherited.cancelled(),
    );
    let checked = state
        .gate_head
        .clone()
        .context("landing gate has no checked SHA")?;
    anyhow::ensure!(
        git::rev_parse(&winner.worktree, "HEAD").await? == checked
            && git::is_clean(&winner.worktree).await?,
        "landing tree changed after gate"
    );
    let e2e = crate::graph::check_gate_repair_e2e(state, &winner, &wait).await?;
    if matches!(e2e, crate::graph::GateFix::Defer) {
        let outcomes = state
            .gate_repair_e2e
            .as_ref()
            .context("deferred landing e2e has no outcomes")?
            .outcomes
            .clone();
        check_landing_resources(state, "e2e", &outcomes)?;
    }
    anyhow::ensure!(
        matches!(e2e, crate::graph::GateFix::Retry),
        "post-repair e2e has not passed on the landing head; nothing published"
    );
    anyhow::ensure!(
        git::rev_parse(&winner.worktree, "HEAD").await? == checked
            && git::is_clean(&winner.worktree).await?,
        "landing tree changed during post-repair e2e"
    );
    anyhow::ensure!(
        crate::graph::verify_current_head(state, &winner, &wait).await?,
        "current head e2e has not passed; nothing published"
    );
    anyhow::ensure!(
        state.gate_allows_progress(),
        "landing gate failed; nothing published"
    );
    crate::pr_head::ensure_owner(state)?;
    if owner_requested_stop(state)? {
        bail!("owner requested stop before publication");
    }
    let current = forge.view(&state.repo, pr_url).await?;
    anyhow::ensure!(
        current.pr.state == PrLifecycle::Open,
        "PR closed or merged while gating; nothing published"
    );
    anyhow::ensure!(
        current.base == state.base_branch,
        "PR target changed while gating; nothing published"
    );
    anyhow::ensure!(
        current.head == observed,
        "PR head changed while gating; nothing published"
    );
    anyhow::ensure!(
        crate::foreign_checkout::write_back(state, &checked).await?,
        "foreign checkout delivery is blocked; see the run events"
    );
    let public = state.pr_branch().unwrap_or(&winner.branch).to_owned();
    let lease = format!("--force-with-lease=refs/heads/{public}:{observed}");
    let refspec = format!("{checked}:refs/heads/{public}");
    let pushed = git::git_raw(
        &winner.worktree,
        &["push", &lease, &state.config.merge.remote, &refspec],
    )
    .await?;
    anyhow::ensure!(
        pushed.ok(),
        "publishing gated landing head failed: {}",
        pushed.stderr
    );
    state.pr_pushed_head = Some(checked.clone());
    state.land_sync_checkpoint = None;
    state.land_sync_pending = false;
    state.save()?;
    Ok(checked)
}

/// A scratch rebase moves the winner ref before its index and files. Recover
/// only a tree proven unchanged since the saved start; never discard edits.
async fn restore_landing_worktree(
    state: &mut RunState,
    checkpoint: Option<crate::land_sync_recovery::Checkpoint>,
) -> Result<()> {
    let winner = state.winner().cloned().context("landing has no winner")?;
    let inherited = crate::repo_lock::WaitPolicy::current();
    let wait = crate::repo_lock::WaitPolicy::new(
        Duration::from_secs(state.config.graph.timeout_resource_wait),
        move || inherited.cancelled(),
    );
    let _coordination = crate::repo_lock::SeatLease::operation_with(
        &winner.worktree,
        state.config.coordination.as_ref(),
        &wait,
    )
    .await?;
    if !git::is_clean(&winner.worktree).await? {
        let from = state
            .land_rebase_from
            .as_deref()
            .context("landing worktree is dirty")?;
        let head = git::rev_parse(&winner.worktree, "HEAD").await?;
        anyhow::ensure!(head != from, "landing worktree is dirty");
        for args in [
            vec!["diff", "--cached", "--quiet", from],
            vec!["diff", "--quiet"],
        ] {
            anyhow::ensure!(
                git::git_raw(&winner.worktree, &args).await?.ok(),
                "landing worktree has edits beyond the interrupted rebase"
            );
        }
        // Preserve build artifacts and local files, including ignored ones.
        // read-tree can overwrite ignored paths, so reject collisions with
        // the new tree (including file/directory conflicts) before updating.
        let untracked = git::git(&winner.worktree, &["ls-files", "--others", "-z"]).await?;
        let tracked = git::git(
            &winner.worktree,
            &["ls-tree", "-r", "--name-only", "-z", "HEAD"],
        )
        .await?;
        for local in untracked.split('\0').filter(|p| !p.is_empty()) {
            anyhow::ensure!(
                !tracked.split('\0').filter(|p| !p.is_empty()).any(|path| {
                    path == local
                        || path
                            .strip_prefix(local)
                            .is_some_and(|rest| rest.starts_with('/'))
                        || local
                            .strip_prefix(path)
                            .is_some_and(|rest| rest.starts_with('/'))
                }),
                "landing worktree has an untracked or ignored path conflicting with HEAD: {local}"
            );
        }
        git::git(&winner.worktree, &["read-tree", "-m", "-u", "HEAD"]).await?;
    }
    if let (Some(checkout), Some(from)) = (&state.foreign_checkout, &state.land_rebase_from) {
        anyhow::ensure!(
            git::is_ancestor(&winner.worktree, &checkout.synced_head, from).await,
            "landing synchronization started outside the foreign checkout history"
        );
        if !git::is_ancestor(&winner.worktree, from, "HEAD").await {
            // The rebase's tree already includes the base and the fixer's
            // resolutions. Retain that exact tree, but join the pre-sync
            // history so delivery remains fast-forward. Keep the checkpoint
            // until this succeeds: a crash after rebase (or after this merge)
            // must recover through this same idempotent path before gating.
            git::git(
                &winner.worktree,
                &[
                    "-c",
                    "core.hooksPath=/dev/null",
                    "merge",
                    "--strategy=ours",
                    "--no-ff",
                    "--no-autostash",
                    "--no-edit",
                    "-m",
                    "Merge pre-sync history into the repaired landing tree",
                    from,
                ],
            )
            .await?;
        }
    }
    crate::worktree_setup::prepare_with(
        &state.config,
        &state.repo,
        &winner.worktree,
        crate::build_target::Coordination::Held(_coordination.as_ref()),
    )
    .await?;
    if let Some(checkpoint) = checkpoint {
        anyhow::ensure!(
            git::rev_parse(&winner.worktree, "HEAD").await? == checkpoint.head
                && git::is_clean(&winner.worktree).await?,
            "landing rebase result changed during restoration"
        );
        state.land_sync_checkpoint = Some(checkpoint);
    }
    if state.land_rebase_from.is_some() {
        let head = git::rev_parse(&winner.worktree, "HEAD").await?;
        state.reconcile_verification_head(&head);
    }
    state.land_rebase_from = None;
    state.save()?;
    Ok(())
}

pub(crate) async fn rebase_landing_worktree(
    state: &mut RunState,
    onto: &str,
) -> Result<crate::rebase::Rebased> {
    restore_landing_worktree(state, None).await?;
    let winner = state.winner().cloned().context("landing has no winner")?;
    let scratch = state.dir().join("rebase");
    let target = match state.land_sync_target.clone() {
        Some(target) => {
            crate::rebase::prepare(state, &scratch, &winner.branch).await?;
            target
        }
        // Older records lack the target checkpoint, but Git retains the
        // exact target of an interrupted operation. It is a continuation too.
        None if crate::rebase::checked_progress(state, &scratch, "").await? => {
            crate::rebase::rebase_target(&scratch).await?
        }
        None => {
            if state.land_sync_attempts >= state.land_sync_budget() {
                let head = git::rev_parse(&winner.worktree, "HEAD")
                    .await
                    .unwrap_or_default();
                let tip = git::rev_parse(&state.repo, onto).await.unwrap_or_default();
                let pr_head = state.pr_pushed_head.clone().unwrap_or_else(|| head.clone());
                state.land_sync_pending = true;
                state.record_land_sync_exhausted_stop(&head, &pr_head, &tip);
                let _ = state.save();
                bail!("{}", crate::land_sync_recovery::EXHAUSTED_DETAIL);
            }
            let target = git::rev_parse(&state.repo, onto).await?;
            crate::rebase::prepare(state, &scratch, &winner.branch).await?;
            state.land_sync_attempts += 1;
            state.land_sync_target = Some(target.clone());
            target
        }
    };
    let from = git::rev_parse(&winner.worktree, "HEAD").await?;
    save_landing_rebase_start(state, &target, &from)?;
    let published = state.pr_pushed_head.clone().filter(|published| {
        published == &from
            || state.land_sync_checkpoint.as_ref().is_some_and(|c| {
                c.published == *published && c.head == from && c.attempt < state.land_sync_attempts
            })
    });
    // A continuation owns the attempt already charged above, including a
    // crash before the scratch rebase started. Finish its pinned base first;
    // a newer base must use another attempt on the next observation.
    // A previously running scratch sequencer has its own source identity.
    // Without a validated completion checkpoint, do not infer provenance from
    // the winner ref observed while resuming that sequencer.
    let fresh_scratch = !crate::rebase::checked_progress(state, &scratch, "").await?;
    let result = crate::rebase::rebase_prepared(state, &scratch, &winner.branch, &target).await?;
    state.land_sync_target = None;
    if result == crate::rebase::Rebased::Applied {
        let checkpoint = if let Some(published) = published
            && state.foreign_checkout.is_none()
            && fresh_scratch
        {
            let previous = state.land_sync_checkpoint.take();
            Some(crate::land_sync_recovery::Checkpoint {
                previous: if published == from {
                    None
                } else {
                    previous.map(Box::new)
                },
                published,
                from,
                base: target,
                head: git::rev_parse(&winner.worktree, "HEAD").await?,
                attempt: state.land_sync_attempts,
                at: jiff::Timestamp::now(),
            })
        } else {
            state.land_sync_checkpoint = None;
            None
        };
        Box::pin(restore_landing_worktree(state, checkpoint)).await?;
    } else {
        state.save()?;
    }
    Ok(result)
}

/// Reconcile a repair interrupted after publication but before saving the
/// successful push. The caller has already checked the clean, gated local head.
pub(crate) async fn repair_publication_observed(
    state: &RunState,
    publication: &crate::run::PrPublication,
) -> Result<bool> {
    if state.pr_publication.as_ref() != Some(publication) {
        return Ok(false);
    }
    let winner = state.winner().context("repair has no winner")?;
    let remote = git::remote_head(
        &winner.worktree,
        &state.config.merge.remote,
        &publication.branch,
    )
    .await?;
    Ok(remote.as_deref() == Some(publication.head.as_str()))
}

/// Whether `observed` is the forge's stale view of this run's own completed
/// repair push. Proven only by the pre-push checkpoint: the observation is the
/// leased previous head, and the saved lease, retained HEAD and public ref all
/// name the checkpoint's commit. A third commit, a divergent or remote-only
/// update, or a missing checkpoint is not self-publication.
async fn lagging_self_publication(state: &RunState, observed: &str) -> Result<bool> {
    let Some(published) = &state.pr_publication else {
        return Ok(false);
    };
    let Some(winner) = state.winner() else {
        return Ok(false);
    };
    if !observed.eq_ignore_ascii_case(&published.previous)
        || observed.eq_ignore_ascii_case(&published.head)
        || state.pr_branch().unwrap_or(&winner.branch) != published.branch
        || !state
            .pr_pushed_head
            .as_deref()
            .is_some_and(|saved| saved.eq_ignore_ascii_case(&published.head))
        || state.gate_head.as_deref() != Some(published.head.as_str())
        || !state.gate_allows_progress()
    {
        return Ok(false);
    }
    let local = git::rev_parse(&winner.worktree, "HEAD").await?;
    if !local.eq_ignore_ascii_case(&published.head) || !git::is_clean(&winner.worktree).await? {
        return Ok(false);
    }
    let public =
        git::remote_head(&state.repo, &state.config.merge.remote, &published.branch).await?;
    Ok(public.is_some_and(|head| head.eq_ignore_ascii_case(&published.head)))
}

// Keep the last completed result durable until the next rebase has completed.
// The attempt and source binding prevent that older result from authorizing
// recovery of a different retained head while this operation is pending.
fn save_landing_rebase_start(state: &mut RunState, target: &str, from: &str) -> Result<()> {
    state.land_sync_target = Some(target.to_owned());
    state.land_sync_pending = true;
    state.land_rebase_from = Some(from.to_owned());
    state.save()
}

/// Reconcile a stopped landing before changing its branch. This also handles
/// old records whose graph status or merge detail no longer identifies land.
async fn resume_landing_head<F: Forge>(
    state: &mut RunState,
    observed: &str,
    pr_url: &str,
    forge: &F,
    reason: Option<Blocking>,
) -> Result<String> {
    let _grant = lane_grant(state).await?;
    crate::pr_head::ensure_owner(state)?;
    let winner = state.winner().cloned().context("landing has no winner")?;
    let local = git::rev_parse(&winner.worktree, "HEAD").await?;
    let expected = state
        .pr_pushed_head
        .as_deref()
        .or(state.gate_head.as_deref())
        .context("missing public head lease")?;
    anyhow::ensure!(
        observed == expected
            || (observed == local
                && ((state.gate_head.as_deref() == Some(&local) && state.gate_allows_progress())
                    || git::is_ancestor(&winner.worktree, expected, &local).await)),
        "public head moved outside this run; refusing to sync"
    );
    // An operator may have extended and published the winner while approval
    // was pending. Matching local/public history can be adopted as the lease,
    // but publish_landing_head must gate its new SHA before proceeding. A
    // remote-only or divergent update still cannot be overwritten.
    // Save reconciliation before rebasing again; a prior push may have reached
    // the remote immediately before the previous driver's last save.
    if state.pr_pushed_head.as_deref() != Some(observed) {
        state.land_sync_checkpoint = None;
    }
    state.pr_pushed_head = Some(observed.to_owned());
    state.save()?;
    restore_landing_worktree(state, None).await?;
    // Recover a rebase that finished before its completion checkpoint was
    // saved. Restoration above has already reconciled its files and ancestry.
    let scratch = state.dir().join("rebase");
    if let Some(target) = state.land_sync_target.clone()
        && !crate::rebase::checked_progress(state, &scratch, "").await?
        && git::ancestry(&winner.worktree, &target, &local).await?
    {
        state.land_sync_target = None;
        state.save()?;
    }
    let remote = state.config.merge.remote.clone();
    let base = state.base_branch.clone();
    let fetched = git::fetch(&state.repo, &remote, &base).await?;
    anyhow::ensure!(
        fetched.ok(),
        "cannot fetch landing base: {}",
        fetched.stderr
    );
    anyhow::ensure!(
        !owner_requested_stop(state)?,
        "owner requested stop before base synchronization"
    );
    let onto = format!("{remote}/{base}");
    let tip = git::rev_parse(&state.repo, &onto).await?;
    if state.land_sync_unstarted_grant() {
        let auth = state
            .land_sync_recovery
            .authorizations
            .last()
            .context("missing recovery grant")?;
        anyhow::ensure!(
            auth.invalidated.is_none()
                && git::ancestry(&state.repo, &auth.scope.tip, &tip).await?
                && git::ancestry(&state.repo, &auth.stop.tip, &tip).await?,
            "fetched landing base is outside the authorized recovery lineage"
        );
    }
    let contains_base = git::ancestry(&state.repo, &tip, &local)
        .await
        .context("could not determine whether the landing head contains the fetched base")?;
    anyhow::ensure!(
        reason != Some(Blocking::Behind) || !contains_base,
        "BEHIND reported but the fetched base is already included; synchronization made no progress"
    );
    if !contains_base || reason == Some(Blocking::Conflict) {
        match rebase_landing_worktree(state, &tip).await? {
            crate::rebase::Rebased::Applied => {}
            crate::rebase::Rebased::Stopped(why) => bail!("landing rebase stopped: {why}"),
        }
    }
    if reason == Some(Blocking::Behind) {
        anyhow::ensure!(
            git::rev_parse(&winner.worktree, "HEAD").await? != local,
            "BEHIND synchronization left the head unchanged"
        );
    }
    publish_landing_head(state, observed, pr_url, forge).await
}

/// Share the synchronization path with structured evidence retained after a refusal.
async fn synchronize_landing<F: Forge>(
    state: &mut RunState,
    pr: &mut PrState,
    observed: &str,
    pr_url: &str,
    forge: &F,
) -> Result<Option<String>> {
    if owner_stop(state, pr, forge).await? {
        return Ok(None);
    }
    state.event(
        "land",
        format!("{} base synchronization: {:?}", pr.url, pr.blocking),
    );
    state.save()?;
    let synced = resume_landing_head(state, observed, pr_url, forge, Some(pr.blocking)).await;
    if owner_stop(state, pr, forge).await? {
        return Ok(None);
    }
    match synced {
        Ok(head) => {
            if let Some(branch) = state.winner().map(|w| w.branch.clone()) {
                crate::graph::refresh_reviewed_commits(state, &branch).await;
            }
            Ok(Some(head))
        }
        Err(e) if e.is::<crate::repo_lock::ResourceBlocked>() => Err(e),
        Err(e) => {
            let repo = state.repo.clone();
            stop(
                state,
                &repo,
                pr,
                &format!("could not synchronize landing base: {e:#}"),
            )
            .await?;
            Ok(None)
        }
    }
}

enum LandSyncPrep {
    Continue(Option<Seen>),
    Stop(PrState),
}

/// Revalidate and durably consume a pending landing base-sync recovery
/// authorization under the live execution lease before mutating landing status
/// or adopting any observed PR head.
async fn prepare_land_sync_recovery<F: Forge>(
    state: &mut RunState,
    pr_url: &str,
    forge: &F,
) -> Result<LandSyncPrep> {
    let has_unconsumed = state.has_unconsumed_land_sync_authorization();
    let unstarted = state.land_sync_unstarted_grant();
    let exhausted = state.land_sync_exhausted();
    if !has_unconsumed && !exhausted && !unstarted {
        return Ok(LandSyncPrep::Continue(None));
    }
    let repo = state.repo.clone();
    let seen = forge.view(&repo, pr_url).await?;
    if seen.pr.state != PrLifecycle::Open {
        anyhow::ensure!(
            state
                .pr
                .as_ref()
                .is_some_and(|pr| pr.url == seen.pr.url && pr.number == seen.pr.number),
            "terminal pull request does not match the retained run"
        );
        return Ok(LandSyncPrep::Continue(Some(seen)));
    }
    if !has_unconsumed && !unstarted {
        bail!(
            "{}; explicit recover-land-sync authorization required",
            crate::land_sync_recovery::EXHAUSTED_DETAIL
        );
    }
    let observed = crate::land_sync_recovery::ObservedPr {
        url: seen.pr.url.clone(),
        number: seen.pr.number,
        open: seen.pr.state == PrLifecycle::Open,
        head: seen.head.clone(),
        base_branch: (!seen.base.is_empty()).then(|| seen.base.clone()),
    };
    let home = crate::run::home();
    let validation = if owner_requested_stop(state)? {
        Err("owner requested stop before landing base-sync recovery".into())
    } else {
        crate::land_sync_recovery::validate_pending_authorization(
            &home,
            state,
            None,
            Some(&observed),
            &crate::land_sync_recovery::GhPrObserver,
        )
        .await
    };
    match validation {
        Ok((local_head, pr_head)) => {
            if unstarted {
                return Ok(LandSyncPrep::Continue(Some(seen)));
            }
            if let Err(reason) = state.consume_land_sync_recovery(&local_head, &pr_head) {
                state.status = RunStatus::Blocked;
                state.event("land-sync-recovery", format!("refused: {reason}"));
                state.save()?;
                return Ok(LandSyncPrep::Stop(seen.pr));
            }
            state.event(
                "land-sync-recovery",
                format!(
                    "consumed recovery grant {}/{}: authorized {} landing sync attempt ({}/{}); prior verification archived, fresh E2E and gate required",
                    state.land_sync_recovery.extra_attempts,
                    crate::land_sync_recovery::MAX_GRANTS,
                    crate::land_sync_recovery::GRANT_ATTEMPTS,
                    state.land_sync_attempts,
                    state.land_sync_budget()
                ),
            );
            state.save()?;
            Ok(LandSyncPrep::Continue(Some(seen)))
        }
        Err(failure) => {
            let reason = failure.reason;
            if !failure.observation_failed
                && let Some(auth) = state
                    .land_sync_recovery
                    .authorizations
                    .iter_mut()
                    .rev()
                    .find(|a| {
                        a.invalidated.is_none()
                            && (!a.consumed || unstarted && a.archived_verification.is_some())
                    })
            {
                auth.refuse(&reason);
            }
            state.status = RunStatus::Blocked;
            state.event("land-sync-recovery", format!("refused: {reason}"));
            state.save()?;
            Ok(LandSyncPrep::Stop(seen.pr))
        }
    }
}

fn land_with<'a, F: Forge>(
    state: &'a mut RunState,
    pr_url: &'a str,
    forge: &'a F,
) -> impl Future<Output = Result<PrState>> + 'a {
    // Landing embeds the synchronization, verification and fixer futures,
    // even when this pass only needs to wait for approval. Keep that state
    // machine out of the graph's poll frame on both fresh and resumed land.
    Box::pin(land_with_inner(state, pr_url, forge))
}

async fn land_with_inner<F: Forge>(
    state: &mut RunState,
    pr_url: &str,
    forge: &F,
) -> Result<PrState> {
    crate::pr_head::ensure_owner(state)?;
    anyhow::ensure!(
        state.unfinished_instruction_revision().is_none(),
        "instruction revision repair did not complete; explicitly recover and review the revised instruction before landing"
    );
    // Hold the final lane before recovery authorization, synchronization
    // and integrated verification. For a newly adopted PR use the forge's
    // canonical URL from the first read; a retained PR already has its key.
    let (lane, mut first) = if state.pr.is_some() {
        (lane_grant(state).await?, None)
    } else {
        let first = forge.view(&state.repo, pr_url).await?;
        let key = crate::landing_lane::LaneKey::resolve(
            &state.repo,
            Some(&first.pr.url),
            &state.config.merge.remote,
            &state.base_branch,
        )
        .await;
        let grant = lane_grant_for(state, &key).await?;
        let first = (!grant.waited()).then_some(first);
        (grant, first)
    };
    // A previously submitted request is resolved before any other action on
    // this lane, even if the PR head or the owner's decision has since moved.
    let reconciled_submission = if let Some(receipt) = lane.pending_receipt()? {
        let repo = state.repo.clone();
        let observed = receipt_view(forge, &repo, &receipt.pr).await;
        match observe_merge_receipt(&lane, receipt, &repo, forge, observed.clone()).await? {
            Some(terminal) => {
                first = Some(terminal);
                true
            }
            None => {
                let why = uncertain_merge_detail(pr_url);
                if let Some(seen) = observed {
                    stop(state, &repo, &seen.pr, &why).await?;
                    return Ok(seen.pr);
                }
                bail!("{why}");
            }
        }
    } else {
        false
    };
    let mut initial_seen = if reconciled_submission {
        first
    } else {
        match prepare_land_sync_recovery(state, pr_url, forge).await? {
            LandSyncPrep::Continue(seen) => seen.or(first),
            LandSyncPrep::Stop(pr) => return Ok(pr),
        }
    };
    state.land_unrelated = None;
    let reopening_hold = crate::merge_decision::resumable_hold(state);
    let repo = state.repo.clone();
    let budget = state.config.graph.land_rounds;
    let mut round = 0usize;
    let ci = state.config.merge.ci.expectation();
    if ci == CiExpectation::Absent {
        state.event(
            "land",
            "CI not expected ([merge] ci = \"none\"); check status ignored",
        );
    }
    let mut waited = Duration::ZERO;
    // Comment bodies the fixer has already been shown. A comment is
    // outstanding until it has been handed over once; after that it is a
    // recorded decision, not an open question, and re-feeding it would loop the
    // budget away on a comment the fixer already declined with an argument.
    let mut shown: BTreeSet<String> = BTreeSet::new();
    // Await the last successfully published head, including across resumes.
    let mut awaiting_head: Option<String> = state.pr_pushed_head.clone();
    // Whether a settled-checks refusal has already been given its one re-look.
    let mut rechecked = false;
    // `lane` stays live through every sync and integrated check wait. Returning
    // on an owner question drops the grant; a resume reacquires and reads anew.

    // Marks the run resumable through exactly this function, not through a
    // fresh competition: `RunStatus::resumable` excludes only `Merged`,
    // `Ready` and `Failed`, and `merge`'s own re-entry guard looks for this
    // status specifically to know a resumed run belongs back in `land`
    // rather than at a second `gh pr create`. Set on every entry - fresh or
    // resumed - because a resume that parked here again must keep reading
    // `Landing`, not whatever a first pass through `merge` left behind.
    state.status = RunStatus::Landing;
    state.event("land", format!("watching {pr_url}"));
    state.save()?;

    // An armed merge recorded by an earlier pass may or may not have reached
    // the forge (the record is written before the call). It is taken back on
    // the first observation, where a pull request is known to stop with.
    let mut resumed_armed = state.land_armed_head.is_some();

    'landing: loop {
        let seen = match initial_seen.take() {
            Some(seen) => seen,
            None => forge.view(&repo, pr_url).await?,
        };
        let mut pr = seen.pr.clone();
        pr.review_comments.retain(|c| !shown.contains(&c.body));
        state.pr = Some(crate::run::PrRecord {
            url: pr.url.clone(),
            number: pr.number,
            state: pr.state.as_str().to_owned(),
            checks: pr.checks.as_str().to_owned(),
            round,
            rounds: budget,
            red_at_merge: Vec::new(),
        });
        state.save()?;

        if pr.state == PrLifecycle::Open {
            anyhow::ensure!(
                seen.base == state.base_branch,
                "PR target is {:?}, but this run holds the {:?} landing lane",
                seen.base,
                state.base_branch
            );
            state.observe_branch_owner_holds(&seen.head).await;
            state.save()?;
        }
        crate::pr_head::ensure_owner(state)?;
        if reopening_hold && !reconciled_submission {
            anyhow::ensure!(
                pr.state == PrLifecycle::Open,
                "held PR is no longer open; cannot request a fresh decision"
            );
            // An explicit resume authorizes a fresh question only. Preserve the
            // answered card, and never enter repair/rebase/merge on this pass.
            disarm(forge, state, &repo, pr.number).await?;
            let previous = state.merge_decision.take();
            let binding = state.land_approval.take();
            state.config.graph.land_approval = true;
            let subject = merge_subject(
                crate::graph::landing_title(state, &seen.title),
                &crate::graph::landing_subject_source(state),
            );
            let contested = contested_to_ask(state);
            if let Err(error) =
                approval_gate(state, &pr, &subject, contested.as_ref(), &seen.head).await
            {
                state.merge_decision = previous;
                state.land_approval = binding;
                return Err(error);
            }
            state.end_pass_parked(crate::run::ParkCause::Question);
            state.parked = true;
            state.event("land", format!("explicit resume reopened held decision {}; parked awaiting a fresh owner answer", previous.as_ref().map(|d| d.question.as_str()).unwrap_or_default()));
            state.save()?;
            return Ok(pr);
        }
        if !reconciled_submission && owner_stop(state, &mut pr, forge).await? {
            return Ok(pr);
        }

        if std::mem::take(&mut resumed_armed) && pr.state == PrLifecycle::Open {
            // An approval already given for the same head is reused, so
            // nothing is asked twice. A failed disable
            // stops the run with the record kept: pushing on could change the
            // head under an arm that is still live.
            if let Err(e) = disarm(forge, state, &repo, pr.number).await {
                if e.is::<crate::repo_lock::ResourceBlocked>() {
                    return Err(e);
                }
                let why = format!(
                    "a previous pass may have armed auto-merge and it could not be disabled \
                     on resume: {e}"
                );
                stop(state, &repo, &pr, &why).await?;
                return Ok(pr);
            }
        }

        // The head moved away from the one auto-merge was armed on, by
        // someone other than this loop. The arm is pinned and would refuse to
        // merge the new commit, but the approval was for the old one: take it
        // back and go through the normal path again.
        if pr.state == PrLifecycle::Open
            && !seen.head.is_empty()
            && state
                .land_armed_head
                .as_deref()
                .is_some_and(|armed| !armed.eq_ignore_ascii_case(&seen.head))
        {
            if let Err(e) = disarm(forge, state, &repo, pr.number).await {
                if e.is::<crate::repo_lock::ResourceBlocked>() {
                    return Err(e);
                }
                let why = format!(
                    "the head moved while auto-merge was armed and it could not be disabled: {e}"
                );
                stop(state, &repo, &pr, &why).await?;
                return Ok(pr);
            }
        }

        if state.land_sync_pending && pr.state == PrLifecycle::Open {
            // Disarming can outlive an owner answer. Consume it before our
            // own rebase invalidates the head shown on the decision card.
            if owner_stop(state, &mut pr, forge).await? {
                return Ok(pr);
            }
            if Box::pin(lagging_self_publication(state, &seen.head)).await? {
                if waited < WAIT_CEILING {
                    waited += POLL;
                    forge.poll().await;
                    continue;
                }
                let why = format!(
                    "forge did not observe the published repair head {} (still showing {})",
                    state.pr_pushed_head.as_deref().unwrap_or_default(),
                    seen.head
                );
                stop_disarmed(forge, state, &repo, &pr, &why).await?;
                return Ok(pr);
            }
            let repair_answer = state.land_approval.as_ref().is_some_and(|binding| {
                binding.head.eq_ignore_ascii_case(&seen.head)
                    && ask::Questions::open()
                        .get_for_effects(&binding.question)
                        .is_ok_and(|q| {
                            q.run == state.id
                                && q.node == APPROVAL_NODE
                                && q.status == ask::QuestionStatus::Answered
                                && matches!(approval(q.resolution().as_deref()), Approval::Repair)
                        })
            });
            if repair_answer {
                let subject = merge_subject(
                    crate::graph::landing_title(state, &seen.title),
                    &crate::graph::landing_subject_source(state),
                );
                let contested = contested_to_ask(state);
                if matches!(
                    approval_gate(state, &pr, &subject, contested.as_ref(), &seen.head).await?,
                    ApprovalGate::Repair
                ) {
                    if let Err(why) = disarm(forge, state, &repo, pr.number).await {
                        if why.is::<crate::repo_lock::ResourceBlocked>() {
                            return Err(why);
                        }
                        state.event("repair", format!("auto-merge could not be disabled: {why}; repair preflight will retry"));
                        state.save()?;
                    }
                    return Ok(pr);
                }
            }
            let synced = resume_landing_head(state, &seen.head, pr_url, forge, None).await;
            // A stop detected before publication must apply its durable
            // decision, even when verification returned an error meanwhile.
            if owner_stop(state, &mut pr, forge).await? {
                return Ok(pr);
            }
            let head = synced?;
            awaiting_head = Some(head);
            waited = Duration::ZERO;
            rechecked = false;
            // Read CI and approvals afresh, never from the pre-push observation.
            continue;
        }

        // A stale base is independent of the CI rollup. Keep the public-head
        // lease, but synchronize before waiting for checks on the old tree.
        if pr.state == PrLifecycle::Open
            && pr.blocking == Blocking::Behind
            && bound_head(&seen.head, &seen.head, awaiting_head.as_deref()).is_some()
        {
            let synced = synchronize_landing(state, &mut pr, &seen.head, pr_url, forge).await?;
            let Some(head) = synced else {
                return Ok(pr);
            };
            awaiting_head = Some(head);
            rechecked = false;
            waited = Duration::ZERO;
            continue;
        }

        if pr.state == PrLifecycle::Open {
            if bound_head(&seen.head, &seen.rollup_head, awaiting_head.as_deref()).is_none() {
                if waited >= WAIT_CEILING {
                    let want = awaiting_head.as_deref().unwrap_or_default();
                    let why = format!(
                        "the pull request's checks were still not about one readable head after \
                         {} minutes (expected {}, pull request points at {}, checks are for {}); \
                         someone may have pushed over it",
                        WAIT_CEILING.as_secs() / 60,
                        if want.is_empty() { "any" } else { want },
                        if seen.head.is_empty() {
                            "nothing readable"
                        } else {
                            &seen.head
                        },
                        if seen.rollup_head.is_empty() {
                            "nothing readable"
                        } else {
                            &seen.rollup_head
                        },
                    );
                    stop_disarmed(forge, state, &repo, &pr, &why).await?;
                    return Ok(pr);
                }
                waited += POLL;
                forge.poll().await;
                continue;
            }
            // Reset once, when the awaited head first shows up; resetting on
            // every re-observation would let a standing refusal wait forever.
            if awaiting_head.take().is_some() {
                // The checks now being read belong to the new head; give them
                // the same grace a fresh pull request gets.
                waited = Duration::ZERO;
            }
        }

        // The merge-state grace is head-bound and durable. Reruns reset the
        // checks clock, but must not extend this deadline across resumes.
        let decision_wait = if pr.checks == Checks::Red && pr.blocking == Blocking::Unsaid {
            let first = state
                .land_unsaid
                .get_or_insert_with(|| (seen.head.clone(), forge.now()));
            if !first.0.eq_ignore_ascii_case(&seen.head) {
                *first = (seen.head.clone(), forge.now());
            }
            let elapsed = Duration::from_secs(forge.now().saturating_sub(first.1).max(0) as u64);
            state.save()?;
            elapsed
        } else {
            waited
        };
        let proposed = decide_with(&pr, round, budget, decision_wait, ci);
        if pr.checks == Checks::Red && pr.blocking == Blocking::Unsaid && proposed == Step::Wait {
            if waited >= WAIT_CEILING {
                stop_disarmed(
                    forge,
                    state,
                    &repo,
                    &pr,
                    "merge state remained unreadable; refusing to merge on a guess",
                )
                .await?;
                return Ok(pr);
            }
            waited += POLL;
            forge.poll().await;
            continue;
        }

        // A failed workflow run is rerun once, judged by its own run rather
        // than by the rollup's aggregate: another run still pending, or a fix
        // budget already spent, must not keep a flaky failure from its one
        // rerun. It spends no round and no attempt.
        if ci == CiExpectation::Expected
            && pr.state == PrLifecycle::Open
            && state.config.graph.rerun_flaky_checks
        {
            let include_optional = pr.checks == Checks::Red
                && matches!(proposed, Step::Fix { .. } | Step::GiveUp { .. });
            let failing = rerunnable_with(&seen.contexts, include_optional);
            let now = forge.now();
            match rerun_step(&failing, state.land_reruns.as_ref(), &seen.head, now) {
                RerunStep::Rerun(runs) => {
                    let rec = state.land_reruns.get_or_insert_with(Default::default);
                    if !rec.head.eq_ignore_ascii_case(&seen.head) {
                        *rec = LandReruns {
                            head: seen.head.clone(),
                            runs: BTreeMap::new(),
                        };
                    }
                    for run in &runs {
                        rec.runs.insert(run.clone(), now);
                    }
                    // Durable before the call: a restart must not
                    // rerun the same run twice. A save that fails
                    // means no rerun.
                    state.save()?;
                    let mut any = false;
                    for run in &runs {
                        let names = failing
                            .iter()
                            .filter(|(_, r)| r.as_deref() == Some(run))
                            .map(|(l, _)| l.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        match forge.rerun(&repo, run).await {
                            Ok(()) => {
                                any = true;
                                state.event(
                                    "land",
                                    format!("reran failed check(s) {names} (run {run})"),
                                );
                            }
                            // Stays recorded: never a retry loop.
                            Err(e) => state.event(
                                "land",
                                format!("could not rerun check(s) {names} (run {run}): {e:#}"),
                            ),
                        }
                    }
                    state.save()?;
                    if any {
                        waited = Duration::ZERO;
                        forge.poll().await;
                        continue;
                    }
                }
                RerunStep::Grace => {
                    if waited >= WAIT_CEILING {
                        let why = format!(
                            "checks were still failing after a rerun and {} minutes",
                            WAIT_CEILING.as_secs() / 60
                        );
                        stop(state, &repo, &pr, &why).await?;
                        return Ok(pr);
                    }
                    waited += POLL;
                    forge.poll().await;
                    continue;
                }
                RerunStep::Fix => {}
            }
        }

        let step = proposed;
        // Armed on exactly this head: the forge is doing the waiting. A
        // decision to merge (or keep waiting) is only watched, never re-armed
        // and never re-approved; anything else - a red check, a comment, a
        // conflict - falls through to its own arm, which disarms first.
        let armed_here = state
            .land_armed_head
            .as_deref()
            .is_some_and(|armed| armed.eq_ignore_ascii_case(&seen.head));
        if armed_here && matches!(step, Step::Merge | Step::Wait) {
            if waited >= WAIT_CEILING {
                let required = if seen.base.is_empty() {
                    None
                } else {
                    forge.required_contexts(&repo, &seen.base).await
                };
                let why = format!(
                    "auto-merge was armed on {} but the pull request did not merge within {} \
                     minutes ({})",
                    seen.head,
                    WAIT_CEILING.as_secs() / 60,
                    waiting_on(&seen.merge_state, &seen.contexts, required.as_ref())
                );
                stop_disarmed(forge, state, &repo, &pr, &why).await?;
                return Ok(pr);
            }
            waited += POLL;
            forge.poll().await;
            continue;
        }
        if armed_here && !matches!(step, Step::Done { .. }) {
            // Not merging or waiting any more: whatever is next may change the
            // head or give up, and neither may leave the arm standing.
            if let Err(e) = disarm(forge, state, &repo, pr.number).await {
                if e.is::<crate::repo_lock::ResourceBlocked>() {
                    return Err(e);
                }
                let why = format!("auto-merge could not be disabled: {e}");
                stop(state, &repo, &pr, &why).await?;
                return Ok(pr);
            }
        }
        if pr.checks == Checks::Red
            && matches!(step, Step::Fix { .. } | Step::GiveUp { .. })
            && pr.review_comments.is_empty()
            && let Some(evidence) = forge.attribution(state, &seen).await
            && evidence.unrelated(&seen.head, &pr.failing)
        {
            if owner_stop(state, &mut pr, forge).await? {
                return Ok(pr);
            }
            // Attribution does not authorize action against an unseen push.
            let fresh = forge.view(&repo, pr_url).await?;
            if fresh.head != seen.head
                || fresh.rollup_head != seen.rollup_head
                || fresh.pr.state != PrLifecycle::Open
                || fresh.pr.checks != Checks::Red
                || fresh.pr.failing != pr.failing
                || fresh
                    .pr
                    .review_comments
                    .iter()
                    .any(|c| !shown.contains(&c.body))
            {
                continue;
            }
            hold_unrelated(state, &pr, evidence).await?;
            return Ok(pr);
        }
        match step {
            Step::Wait => {
                if waited >= WAIT_CEILING {
                    let why = format!(
                        "checks were still running after {} minutes",
                        WAIT_CEILING.as_secs() / 60
                    );
                    stop(state, &repo, &pr, &why).await?;
                    return Ok(pr);
                }
                waited += POLL;
                forge.poll().await;
            }
            Step::Done { merged } => {
                if merged {
                    state.pr_merged_head = (!seen.head.is_empty()).then(|| seen.head.clone());
                }
                // Auto-merge is pinned to the approved head, but the forge's
                // own handling of a later push is not something magi can
                // see: if the pull request merged on another commit, say so
                // loudly rather than record a clean landing.
                if let Some(armed) = state.land_armed_head.take() {
                    if merged && !seen.head.is_empty() && !armed.eq_ignore_ascii_case(&seen.head) {
                        let msg = format!(
                            "{} merged on {} but the owner approved {armed}; review what landed",
                            pr.url, seen.head
                        );
                        tracing::warn!("{msg}");
                        state.event("land", msg);
                        // Only an arm left by an older build can get here.
                        // The wording is fixed so a repeat does not relight
                        // the notice.
                        crate::notices::raise_with(
                            crate::notices::Notice::warn(
                                &format!("merged-unapproved-head:{}", state.id),
                                "A pull request merged on a commit the owner did not approve; \
                                 review what landed",
                            )
                            .link(crate::notices::Link::Run {
                                id: state.id.clone(),
                            }),
                            &state.config.notify,
                        );
                    }
                }
                state.status = if merged {
                    RunStatus::Merged
                } else {
                    RunStatus::Ready
                };
                let detail = if merged {
                    format!("{} was merged", pr.url)
                } else {
                    format!("{} was closed without merging", pr.url)
                };
                state.merge = Some(MergeOutcome {
                    mode: MergeMode::Pr,
                    ok: merged,
                    detail: detail.clone(),
                    empty: false,
                });
                state.event("land", detail);
                state.save()?;
                write_pr_state_through(state, pr.state);
                return Ok(pr);
            }
            Step::Merge => {
                state.check_delivery_evidence(&seen.head)?;
                let subject = merge_subject(
                    crate::graph::landing_title(state, &seen.title),
                    &crate::graph::landing_subject_source(state),
                );
                // The owner sees the panel before the one irreversible step,
                // and an unanswered question is a hold: silence never merges.
                //
                // The dedicated policy includes existing consent and post-repair
                // decisions; repair choice availability never grants merge authority.
                let contested = contested_to_ask(state);
                if !approval_reasons(state).is_empty() {
                    match approval_gate(state, &pr, &subject, contested.as_ref(), &seen.head)
                        .await?
                    {
                        ApprovalGate::Approved => {}
                        ApprovalGate::Repair => {
                            // The driver consumes the saved request under the existing
                            // run/task claim. No merge, no second run or task.
                            if let Err(why) = disarm(forge, state, &repo, pr.number).await {
                                if why.is::<crate::repo_lock::ResourceBlocked>() {
                                    return Err(why);
                                }
                                state.event("repair", format!("auto-merge could not be disabled: {why}; repair preflight will retry"));
                                state.save()?;
                            }
                            return Ok(pr);
                        }
                        ApprovalGate::Held => {
                            // Another entry point may have saved a stop after
                            // the first read above. Apply its durable action.
                            if owner_stop(state, &mut pr, forge).await? {
                                return Ok(pr);
                            }
                            stop(
                                state,
                                &repo,
                                &pr,
                                "the owner did not approve the merge (held or unanswered)",
                            )
                            .await?;
                            return Ok(pr);
                        }
                        // Filed (or still standing from an earlier visit) and
                        // not yet answered. Park here rather than wait: the
                        // question survives on disk, the daemon hands this
                        // run's slot to something else, and a later resume
                        // re-enters `land`, finds the same question, and
                        // either merges or stops depending on what it says
                        // by then.
                        ApprovalGate::Pending => {
                            state.end_pass_parked(crate::run::ParkCause::Question);
                            state.parked = true;
                            state.event(
                                "land",
                                "parked awaiting merge approval - resumes once answered",
                            );
                            state.save()?;
                            return Ok(pr);
                        }
                    }
                }
                // Open and past the gate above, so `seen.head` is the commit
                // the checks were bound to and the owner approved.
                //
                // Merge directly, bound to that commit. Auto-merge is not
                // armed any more: the forge checks `--match-head-commit` only
                // when the request is made, so an arm outlives the head it
                // was made for, and a push of another commit whose
                // requirements are met first would merge without approval.
                // A direct merge is checked by the forge at the moment it
                // happens, so only the approved head can land.
                let observed_head = seen.head.clone();
                // Read the pull request again just before: the state seen
                // above can be a moment old.
                {
                    let fresh = forge.view(&repo, pr_url).await.ok();
                    if let Some(current) = &fresh
                        && current.pr.state == PrLifecycle::Open
                    {
                        anyhow::ensure!(
                            current.base == state.base_branch,
                            "PR target changed before merge; refusing to merge under a different lane"
                        );
                    }
                    if fresh.as_ref().is_some_and(|current| {
                        current.pr.state == PrLifecycle::Open
                            && current.head.eq_ignore_ascii_case(&observed_head)
                            && Blocking::of(&current.merge_state) == Blocking::Behind
                    }) {
                        pr.blocking = Blocking::Behind;
                        let synced =
                            synchronize_landing(state, &mut pr, &observed_head, pr_url, forge)
                                .await?;
                        let Some(head) = synced else {
                            return Ok(pr);
                        };
                        awaiting_head = Some(head);
                        rechecked = false;
                        waited = Duration::ZERO;
                        continue 'landing;
                    }
                    if !direct_merge_is_safe(
                        fresh.as_ref(),
                        &observed_head,
                        &shown,
                        round,
                        budget,
                        waited,
                        ci,
                    ) {
                        if waited >= WAIT_CEILING {
                            let why = "the pull request did not settle on the approved head \
                                       before it could be merged";
                            stop(state, &repo, &pr, why).await?;
                            return Ok(pr);
                        }
                        state.event(
                            "land",
                            "the pull request changed before merging; looking again",
                        );
                        waited += POLL;
                        forge.poll().await;
                        continue;
                    }
                }
                let argv = merge_argv_at(pr.number, &subject, &observed_head);
                let out = {
                    let grant = &lane;
                    crate::pr_head::ensure_owner(state)?;
                    if let Some(task_id) = state
                        .origin
                        .as_ref()
                        .and_then(|origin| origin.task.as_ref())
                    {
                        let task = crate::queue::Queue::open()
                            .get(task_id)
                            .context("cannot verify the task owner immediately before merge")?;
                        if task.execution_runs().last() != Some(&state.id)
                            || task.operator_held()
                            || task.status == crate::queue::TaskStatus::Done
                        {
                            bail!(
                                "task ownership or an operator hold superseded this merge approval"
                            );
                        }
                    }
                    if let Some(binding) = &state.land_approval {
                        let current = ask::Questions::open().get_for_effects(&binding.question)?;
                        if merge_consent_superseded(state, &current)?
                            || current.run != state.id
                            || !binding.head.eq_ignore_ascii_case(&observed_head)
                            || approval(current.resolution().as_deref()) != Approval::Merge
                            || current.merge_target.as_ref().is_some_and(|t| {
                                t.pr != pr.url || !t.head.eq_ignore_ascii_case(&observed_head)
                            })
                        {
                            bail!(
                                "merge decision is stale or no longer authorizes the reviewed head"
                            );
                        }
                    }
                    submit_merge(state, grant, &repo, &pr, &argv, &observed_head, forge).await?
                };
                let op = merge_op(state, &observed_head);
                let after_seen = receipt_view(forge, &repo, pr_url).await;
                let definitive_refusal = !out.0 && definitive_merge_refusal(pr.number, &out.1);
                let after_seen = if definitive_refusal {
                    after_seen
                } else {
                    let receipt = lane.receipt(&op)?.context("merge receipt is missing")?;
                    let terminal =
                        observe_merge_receipt(&lane, receipt, &repo, forge, after_seen).await?;
                    let Some(terminal) = terminal else {
                        stop(state, &repo, &pr, &uncertain_merge_detail(pr_url)).await?;
                        return Ok(pr);
                    };
                    if terminal.pr.state == PrLifecycle::Closed {
                        stop(
                            state,
                            &repo,
                            &pr,
                            "the pull request was closed after a merge submission",
                        )
                        .await?;
                        return Ok(pr);
                    }
                    Some(terminal)
                };
                if out.0 {
                    state.pr_merged_head = after_seen
                        .as_ref()
                        .map(|seen| seen.head.clone())
                        .filter(|head| !head.is_empty());
                    pr.state = PrLifecycle::Merged;
                    state.status = RunStatus::Merged;
                    state.merge = Some(MergeOutcome {
                        mode: MergeMode::Pr,
                        ok: true,
                        detail: format!("gh {}", argv.join(" ")),
                        empty: false,
                    });
                    // The last `state.pr` snapshot is whatever the poll before
                    // this merge observed - still `open` - and nothing below
                    // refreshes it from GitHub again, so the UI's round rail
                    // would otherwise keep animating a merged run forever.
                    if let Some(pr_record) = state.pr.as_mut() {
                        pr_record.state = pr.state.as_str().to_owned();
                    }
                    state.event("land", format!("merged {} as `{subject}`", pr.url));
                    announce_red_merge(state, &pr).await;
                    state.save()?;
                    write_pr_state_through(state, pr.state);
                    return Ok(pr);
                }
                let after = after_seen.as_ref().map(|s| s.pr.state);
                if let Some(outcome) = merged_after_all(&argv, &out.1, after) {
                    state.pr_merged_head = after_seen
                        .as_ref()
                        .map(|s| s.head.clone())
                        .filter(|h| !h.is_empty());
                    pr.state = PrLifecycle::Merged;
                    state.status = RunStatus::Merged;
                    state.merge = Some(outcome);
                    if let Some(pr_record) = state.pr.as_mut() {
                        pr_record.state = pr.state.as_str().to_owned();
                    }
                    state.event("land", format!("merged {} as `{subject}`", pr.url));
                    announce_red_merge(state, &pr).await;
                    state.save()?;
                    write_pr_state_through(state, pr.state);
                    return Ok(pr);
                }
                let verdict = classify_refusal(after_seen.as_ref(), rechecked, &observed_head, ci);
                match verdict {
                    Refused::Behind => {
                        pr.blocking = Blocking::Behind;
                        let synced =
                            synchronize_landing(state, &mut pr, &observed_head, pr_url, forge)
                                .await?;
                        let Some(head) = synced else {
                            return Ok(pr);
                        };
                        awaiting_head = Some(head);
                        rechecked = false;
                        waited = Duration::ZERO;
                        continue 'landing;
                    }
                    Refused::Final => {
                        let merge_state = after_seen
                            .as_ref()
                            .map(|s| s.merge_state.as_str())
                            .filter(|m| !m.is_empty())
                            .unwrap_or("unknown");
                        // Which refusal this was decides what a person has to
                        // do about it, so the two are worded apart; both carry
                        // the forge's own message.
                        let why = format!(
                            "the merge was refused: {} (merge state: {merge_state})",
                            out.1
                        );
                        stop(state, &repo, &pr, &why).await?;
                        return Ok(pr);
                    }
                    verdict => {
                        // Back to the top, which re-decides and passes the
                        // approval gate again, a poll later. `waited` is not
                        // reset here: only a pushed fix restarts it, or a
                        // standing refusal would wait forever.
                        if waited >= WAIT_CEILING {
                            let why = format!(
                                "the merge was still refused after {} minutes: {}",
                                WAIT_CEILING.as_secs() / 60,
                                out.1
                            );
                            stop(state, &repo, &pr, &why).await?;
                            return Ok(pr);
                        }
                        if verdict == Refused::Recheck {
                            rechecked = true;
                        }
                        state.event(
                            "land",
                            "merge refused while the branch policy is not satisfied yet; waiting",
                        );
                        state.save()?;
                        waited += POLL;
                        forge.poll().await;
                    }
                }
            }
            Step::Rebase => {
                let synced = synchronize_landing(state, &mut pr, &seen.head, pr_url, forge).await?;
                let Some(head) = synced else {
                    return Ok(pr);
                };
                awaiting_head = Some(head);
                rechecked = false;
                waited = Duration::ZERO;
                continue 'landing;
            }
            Step::GiveUp { reason } => {
                stop(state, &repo, &pr, &reason).await?;
                return Ok(pr);
            }
            Step::Fix { reason } => {
                round += 1;
                waited = Duration::ZERO;
                for c in &pr.review_comments {
                    shown.insert(c.body.clone());
                }
                state.event("land", format!("round {round}: {reason}"));
                state.save()?;

                let logs = failing_logs(&repo, &seen.failing_urls).await;
                let was_red = pr.checks == Checks::Red;
                if owner_stop(state, &mut pr, forge).await? {
                    return Ok(pr);
                }
                let fixed = forge.fix(state, &pr, round, budget, &reason, &logs).await?;
                if owner_stop(state, &mut pr, forge).await? {
                    return Ok(pr);
                }
                match fixed {
                    Fixed::Committed { head } => {
                        // Whatever the next look shows may still be the
                        // previous head; see `awaiting_new_head`.
                        state.pr_pushed_head = Some(head.clone());
                        state.land_sync_checkpoint = None;
                        awaiting_head = Some(head);
                        rechecked = false;
                        waited = Duration::ZERO;
                        forge.poll().await;
                    }
                    Fixed::Declined if was_red => {
                        // Review comments may have required this round even
                        // when CI was unrelated. Once the fixer has read them,
                        // use the same structural attribution before charging
                        // a no-commit stop to the task.
                        if let Some(evidence) = forge.attribution(state, &seen).await
                            && evidence.unrelated(&seen.head, &pr.failing)
                        {
                            let fresh = forge.view(&repo, pr_url).await?;
                            if fresh.head != seen.head
                                || fresh.rollup_head != seen.rollup_head
                                || fresh.pr.state != PrLifecycle::Open
                                || fresh.pr.checks != Checks::Red
                                || fresh.pr.failing != pr.failing
                                || fresh
                                    .pr
                                    .review_comments
                                    .iter()
                                    .any(|c| !shown.contains(&c.body))
                            {
                                continue;
                            }
                            if owner_stop(state, &mut pr, forge).await? {
                                return Ok(pr);
                            }
                            hold_unrelated(state, &pr, evidence).await?;
                            return Ok(pr);
                        }
                        let why = format!(
                            "the fixer produced no commit while {} check(s) were failing \
                             ({}); stopping instead of looping on an unchanged tree",
                            pr.failing.len(),
                            pr.failing.join(", ")
                        );
                        stop(state, &repo, &pr, &why).await?;
                        return Ok(pr);
                    }
                    // Comment-driven round with no commit: the fixer read the
                    // comments and changed nothing, which is a decision it is
                    // allowed to make. The comments are recorded as shown, so
                    // the next observation sees a clean pull request.
                    Fixed::Declined => state.event(
                        "land",
                        format!("round {round}: fixer declined the comments, nothing committed"),
                    ),
                    Fixed::Deferred => {
                        // No fixer was available to judge these comments or
                        // checks. Keep the previous completed-round count and
                        // return without handing the PR off as a task failure.
                        state.status = RunStatus::Blocked;
                        state.save()?;
                        return Ok(pr);
                    }
                    Fixed::Failed(why) => {
                        stop(state, &repo, &pr, &format!("the fix round failed: {why}")).await?;
                        return Ok(pr);
                    }
                }
                state.save()?;
            }
        }
    }
}

/// Owner decision for a CI failure independently reproduced on the base.
pub const CI_HOLD_NODE: &str = "land-ci-unrelated";

/// Durable machine-hold evidence, bound to one observed PR head.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CiHold {
    /// Head that exhibited the independently reproduced failures.
    pub head: String,
    /// Typed owner question controlling resumption.
    pub question: String,
    /// Complete structured facts used to attribute the failures.
    pub evidence: CiEvidence,
}

/// Only structured forge annotations are compared, never log prose.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CiFailure {
    path: String,
    start_line: u64,
    end_line: u64,
    title: String,
    message: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CiCheckEvidence {
    label: String,
    head_check: u64,
    base_check: u64,
    app: u64,
    run: String,
    base_run: String,
    head_failures: Vec<CiFailure>,
    base_failures: Vec<CiFailure>,
    rerun_exhausted: bool,
}

/// Pinned Git diff and forge failure annotations used for CI attribution.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CiEvidence {
    head: String,
    base: String,
    changed: Vec<String>,
    checks: Vec<CiCheckEvidence>,
}

impl CiEvidence {
    /// Every red check must have the same located failure on the base, outside
    /// the diff. Changes to CI/build configuration invalidate this inference.
    fn unrelated(&self, head: &str, failing: &[String]) -> bool {
        if self.head != head
            || self.base.is_empty()
            || failing.is_empty()
            || self.changed.iter().any(|p| {
                p.starts_with(".github/")
                    || p.starts_with(".config/")
                    || p.starts_with(".cargo/")
                    || matches!(
                        p.rsplit('/').next().unwrap_or(p),
                        "Cargo.toml"
                            | "Cargo.lock"
                            | "Makefile.toml"
                            | "build.rs"
                            | "rust-toolchain.toml"
                    )
            })
        {
            return false;
        }
        failing.iter().all(|label| {
            let matches: Vec<_> = self.checks.iter().filter(|c| &c.label == label).collect();
            matches.len() == 1
                && matches[0].rerun_exhausted
                && !matches[0].head_failures.is_empty()
                && matches[0].head_failures.iter().all(|f| {
                    // Workflow-level exit-code annotations do not identify a
                    // failing test or source file, and prove nothing here.
                    !f.path.is_empty()
                        && !f.path.starts_with('.')
                        && !f.path.contains("..")
                        && !f.path.starts_with('/')
                        && !self.changed.contains(&f.path)
                        && matches[0].base_failures.contains(f)
                })
        })
    }
}

async fn ci_json(repo: &Path, endpoint: String) -> Option<serde_json::Value> {
    let out = gh(repo, &["api".into(), endpoint]).await.ok()?;
    if !out.ok {
        return None;
    }
    serde_json::from_str(&out.stdout).ok()
}

async fn ci_annotations(repo: &Path, check: &serde_json::Value) -> Option<Vec<CiFailure>> {
    let count = check.pointer("/output/annotations_count")?.as_u64()?;
    if count == 0 || count >= 100 {
        return None;
    }
    let id = check.get("id")?.as_u64()?;
    let value = ci_json(
        repo,
        format!("repos/{{owner}}/{{repo}}/check-runs/{id}/annotations?per_page=100"),
    )
    .await?;
    let annotations = value.as_array()?;
    if annotations.len() != count as usize {
        return None;
    }
    annotations
        .iter()
        .filter(|a| a["annotation_level"] == "failure")
        .map(|a| {
            Some(CiFailure {
                path: a["path"].as_str()?.into(),
                start_line: a["start_line"].as_u64()?,
                end_line: a["end_line"].as_u64()?,
                title: a["title"].as_str()?.into(),
                message: a["message"].as_str()?.into(),
            })
        })
        .collect()
}

async fn ci_runs(repo: &Path, sha: &str) -> Option<Vec<serde_json::Value>> {
    let value = ci_json(
        repo,
        format!("repos/{{owner}}/{{repo}}/commits/{sha}/check-runs?per_page=100&filter=latest"),
    )
    .await?;
    let runs = value["check_runs"].as_array()?;
    if value["total_count"].as_u64()? != runs.len() as u64 || runs.len() >= 100 {
        return None;
    }
    Some(runs.clone())
}

async fn collect_ci_evidence(state: &RunState, seen: &Seen) -> Option<CiEvidence> {
    let repo = &state.repo;
    let base_ref = format!("refs/remotes/{}/{}", state.config.merge.remote, seen.base);
    let base = git::git_raw(repo, &["rev-parse", "--verify", &base_ref])
        .await
        .ok()?;
    if !base.ok() {
        return None;
    }
    let range = format!("{}...{}", base.stdout, seen.head);
    // No rename detection: both old and new paths must count as changed.
    let diff = git::git_raw(
        repo,
        &["diff", "--no-renames", "--name-only", "-z", &range, "--"],
    )
    .await
    .ok()?;
    if !diff.ok() {
        return None;
    }
    let head_runs = ci_runs(repo, &seen.head).await?;
    let base_runs = ci_runs(repo, &base.stdout).await?;
    let mut checks = Vec::new();
    for label in &seen.pr.failing {
        let matching = |runs: &[serde_json::Value]| {
            runs.iter()
                .filter(|r| r["name"].as_str() == Some(label))
                .cloned()
                .collect::<Vec<_>>()
        };
        let heads = matching(&head_runs);
        let bases = matching(&base_runs);
        if heads.len() != 1 || bases.len() != 1 {
            return None;
        }
        let h = &heads[0];
        let b = &bases[0];
        if h["conclusion"] != "failure"
            || b["conclusion"] != "failure"
            || h["status"] != "completed"
            || b["status"] != "completed"
            || h["head_sha"].as_str()? != seen.head
            || b["head_sha"].as_str()? != base.stdout
            || h.pointer("/app/id")?.as_u64()? != b.pointer("/app/id")?.as_u64()?
        {
            return None;
        }
        let run = run_of(h["details_url"].as_str()?)?;
        let contexts: Vec<_> = seen.contexts.iter().filter(|c| &c.label == label).collect();
        if contexts.len() != 1
            || contexts[0].run.as_ref() != Some(&run)
            || contexts[0].verdict != Verdict::Fail
        {
            return None;
        }
        // A persisted request alone is not a completed rerun: require the
        // workflow's structured attempt number as well.
        let workflow =
            ci_json(repo, format!("repos/{{owner}}/{{repo}}/actions/runs/{run}")).await?;
        let base_run = run_of(b["details_url"].as_str()?)?;
        let base_workflow = ci_json(
            repo,
            format!("repos/{{owner}}/{{repo}}/actions/runs/{base_run}"),
        )
        .await?;
        if base_workflow["head_sha"].as_str()? != base.stdout
            || base_workflow["head_branch"].as_str()? != seen.base
            || base_workflow["status"] != "completed"
            || base_workflow["conclusion"] != "failure"
            || base_workflow["workflow_id"].as_u64()? != workflow["workflow_id"].as_u64()?
        {
            return None;
        }
        let exhausted = state
            .land_reruns
            .as_ref()
            .is_some_and(|r| r.head == seen.head && r.runs.contains_key(&run))
            && workflow["head_sha"].as_str()? == seen.head
            && workflow["run_attempt"].as_u64()? > 1
            && workflow["status"] == "completed";
        checks.push(CiCheckEvidence {
            label: label.clone(),
            head_check: h["id"].as_u64()?,
            base_check: b["id"].as_u64()?,
            app: h.pointer("/app/id")?.as_u64()?,
            run,
            base_run,
            head_failures: ci_annotations(repo, h).await?,
            base_failures: ci_annotations(repo, b).await?,
            rerun_exhausted: exhausted,
        });
    }
    Some(CiEvidence {
        head: seen.head.clone(),
        base: base.stdout,
        changed: diff
            .stdout
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect(),
        checks,
    })
}

async fn hold_unrelated(state: &mut RunState, pr: &PrState, evidence: CiEvidence) -> Result<()> {
    let detail = serde_json::to_string(&evidence)?;
    let resume = "daemon: CI を確認して同じ run を再開する".to_owned();
    let hold = "operator: 保留して後で判断する".to_owned();
    let mut q = ask::Question::new(
        state.id.clone(),
        CI_HOLD_NODE.into(),
        "land".into(),
        "base でも再現する CI の失敗を検出したため、試行を消費せず保留しました".into(),
        format!(
            "必須チェックや承認は省略しません。再開時にも同じ workflow run は自動再実行しません。\n構造化された判定根拠:\n{detail}"
        ),
        vec![resume.clone(), hold.clone()],
    );
    q.actions.insert(
        resume,
        ask::ChoiceAction::Resume {
            run: state.id.clone(),
        },
    );
    q.actions.insert(hold, ask::ChoiceAction::Hold);
    ask::Questions::open().put_executable(&mut q)?;
    state.land_unrelated = Some(CiHold {
        head: evidence.head.clone(),
        question: q.id.clone(),
        evidence,
    });
    state.event("land", format!("[ci-unrelated] base reproduces every located failure after rerun; owner question {}: {detail}", q.id));
    state.end_pass_parked(crate::run::ParkCause::Question);
    state.parked = true;
    state.save()?;
    if let Err(e) = ask::notify(&state.config.notify, &q).await {
        tracing::warn!("could not notify about CI hold: {e:#}");
    }
    // A durable question and evidence are sufficient even if commenting fails.
    let body = stop_comment(
        &state.id,
        "CI failures independently reproduced on the base; awaiting an owner decision without charging the task attempt",
    );
    let (_, body) = crate::github_text::prepare(state, "", &body);
    gh(
        &state.repo,
        &[
            "pr".into(),
            "comment".into(),
            pr.number.to_string(),
            "--body".into(),
            body,
        ],
    )
    .await
    .ok();
    Ok(())
}

/// One observation, plus the two things [`PrState`] deliberately does not carry:
/// the title (needed for the squash subject) and where the failing checks'
/// logs live.
#[derive(Clone)]
struct Seen {
    pr: PrState,
    title: String,
    failing_urls: Vec<(String, String)>,
    /// `headRefOid`: the commit this observation, checks included, is about.
    head: String,
    /// The commit the checks belong to, read from the same GraphQL node as
    /// the checks themselves. Empty when unreadable.
    rollup_head: String,
    /// `mergeStateStatus` as the forge spelled it. [`Blocking`] folds BLOCKED
    /// and DRAFT together, and a stop reason has to say which.
    merge_state: String,
    /// Every check of the rollup, for naming what an armed merge waits on.
    contexts: Vec<CheckInfo>,
    /// `baseRefName`, to look up which contexts the base requires.
    base: String,
}

/// One check of the rollup as far as a stop reason needs it.
#[derive(Clone)]
struct CheckInfo {
    label: String,
    verdict: Verdict,
    required: Option<bool>,
    /// The workflow run the check belongs to; `None` for an external status.
    run: Option<String>,
}

/// What to do with a red head before a fix round is spent on it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RerunStep {
    /// Rerun these workflow runs (each not yet rerun for this head).
    Rerun(Vec<String>),
    /// Reran already and the forge may still report the old failure: wait.
    Grace,
    /// Nothing to rerun, or the rerun did not help: the fixer's turn.
    Fix,
}

/// Failed checks a rerun may help: a failure of a check that blocks (`required`
/// unreadable counts), as `(label, run)`. Judged one workflow run at a time;
/// pending checks in another run do not delay this run's rerun.
#[cfg(test)]
fn rerunnable(contexts: &[CheckInfo]) -> Vec<(String, Option<String>)> {
    rerunnable_with(contexts, false)
}

fn rerunnable_with(
    contexts: &[CheckInfo],
    include_optional: bool,
) -> Vec<(String, Option<String>)> {
    contexts
        .iter()
        .filter(|c| c.verdict == Verdict::Fail && (include_optional || c.required != Some(false)))
        // `gh run rerun --failed` refuses a run with a job still going.
        .filter(|c| {
            c.run.as_ref().is_none_or(|r| {
                !contexts.iter().any(|o| {
                    matches!(o.verdict, Verdict::Pending | Verdict::Unknown)
                        && o.run.as_ref() == Some(r)
                })
            })
        })
        .map(|c| (c.label.clone(), c.run.clone()))
        .collect()
}

/// Pure: rerun once per run id, wait out the grace, then hand over.
fn rerun_step(
    failing: &[(String, Option<String>)],
    record: Option<&LandReruns>,
    head: &str,
    now: i64,
) -> RerunStep {
    // A failure with no workflow run (an external status) cannot be rerun, and
    // the fixer's push re-runs everything anyway.
    if failing.is_empty() || failing.iter().any(|(_, run)| run.is_none()) {
        return RerunStep::Fix;
    }
    // Reruns belong to the head they were made on.
    let record = record.filter(|r| r.head.eq_ignore_ascii_case(head));
    let mut fresh: Vec<String> = Vec::new();
    let mut recent = false;
    for run in failing.iter().filter_map(|(_, run)| run.as_deref()) {
        match record.and_then(|r| r.runs.get(run)) {
            None => {
                if !fresh.iter().any(|f| f == run) {
                    fresh.push(run.to_owned());
                }
            }
            Some(&at) if now - at < crate::release_watch::RERUN_GRACE => recent = true,
            Some(_) => {}
        }
    }
    if !fresh.is_empty() {
        RerunStep::Rerun(fresh)
    } else if recent {
        RerunStep::Grace
    } else {
        RerunStep::Fix
    }
}

/// Read minimal live PR metadata (`url`, `number`, `state`, `headRefOid`,
/// `baseRefName`) for landing base-sync recovery admission and dispatch checks.
pub(crate) async fn observe_pr_summary(
    repo: &Path,
    pr_url: &str,
) -> Result<crate::land_sync_recovery::ObservedPr> {
    #[derive(serde::Deserialize)]
    struct Summary {
        #[serde(default)]
        url: String,
        #[serde(default)]
        number: u64,
        #[serde(default)]
        state: String,
        #[serde(default, rename = "headRefOid")]
        head_ref_oid: String,
        #[serde(default, rename = "baseRefName")]
        base_ref_name: String,
    }
    let view = gh(
        repo,
        &[
            "pr".to_owned(),
            "view".to_owned(),
            pr_url.to_owned(),
            "--json".to_owned(),
            "url,number,state,headRefOid,baseRefName".to_owned(),
        ],
    )
    .await?;
    if !view.ok {
        bail!("gh pr view {pr_url}: {}", view.combined());
    }
    let parsed: Summary = serde_json::from_str(&view.stdout).context("parse pull request json")?;
    Ok(crate::land_sync_recovery::ObservedPr {
        url: parsed.url,
        number: parsed.number,
        open: parsed.state.eq_ignore_ascii_case("OPEN"),
        head: parsed.head_ref_oid,
        base_branch: (!parsed.base_ref_name.is_empty()).then_some(parsed.base_ref_name),
    })
}

/// Read the pull request: `gh pr view` for the top-level thread and merge
/// state, `gh api graphql` for the last commit and its checks, `gh api` for the
/// inline review comments `gh pr view` does not report.
async fn observe(repo: &Path, pr_url: &str) -> Result<Seen> {
    let view = gh(
        repo,
        &[
            "pr".to_owned(),
            "view".to_owned(),
            pr_url.to_owned(),
            "--json".to_owned(),
            "url,number,state,title,reviews,comments,mergeStateStatus,headRefOid,baseRefName"
                .to_owned(),
        ],
    )
    .await?;
    if !view.ok {
        bail!("gh pr view {pr_url}: {}", view.combined());
    }
    let number = parse_pr(&view.stdout)?.number;
    let node = last_commit_node(repo, number).await;
    let mut seen = seen_from(&view.stdout, node.as_deref())?;

    let inline = gh(
        repo,
        &[
            "api".to_owned(),
            format!("repos/{{owner}}/{{repo}}/pulls/{}/comments", seen.pr.number),
        ],
    )
    .await?;
    if inline.ok {
        match parse_inline_comments(&inline.stdout) {
            Ok(mut comments) => seen.pr.review_comments.append(&mut comments),
            // An unreadable inline thread must not end a landing: the rollup
            // and the top-level thread are still real signal.
            Err(e) => tracing::warn!("inline review comments unreadable: {e}"),
        }
    } else {
        tracing::warn!(
            "gh api pulls/{}/comments: {}",
            seen.pr.number,
            inline.combined()
        );
    }
    Ok(seen)
}

/// Build a [`Seen`] from the `gh pr view` json and the last-commit node
/// response. No I/O.
///
/// The commit oid and the checks are read from the *same* node, so the rollup
/// is bound to the commit it belongs to by construction; two reads that agree
/// before and after another response prove nothing about what that response
/// held. The view's own rollup is never used. A node that is missing,
/// unreadable, carries GraphQL errors, or whose checks run past the page
/// leaves `rollup_head` empty and the checks `Unknown`, which the loop treats
/// as "look again" and never as a reason to merge.
fn seen_from(view_json: &str, node_json: Option<&str>) -> Result<Seen> {
    let mut pr = parse_pr(view_json)?;
    let raw: GhPr = serde_json::from_str(view_json).context("re-read pull request json")?;

    let mut rollup_head = String::new();
    let mut failing_urls = Vec::new();
    let mut contexts = Vec::new();
    let mut checks = Checks::Unknown;
    let mut failing = Vec::new();
    if let Some((oid, rollup)) = node_json.and_then(parse_last_commit_node) {
        (checks, failing) = rollup_verdict(&rollup);
        failing_urls = rollup
            .iter()
            .filter(|c| c.verdict() == Verdict::Fail)
            .filter_map(|c| c.url().map(|u| (c.label(), u.to_owned())))
            .collect();
        contexts = rollup
            .iter()
            .map(|c| CheckInfo {
                label: c.label(),
                verdict: c.verdict(),
                required: c.is_required,
                run: c.url().and_then(run_of),
            })
            .collect();
        rollup_head = oid;
    }
    pr.checks = checks;
    pr.failing = failing;

    Ok(Seen {
        pr,
        title: raw.title,
        failing_urls,
        head: raw.head_ref_oid,
        rollup_head,
        merge_state: raw.merge_state_status,
        contexts,
        base: raw.base_ref_name,
    })
}

/// The last commit's oid and its checks from one GraphQL response, `None`
/// when anything about it cannot be trusted.
fn parse_last_commit_node(json: &str) -> Option<(String, Vec<GhCheck>)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if v.get("errors").is_some_and(|e| !e.is_null()) {
        return None;
    }
    let commit = v.pointer("/data/repository/pullRequest/commits/nodes/0/commit")?;
    let oid = commit.get("oid")?.as_str().filter(|o| !o.is_empty())?;
    let contexts = commit.pointer("/statusCheckRollup/contexts");
    let Some(contexts) = contexts.filter(|c| !c.is_null()) else {
        // No rollup at all: the commit has no checks.
        return Some((oid.to_owned(), Vec::new()));
    };
    if contexts.pointer("/pageInfo/hasNextPage")?.as_bool()? {
        return None;
    }
    let nodes = contexts.get("nodes")?.as_array()?;
    let rollup = nodes
        .iter()
        .map(|n| serde_json::from_value::<GhCheck>(n.clone()))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some((oid.to_owned(), rollup))
}

/// The pull request's last commit and its checks, in one response. `None`
/// when the forge could not be asked.
async fn last_commit_node(repo: &Path, number: u64) -> Option<String> {
    let out = gh(
        repo,
        &[
            "api".to_owned(),
            "graphql".to_owned(),
            "-F".to_owned(),
            "owner={owner}".to_owned(),
            "-F".to_owned(),
            "repo={repo}".to_owned(),
            "-F".to_owned(),
            format!("number={number}"),
            "-f".to_owned(),
            "query=query($owner:String!,$repo:String!,$number:Int!){repository(owner:$owner,\
             name:$repo){pullRequest(number:$number){commits(last:1){nodes{commit{oid \
             statusCheckRollup{contexts(first:100){pageInfo{hasNextPage} nodes{\
             ... on CheckRun{name status conclusion detailsUrl \
             isRequired(pullRequestNumber:$number)} \
             ... on StatusContext{context state targetUrl \
             isRequired(pullRequestNumber:$number)}}}}}}}}}}"
                .to_owned(),
        ],
    )
    .await
    .ok()?;
    out.ok.then_some(out.stdout)
}

/// What a fix round did.
#[doc(hidden)]
#[derive(Debug, PartialEq)]
pub enum Fixed {
    /// The fixer committed something, and this is the head that was pushed.
    Committed {
        /// The commit now at the tip of the pushed branch.
        head: String,
    },
    /// The fixer ran and chose to change nothing.
    Declined,
    /// Machine availability prevented a result; retry this round on resume.
    Deferred,
    /// The fixer could not run, or said nothing usable.
    Failed(String),
}

/// Hand the failures and the comments to the fixer, then commit and push.
///
/// The fixer works in the winner's own worktree so its commits land on the
/// branch the pull request is built from, and it runs with `allow_write` for
/// the same reason.
#[doc(hidden)]
pub async fn fix_round(
    state: &mut RunState,
    pr: &PrState,
    round: usize,
    budget: usize,
    reason: &str,
    logs: &str,
) -> Result<Fixed> {
    let winner = state
        .winner()
        .cloned()
        .context("landing needs a winning candidate; none is recorded on this run")?;
    let roles = state
        .config
        .resolve_roles()
        .context("resolve the roster for the fix round")?;
    // Same chain as the review loop (see `crate::fixer`): the configured
    // fixers in order, otherwise the winner's own author continuing its own
    // conversation - the competition is over, so its context is pure benefit.
    let attempts = crate::fixer::attempts(state, &roles, &winner);
    let ids: Vec<String> = attempts.iter().map(|(s, _)| s.id.clone()).collect();

    let prompt = fix_prompt(state, pr, round, budget, reason, logs);
    let mut artifacts = agent::artifacts_dir(&state.dir());
    if let Some(request) = state
        .merge_repairs
        .last()
        .filter(|r| r.phase == crate::run::MergeRepairPhase::Fixing)
    {
        artifacts = artifacts.join(format!("merge-repair-{}", request.question));
    }
    let prompt =
        if !crate::build_target::isolated(&state.config) && state.config.cache_dir().is_some() {
            format!("{prompt}\n\n{}", prompt::build_cache_note("fix", true))
        } else {
            prompt
        };
    // Read before the fixer runs: it normally commits for itself, so HEAD has
    // already moved by the time it returns and a later read would see no
    // progress (run 20261004-041622-5769 stopped on a fix that had landed).
    let before = git::rev_parse(&winner.worktree, "HEAD").await?;
    // Each id at most once, forward only: the next one is asked only when the
    // call advances, and only the last attempt's result is judged below, so an
    // exhausted chain ends as a single failed fixer does.
    let mut last = None;
    for (i, (spec, seat_key)) in attempts.into_iter().enumerate() {
        if owner_requested_stop(state)? {
            return Ok(Fixed::Declined);
        }
        let mut seat = seat_of(state, &seat_key, &spec.id);
        let stem = if i == 0 {
            format!("land-{round}")
        } else {
            format!("land-{round}-{}", spec.id)
        };
        let out = agent::invoke(
            &spec,
            &mut seat,
            &Invocation {
                coordination: state.config.coordination.as_ref(),
                fetched_base: state.fetched_base.as_ref(),
                cwd: &winner.worktree,
                prompt: &prompt,
                timeout: Duration::from_secs(state.config.graph.timeout_fix),
                allow_write: true,
                sessions: state.config.graph.sessions,
                artifacts: &artifacts,
                stem: &stem,
                run: &state.id,
                node: "land",
                cache_dir: state.config.cache_dir().as_deref(),
                attachments: &[],
                writable: &[],
            },
        )
        .await;
        state.seats.insert(seat.key.clone(), seat);
        if let Some(next) = ids.get(i + 1)
            && agent::chain_advances(&out)
        {
            let (class, why) = crate::fixer::failure_of(&out);
            crate::graph::record_handover(state, "land", &seat_key, &spec.id, next, &class, &why);
            continue;
        }
        last = Some((seat_key, out));
        break;
    }
    let (seat_key, out) = last.expect("the fixer chain always has an entry");

    match out {
        Ok(o) if o.quota_exhausted() => {
            let loss = crate::run::QuotaLoss::from_report(seat_key, "land", o.quota.as_ref());
            crate::graph::block_machine_outage(state, "land", std::slice::from_ref(&loss));
            state.quota.push(loss);
            state.status = RunStatus::Blocked;
            state.save()?;
            // Keep partial edits reachable on the winner branch and leave a
            // clean tree for resume_landing_head. The resumed landing gates
            // this new commit before it can publish it; no push happens here.
            let inherited = crate::repo_lock::WaitPolicy::current();
            let wait = crate::repo_lock::WaitPolicy::new(
                Duration::from_secs(state.config.graph.timeout_resource_wait),
                move || inherited.cancelled(),
            );
            let _coordination = crate::repo_lock::SeatLease::operation_with(
                &winner.worktree,
                state.config.coordination.as_ref(),
                &wait,
            )
            .await?;
            let rescue = git::rescue_commit(
                &winner.worktree,
                &format!("magi: deferred land round {round} (uncommitted work)"),
            )
            .await?;
            state.note_withheld("land", &rescue.withheld);
            state.save()?;
            return Ok(Fixed::Deferred);
        }
        Ok(o) if !o.usable() => {
            return Ok(Fixed::Failed(format!(
                "the fixer produced nothing usable ({})",
                crate::notices::turn_status(o.exit_code, o.timed_out, o.quota_exhausted())
            )));
        }
        Ok(_) => {}
        Err(e) if e.is::<crate::repo_lock::ResourceBlocked>() => return Err(e),
        Err(e) => return Ok(Fixed::Failed(format!("{e:#}"))),
    }

    if owner_requested_stop(state)? {
        return Ok(Fixed::Declined);
    }

    // An agent that edited files but never committed would otherwise push
    // nothing and look like a refusal.
    let wait = crate::repo_lock::WaitPolicy::new(
        Duration::from_secs(state.config.graph.timeout_resource_wait),
        || false,
    );
    let coordination = crate::repo_lock::SeatLease::operation_with(
        &winner.worktree,
        state.config.coordination.as_ref(),
        &wait,
    )
    .await?;
    match git::rescue_commit(
        &winner.worktree,
        &format!("magi: land round {round} fixes (uncommitted work)"),
    )
    .await
    {
        Ok(r) => state.note_withheld("land", &r.withheld),
        Err(e)
            if state
                .merge_repairs
                .last()
                .is_some_and(|r| r.phase == crate::run::MergeRepairPhase::Fixing) =>
        {
            return Ok(Fixed::Failed(format!("saving repair commit failed: {e:#}")));
        }
        Err(_) => {}
    }
    let after = git::rev_parse(&winner.worktree, "HEAD").await?;
    drop(coordination);
    if after == before {
        return Ok(Fixed::Declined);
    }

    if owner_requested_stop(state)? {
        return Ok(Fixed::Declined);
    }
    crate::pr_head::ensure_owner(state)?;
    let remote = state.config.merge.remote.clone();
    anyhow::ensure!(
        crate::foreign_checkout::write_back(state, &after).await?,
        "foreign checkout delivery is blocked; see the run events"
    );
    let public_head = state.pr_branch().unwrap_or(&winner.branch).to_owned();
    let push = if state.pr_head.is_some() {
        let expected = state
            .pr_pushed_head
            .as_deref()
            .context("missing public head lease")?;
        git::push_as(
            &winner.worktree,
            &remote,
            &winner.branch,
            &public_head,
            expected,
        )
        .await?
    } else {
        git::push(&winner.worktree, &remote, &winner.branch).await?
    };
    if !push.ok() {
        return Ok(Fixed::Failed(format!(
            "pushing {} to {remote} failed: {}",
            public_head, push.stderr
        )));
    }
    state.event(
        "land",
        format!("round {round}: pushed a fix to {public_head}"),
    );
    state.pr_pushed_head = Some(after.clone());
    state.land_sync_checkpoint = None;
    state.save()?;
    Ok(Fixed::Committed { head: after })
}

/// Fetch or create a seat, keeping its conversation across nodes.
pub(crate) fn seat_of(state: &mut RunState, key: &str, agent: &str) -> SeatState {
    crate::fixer::seat_for(state, key, agent)
}

/// Recheck the live PR and local worktree before spending the requested fix.
/// A moved/closed PR is held, never repaired using obsolete evidence.
pub(crate) async fn repair_preflight(state: &RunState, url: &str, head: &str) -> Result<PrState> {
    let seen = observe(&state.repo, url).await?;
    let winner = state.winner().context("no winning branch to repair")?;
    if seen.pr.state != PrLifecycle::Open || seen.head != head {
        anyhow::bail!(
            "PR is closed or its head changed; review the current head before requesting repair again"
        );
    }
    if git::rev_parse(&winner.worktree, "HEAD").await? != head
        || !git::is_clean(&winner.worktree).await?
    {
        anyhow::bail!(
            "repair worktree is missing, dirty or at a different head; restore the reviewed branch and resume this run"
        );
    }
    // Always disable any forge-side reservation, including one not recorded
    // by this run. A repair request is never merge authorization.
    let view = gh(
        &state.repo,
        &[
            "pr".into(),
            "view".into(),
            url.into(),
            "--json".into(),
            "autoMergeRequest,headRefOid,state,headRefName,baseRefName,isCrossRepository".into(),
        ],
    )
    .await?;
    if !view.ok {
        bail!("cannot check auto-merge: {}", view.combined());
    }
    let live: serde_json::Value = serde_json::from_str(&view.stdout)?;
    let public = state.pr_branch().unwrap_or(&winner.branch);
    if live["state"] != "OPEN"
        || live["headRefOid"] != head
        || live["headRefName"] != public
        || live["baseRefName"] != state.base_branch
        || live["isCrossRepository"] != false
    {
        bail!("PR changed during repair preflight; review its current head explicitly");
    }
    let auto_merge = live
        .get("autoMergeRequest")
        .context("cannot read the PR auto-merge reservation; repair held")?;
    if !auto_merge.is_null() {
        let out = gh(&state.repo, &disable_automerge_argv(seen.pr.number)).await?;
        if !out.ok {
            bail!("cannot disable auto-merge; repair held: {}", out.combined());
        }
    }
    Ok(seen.pr)
}

pub(crate) fn merge_repair_reason(
    state: &RunState,
    request: &crate::run::MergeRepair,
) -> Result<String> {
    let evidence = serde_json::to_string_pretty(request)?;
    Ok(
        if state
            .instruction_revisions
            .iter()
            .any(|r| r.repair == request.question)
        {
            format!(
                "The owner revised the task instruction. Implement the current task, even when it conflicts with previous findings or requires changes not raised by checks or comments. The following evidence is historical, not a list of requirements; retain only findings still applicable to the revised task. Do not merge or approve the PR.\n\n{evidence}"
            )
        } else {
            format!(
                "The owner requested fix findings and re-review, without merging. Address the unresolved Major findings and final rejecting votes in this exact review evidence. Do not merge or approve the PR.\n\n{evidence}"
            )
        },
    )
}

/// What the fixer is told.
fn fix_prompt(
    state: &RunState,
    pr: &PrState,
    round: usize,
    budget: usize,
    reason: &str,
    logs: &str,
) -> String {
    let mut s = format!(
        "Your patch is open as a pull request and it is not landing. Land round \
         {round} of {budget}.\n\n\
         Pull request: {}\n\n\
         What is holding it: {reason}\n\n\
         # The task\n\n{}\n",
        pr.url, state.instruction
    );

    if pr.failing.is_empty() {
        s.push_str("\n# Failing checks\n\n(none)\n");
    } else {
        let _ = write!(s, "\n# Failing checks\n\n- {}\n", pr.failing.join("\n- "));
        if logs.trim().is_empty() {
            s.push_str(
                "\nNo log could be read; investigate the failure with necessary focused checks.\n",
            );
        } else {
            let _ = write!(s, "\n## Failing log tails\n\n{logs}\n");
        }
    }

    if pr.review_comments.is_empty() {
        s.push_str("\n# Review comments\n\n(none)\n");
    } else {
        s.push_str("\n# Review comments\n");
        for c in &pr.review_comments {
            let where_ = match (&c.path, c.line) {
                (Some(p), Some(l)) => format!(" ({p}:{l})"),
                (Some(p), None) => format!(" ({p})"),
                _ => String::new(),
            };
            let _ = write!(s, "\n## {}{where_}\n\n{}\n", c.author, c.body.trim());
        }
    }

    let revision_repair = state.merge_repairs.last().is_some_and(|repair| {
        repair.phase == crate::run::MergeRepairPhase::Fixing
            && state
                .instruction_revisions
                .iter()
                .any(|r| r.repair == repair.question)
    });
    s.push_str(
        "\n# Rules\n\n\
         1. Fix the cause, never the symptom. Do not delete, skip, or weaken a \
            failing test; do not silence a lint with an allow attribute; do not \
            stretch a timeout to hide a race. If the check is right, the code is \
            wrong.\n",
    );
    if revision_repair {
        s.push_str("2. Implement the revised task. Old findings, checks, and comments are historical evidence; address them only where applicable to the current task. Avoid unrelated changes.\n");
    } else {
        s.push_str(
            "2. Change nothing the checks and the comments did not raise. A \
            drive-by refactor turns a one-line fix into a pull request that \
            needs reviewing again.\n",
        );
    }
    s.push_str(
        "\
         3. If a comment is wrong, say so with a checkable argument and change \
            nothing for it. A declined comment with a reason is a correct \
            outcome; a change made to appease a reviewer is not.\n\
         4. Commit in this worktree. magi pushes to the pull request's branch \
            for you; do not push, merge, or close anything yourself.\n\
         5. Never name yourself, your vendor, or your model, anywhere.\n\n\
         # Output\n\n\
         Say what you changed and why, and what you declined and why.",
    );

    let language = &state.config.graph.language;
    if !(language.trim().is_empty() || language.eq_ignore_ascii_case("en")) {
        let _ = write!(s, "\n\nWrite all prose in {language}.");
    }
    // After the language line, so the exception is the last word on it.
    s.push_str(&crate::prompt::github_rule(
        language,
        &state.config.graph.github_language,
    ));
    if let Some(overlay) = state.config.prompts.overlay("fix") {
        let _ = write!(s, "\n\n{overlay}");
    }
    s.push('\n');
    s.push_str(crate::prompt::child_run_ownership());
    s
}

/// Failing log tails, the way the operator collects them by hand:
/// `gh run view --log-failed`.
async fn failing_logs(repo: &Path, failing: &[(String, String)]) -> String {
    let mut out = String::new();
    for (name, url) in failing.iter().take(MAX_LOGS) {
        let args = match (job_of(url), run_of(url)) {
            (Some(job), _) => vec![
                "run".to_owned(),
                "view".to_owned(),
                "--log-failed".to_owned(),
                "--job".to_owned(),
                job,
            ],
            (None, Some(run)) => vec![
                "run".to_owned(),
                "view".to_owned(),
                run,
                "--log-failed".to_owned(),
            ],
            // Not a GitHub Actions check - an external status has no log here.
            (None, None) => continue,
        };
        let (ok, body) = match gh(repo, &args).await {
            Ok(v) => (v.ok, v.combined()),
            Err(e) => (false, format!("{e:#}")),
        };
        if !ok && body.trim().is_empty() {
            continue;
        }
        let _ = write!(out, "### {name}\n\n```\n{}\n```\n\n", tail(&body, LOG_TAIL));
    }
    out
}

/// Job id out of a check's `detailsUrl`
/// (`https://github.com/o/r/actions/runs/<run>/job/<job>`).
fn job_of(details_url: &str) -> Option<String> {
    let after = details_url.split("/job/").nth(1)?;
    let id: String = after.chars().take_while(char::is_ascii_digit).collect();
    (!id.is_empty()).then_some(id)
}

/// Workflow run id out of a check's `detailsUrl`.
pub(crate) fn run_of(details_url: &str) -> Option<String> {
    let after = details_url.split("/actions/runs/").nth(1)?;
    let id: String = after.chars().take_while(char::is_ascii_digit).collect();
    (!id.is_empty()).then_some(id)
}

/// The comment `stop` posts. Fixed English, whatever `[graph] language` says:
/// it lands on GitHub, not in front of the operator. Pure so a test can hold
/// it to that.
fn stop_comment(run_id: &str, why: &str) -> String {
    format!(
        "{MARKER}\nmagi stopped landing this pull request: {why}\n\n\
         The branch is untouched and the run is `{run_id}`. Nothing was merged."
    )
}

/// Leave the pull request open, say why on it, and mark the run blocked.
///
/// The comment is what makes an unattended stop actionable: the operator wakes
/// up to a pull request that explains itself rather than to a silent queue.
async fn stop(state: &mut RunState, repo: &Path, pr: &PrState, why: &str) -> Result<()> {
    let body = stop_comment(&state.id, why);
    let (_, mut body) = crate::github_text::prepare(state, "", &body);
    if !body.contains(MARKER) {
        body = format!("{MARKER}\n{body}");
    }
    let posted = gh(
        repo,
        &[
            "pr".to_owned(),
            "comment".to_owned(),
            pr.number.to_string(),
            "--body".to_owned(),
            body,
        ],
    )
    .await;
    match posted {
        Ok(out) if out.ok => {}
        Ok(out) => tracing::warn!("could not comment on {}: {}", pr.url, out.combined()),
        Err(e) => tracing::warn!("could not comment on {}: {e:#}", pr.url),
    }
    state.status = RunStatus::Blocked;
    state.merge = Some(MergeOutcome {
        mode: MergeMode::Pr,
        ok: false,
        detail: why.to_owned(),
        empty: false,
    });
    state.event("land", format!("stopped: {why}"));
    state.save()?;
    Ok(())
}

/// Output of a `gh` subprocess, keeping machine-readable `stdout` separate from
/// diagnostic `stderr`.
///
/// Newer `gh` releases (for example `gh` 2.105.0) can emit advisory hints on
/// `stderr` even when a read-only `--json` or API command succeeds with exit
/// status 0. Appending `stderr` onto `stdout` before deserialization breaks
/// strict JSON parsing (for example `trailing characters at line 2 column 1`).
///
/// Output contract:
/// - **Successful structured reads** (`--json`, REST `gh api`, GraphQL, etc.):
///   check [`Self::ok`], then pass [`Self::stdout`] straight to a strict parser.
///   Never fall back to [`Self::stderr`] when `stdout` is empty, and never strip
///   specific hint text or heuristically extract JSON substrings.
/// - **Failed invocations (`!ok`)**: use [`Self::combined`] so both `stdout`
///   and `stderr` diagnostics stay actionable (for example `404` detection and
///   refused-merge details).
/// - **Human-facing or mutating commands** (`pr merge`, `pr close`, `pr edit`,
///   `pr comment`, `run rerun`, `run view --log-failed`): use
///   [`Self::combined`] for failure diagnostics or human-readable output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GhOutput {
    /// Whether `gh` exited with status 0.
    pub(crate) ok: bool,
    /// Process `stdout`, decoded lossily as UTF-8.
    pub(crate) stdout: String,
    /// Process `stderr`, decoded lossily as UTF-8.
    pub(crate) stderr: String,
}

impl GhOutput {
    /// Build from a completed subprocess output and log non-empty `stderr`
    /// emitted on exit status 0 at debug level without logging command
    /// arguments.
    pub(crate) fn from_output(output: std::process::Output) -> Self {
        let parsed = Self {
            ok: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        };
        if parsed.ok && !parsed.stderr.trim().is_empty() {
            tracing::debug!(
                stderr = parsed.stderr.trim(),
                "gh exited successfully with stderr diagnostics"
            );
        }
        parsed
    }

    /// Combined trimmed `stdout` and `stderr` for failure diagnostics and
    /// human-facing commands.
    pub(crate) fn combined(&self) -> String {
        let out = self.stdout.trim();
        let err = self.stderr.trim();
        match (out.is_empty(), err.is_empty()) {
            (true, true) => String::new(),
            (false, true) => out.to_owned(),
            (true, false) => err.to_owned(),
            (false, false) => format!("{out}\n{err}"),
        }
    }
}

/// Run `gh` in `cwd`, returning exit status with separated `stdout` and
/// `stderr` in [`GhOutput`].
///
/// Structured callers must check [`GhOutput::ok`] and parse [`GhOutput::stdout`]
/// strictly without substituting [`GhOutput::stderr`]. Failed invocations and
/// human-facing or mutating commands should use [`GhOutput::combined`] so both
/// streams remain available as diagnostics.
///
/// `GH_REPO` is stripped from the child's environment: every call site here
/// passes an explicit `cwd` (or a full pull request URL) meaning to operate
/// on *that* checkout's own remote, and `gh` prefers `GH_REPO` over the
/// checkout it is sitting in when no `--repo` flag is given. Left unset, a
/// `GH_REPO` the operator happens to have exported for an unrelated script
/// would silently redirect [`repo_slug`] (and every other cwd-scoped call
/// below) to a different repository than the one actually on disk - which
/// for the same-repo guard in [`correct_manual_merge`] would mean the check
/// could be made to agree with whatever repository a forged `--merged` URL
/// claims, defeating it entirely.
pub(crate) async fn gh(cwd: &Path, args: &[String]) -> Result<GhOutput> {
    gh_with(Path::new("gh"), cwd, args).await
}

pub(crate) async fn gh_with(program: &Path, cwd: &Path, args: &[String]) -> Result<GhOutput> {
    let out = tokio::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_remove("GH_REPO")
        .quiet()
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .with_context(|| format!("spawn gh {}", args.join(" ")))?;
    Ok(GhOutput::from_output(out))
}

/// Verdict of one entry in the status rollup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Pass,
    Fail,
    Pending,
    Unknown,
}

impl Verdict {
    /// Short operator-facing check result.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Pass => "passed",
            Self::Fail => "failed",
            Self::Pending => "pending",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    #[serde(default)]
    url: String,
    #[serde(default)]
    number: u64,
    #[serde(default)]
    state: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    status_check_rollup: Vec<GhCheck>,
    /// GitHub's own verdict on whether the pull request can be merged.
    ///
    /// Worth asking for because it is the only place the *required* check set
    /// is applied: the rollup lists every check equally, so a repository that
    /// deliberately does not require `coverage` still looks red here. See
    /// [`Blocking`].
    #[serde(default)]
    merge_state_status: String,
    /// The commit the pull request currently points at. Compared with the
    /// commit a fix round pushed, it is how the loop knows the forge has moved
    /// on and the rollup belongs to the new head.
    #[serde(default)]
    head_ref_oid: String,
    #[serde(default)]
    base_ref_name: String,
    #[serde(default)]
    reviews: Vec<GhReview>,
    #[serde(default)]
    comments: Vec<GhComment>,
}

/// One rollup entry. `gh` mixes two GraphQL types in this array: a `CheckRun`
/// has `name`/`status`/`conclusion`, while a `StatusContext` - the old commit
/// status API, which is how CodeRabbit reports - has `context`/`state` and no
/// conclusion at all.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhCheck {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    details_url: Option<String>,
    #[serde(default)]
    target_url: Option<String>,
    /// Whether the base branch requires this check. Only the GraphQL node
    /// carries it; `None` is "not read", never "not required".
    #[serde(default)]
    is_required: Option<bool>,
}

impl GhCheck {
    /// Name to show a human and hand to the fixer.
    fn label(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.context.clone())
            .unwrap_or_else(|| "(unnamed check)".to_owned())
    }

    /// Where this check's logs live, when it has any.
    fn url(&self) -> Option<&str> {
        self.details_url
            .as_deref()
            .or(self.target_url.as_deref())
            .filter(|u| !u.is_empty())
    }

    /// Did it pass?
    ///
    /// `SKIPPED` and `NEUTRAL` count as passed: the Claude review workflow
    /// skips release and bot pull requests by design, and a skip that blocked
    /// landing would block exactly the pull requests that need no review.
    /// `CANCELLED` counts as failed - a cancelled check did not pass, and
    /// merging over one is merging over a check that never ran.
    fn verdict(&self) -> Verdict {
        if let Some(status) = self.status.as_deref() {
            if !status.eq_ignore_ascii_case("COMPLETED") {
                return Verdict::Pending;
            }
        }
        let outcome = self
            .conclusion
            .as_deref()
            .or(self.state.as_deref())
            .unwrap_or("");
        match outcome.to_ascii_uppercase().as_str() {
            "SUCCESS" | "SKIPPED" | "NEUTRAL" => Verdict::Pass,
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "STARTUP_FAILURE"
            | "ACTION_REQUIRED" => Verdict::Fail,
            "PENDING" | "EXPECTED" | "QUEUED" | "IN_PROGRESS" | "WAITING" | "REQUESTED" => {
                Verdict::Pending
            }
            _ => Verdict::Unknown,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GhAuthor {
    #[serde(default)]
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhReview {
    #[serde(default)]
    author: GhAuthor,
    #[serde(default)]
    body: String,
}

#[derive(Debug, Deserialize)]
struct GhComment {
    #[serde(default)]
    author: GhAuthor,
    #[serde(default)]
    body: String,
}

#[derive(Debug, Deserialize)]
struct GhUser {
    #[serde(default)]
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhInline {
    #[serde(default)]
    user: GhUser,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u64>,
    #[serde(default)]
    body: String,
}

impl Default for GhAuthor {
    fn default() -> Self {
        Self {
            login: "(unknown)".to_owned(),
        }
    }
}

impl Default for GhUser {
    fn default() -> Self {
        Self {
            login: "(unknown)".to_owned(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::run::{Candidate, ReviewRecord, ReviewRound, Tally};

    fn head_json(head: &str, base: &str, state: &str, cross: bool) -> String {
        format!(
            r#"{{"headRefName":"{head}","headRefOid":"aaa","baseRefName":"{base}","state":"{state}","isCrossRepository":{cross}}}"#
        )
    }

    #[test]
    fn a_pull_request_is_closed_only_when_its_head_is_exactly_the_runs_branch() {
        let ok = head_json("magi/27b2/A", "main", "OPEN", false);
        assert_eq!(
            closable(&ok, "magi/27b2/A", "main", &["aaa".to_owned()]),
            Ok(())
        );
        for (json, why) in [
            (head_json("magi/27b2/B", "main", "OPEN", false), "head"),
            (head_json("magi/27b2/A-2", "main", "OPEN", false), "head"),
            (head_json("magi/27b2/A", "main", "OPEN", true), "fork"),
            (head_json("magi/27b2/A", "dev", "OPEN", false), "targets"),
            (head_json("magi/27b2/A", "main", "MERGED", false), "already"),
            (head_json("magi/27b2/A", "main", "CLOSED", false), "already"),
        ] {
            let err = closable(&json, "magi/27b2/A", "main", &["aaa".to_owned()])
                .unwrap_err()
                .why;
            assert!(err.contains(why), "{json}: {err}");
        }
        // A head that moved on past what was verified is left alone.
        let moved = head_json("magi/27b2/A", "main", "OPEN", false);
        let err = closable(&moved, "magi/27b2/A", "main", &["bbb".to_owned()]).unwrap_err();
        assert!(err.retry && err.why.contains("not a commit"), "{err:?}");
        assert!(
            !closable(
                &head_json("x", "main", "OPEN", false),
                "magi/27b2/A",
                "main",
                &[]
            )
            .unwrap_err()
            .retry
        );
        assert!(is_forge_url("https://github.com/o/r.git"));
        assert!(is_forge_url("git@github.com:o/r.git"));
        assert!(!is_forge_url("/tmp/origin.git"));
        assert!(!is_forge_url("C:\\work\\origin.git"));
        assert!(!is_forge_url("file:///tmp/origin.git"));
        assert!(forge_unavailable(
            "gh pr list failed: none of the git remotes configured for this repository point to a known GitHub host."
        ));
        assert!(!forge_unavailable(
            "gh pr list failed: error connecting to api.github.com"
        ));
        assert!(closable("not json", "magi/27b2/A", "main", &[]).is_err());
        // A record that does not say whether it is a fork is not trusted.
        assert!(
            closable(
                r#"{"headRefName":"b","headRefOid":"aaa","baseRefName":"main","state":"OPEN"}"#,
                "b",
                "main",
                &["aaa".to_owned()]
            )
            .is_err()
        );
    }

    #[test]
    fn the_close_comment_names_the_commit_on_the_base() {
        let e = crate::already::Evidence {
            proof: crate::already::Proof::PatchId,
            tip: "1234567890".to_owned(),
            commits: vec!["0e368de0000".to_owned()],
        };
        let c = superseded_comment("main", &e);
        assert!(c.contains("0e368de") && c.contains("`main`"), "{c}");
    }

    /// Real `gh pr view` output for the open pull request #10 (Renovate's apm bump), trimmed to four checks and its one comment. Every check passed or was skipped by the review workflow, and the only comment is CodeRabbit's trigger notice.
    const GREEN_OPEN: &str = r####"{
  "url": "https://github.com/yukimemi/magi/pull/10",
  "number": 10,
  "state": "OPEN",
  "mergeStateStatus": "CLEAN",
  "statusCheckRollup": [
    {
      "__typename": "CheckRun",
      "conclusion": "SKIPPED",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33356278334/job/99378963755",
      "name": "review",
      "status": "COMPLETED",
      "workflowName": "claude-review"
    },
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33356278338/job/99378963144",
      "name": "check (ubuntu-latest)",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33356278338/job/99378963095",
      "name": "rustfmt",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "StatusContext",
      "context": "CodeRabbit",
      "state": "SUCCESS",
      "targetUrl": ""
    }
  ],
  "reviews": [],
  "comments": [
    {
      "author": {
        "login": "coderabbitai"
      },
      "authorAssociation": "NONE",
      "body": "<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: skip review by coderabbit.ai -->\n\n> [!IMPORTANT]\n> - [ ] <!-- {\"checkboxId\":\"e9bb8d72-00e8-4f67-9cb2-caf3b22574fe\"} --> 🔍 Trigger review\n> \n> This repository does not receive automatic reviews because it has fewer than 10 stars.\n> \n> <details>\n> <summary>⚙️ Run configuration</summary>\n> \n> **Configuration used**: defaults\n> \n> **Review profile**: CHILL\n> \n> **Plan**: Pro Plus\n> \n> **Run ID**: `78e70bf3-c5a0-4269-a96c-2afb2dba7eff`\n> \n> </details>\n\n<!-- end of auto-generated comment: skip review by coderabbit.ai -->\n\n<!-- tips_start -->\n\n---\n\nThanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=yukimemi/magi&utm_content=10)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.\n\n<details>\n<summary>❤️ Share</summary>\n\n- [X](https://twitter.com/intent/tweet?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%2"
    }
  ]
}"####;

    /// Real output for the open pull request #9 (the daily kata-apply), whose `editorconfig` check failed while everything else passed.
    const RED_OPEN: &str = r####"{
  "url": "https://github.com/yukimemi/magi/pull/9",
  "number": 9,
  "state": "OPEN",
  "mergeStateStatus": "UNSTABLE",
  "statusCheckRollup": [
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33587406996/job/100114323744",
      "name": "check (ubuntu-latest)",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33587406996/job/100114323811",
      "name": "rustfmt",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "CheckRun",
      "conclusion": "FAILURE",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33587406996/job/100114323572",
      "name": "editorconfig",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "StatusContext",
      "context": "CodeRabbit",
      "state": "SUCCESS",
      "targetUrl": ""
    }
  ],
  "reviews": [],
  "comments": [
    {
      "author": {
        "login": "coderabbitai"
      },
      "authorAssociation": "NONE",
      "body": "<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: skip review by coderabbit.ai -->\n\n> [!IMPORTANT]\n> - [ ] <!-- {\"checkboxId\":\"e9bb8d72-00e8-4f67-9cb2-caf3b22574fe\"} --> 🔍 Trigger review\n> \n> This repository does not receive automatic reviews because it has fewer than 10 stars.\n> \n> <details>\n> <summary>⚙️ Run configuration</summary>\n> \n> **Configuration used**: defaults\n> \n> **Review profile**: CHILL\n> \n> **Plan**: Team\n> \n> **Run ID**: `91e0dc24-6040-4c3d-92c6-f7d2b542523d`\n> \n> </details>\n\n<!-- end of auto-generated comment: skip review by coderabbit.ai -->\n\n<!-- tips_start -->\n\n---\n\nThanks for using [CodeRabbit](https://coderab"
    }
  ]
}"####;

    /// Pull request #9's real payload with its `editorconfig` check rewound to the `IN_PROGRESS` / `conclusion: null` pair `gh` reports while a job is still in flight.
    const PENDING_OPEN: &str = r####"{
  "url": "https://github.com/yukimemi/magi/pull/9",
  "number": 9,
  "state": "OPEN",
  "statusCheckRollup": [
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33587406996/job/100114323744",
      "name": "check (ubuntu-latest)",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33587406996/job/100114323811",
      "name": "rustfmt",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "CheckRun",
      "conclusion": null,
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33587406996/job/100114323572",
      "name": "editorconfig",
      "status": "IN_PROGRESS",
      "workflowName": "CI"
    },
    {
      "__typename": "StatusContext",
      "context": "CodeRabbit",
      "state": "SUCCESS",
      "targetUrl": ""
    }
  ],
  "reviews": [],
  "comments": []
}"####;

    /// Real output for pull request #16 after it was merged - the shape landing sees when a person merged underneath it.
    const MERGED: &str = r####"{
  "url": "https://github.com/yukimemi/magi/pull/16",
  "number": 16,
  "state": "MERGED",
  "statusCheckRollup": [
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33636587933/job/100268878095",
      "name": "check (ubuntu-latest)",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33636587918/job/100268876427",
      "name": "review",
      "status": "COMPLETED",
      "workflowName": "claude-review"
    }
  ],
  "reviews": [],
  "comments": []
}"####;

    /// Pull request #12's real payload - a green pull request carrying CodeRabbit's walkthrough and a Claude review that found a real bug - rewound to the `OPEN` state it was in when that review was posted.
    const REVIEWED_OPEN: &str = r####"{
  "url": "https://github.com/yukimemi/magi/pull/12",
  "number": 12,
  "state": "OPEN",
  "statusCheckRollup": [
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33571212506/job/100065355258",
      "name": "check (ubuntu-latest)",
      "status": "COMPLETED",
      "workflowName": "CI"
    },
    {
      "__typename": "CheckRun",
      "conclusion": "SUCCESS",
      "detailsUrl": "https://github.com/yukimemi/magi/actions/runs/33571212566/job/100065355810",
      "name": "review",
      "status": "COMPLETED",
      "workflowName": "claude-review"
    }
  ],
  "reviews": [
    {
      "author": {
        "login": "claude"
      },
      "state": "COMMENTED",
      "body": ""
    }
  ],
  "comments": [
    {
      "author": {
        "login": "coderabbitai"
      },
      "authorAssociation": "NONE",
      "body": "<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: skip review by coderabbit.ai -->\n\n> [!IMPORTANT]\n> - [ ] <!-- {\"checkboxId\":\"e9bb8d72-00e8-4f67-9cb2-caf3b22574fe\"} --> 🔍 Trigger review\n> \n> This repository does not receive automatic reviews because it has fewer than 10 stars.\n> \n> <details>\n> <summary>⚙️ Run configuration</summary>\n> \n> **Configuration used**: defaults\n> \n> **Review profile**: CHILL\n> \n> **Plan**: Team\n> \n> **Run ID**: `72058bf3-b7df-41d9-8e4d-a06a31be4a26`\n> \n> </details>\n\n<!-- end of auto-generated comment: skip review by coderabbit.ai -->\n\n<!-- tips_start -->\n\n---\n\nThanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=yukimemi/magi&utm_content=12)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.\n\n<details>\n<summa"
    },
    {
      "author": {
        "login": "claude"
      },
      "authorAssociation": "NONE",
      "body": "**Claude finished @yukimemi's task in 3m 52s** —— [View job](https://github.com/yukimemi/magi/actions/runs/33571212566)\n\n---\n### Review: `magi review <branch>` — cheap-half-only graph\n\nRead through `src/graph.rs`, `src/main.rs`, `src/prompt.rs`, and the new/edited tests, and traced the claimed degeneration (`prep` short-circuits on a non-empty candidate list, `implement` skips because `commits != 0`, `judge`/`vote` skip on `viable().len() == 1`, `tally` skips because it's pre-set, `fold_losers` has no losers) against the actual code — it holds up. CI (`cargo make check`) is green on this PR.\n\n**Correctness**\n\n- One real bug, flagged inline on `src/graph.rs:1255`: the fixer-agent fallback (`self.roles.implementers[winner.index].clone()`) is unreachable in the normal graph (a real candidate's `winner.agent` always resolves via `config.agent(...)`), but a review-only run's `winner.agent` is always the `\"(existing branch)\"` sentinel, so this fallback now runs on *every* review-only fix that has no dedicated `[roles] fixer`. `graph.candidates` has no lower-bound validation, so a `magi.toml` tuned for review-only use (`candidates = 0`, plausible given this PR's own cost rationale) would panic with an out-of-bounds index the first time a"
    }
  ]
}"####;

    /// Real `gh api repos/{owner}/{repo}/pulls/12/comments` output: one inline finding with its file and line.
    const INLINE: &str = r####"[
  {
    "user": {
      "login": "claude[bot]"
    },
    "path": "src/graph.rs",
    "line": 231,
    "body": "Minor edge case: unlike `implement()` (which sets `c.empty = commits == 0 || patch.trim().is_empty()`, `src/graph.rs:472`), the seeded review-only candidate always sets `empty: false` once `commits > 0` is confirmed, without checking whether the diff itself is actually empty (e.g. a commit immediately followed by a revert nets zero file changes). Such a branch would pass `Runner::review`'s validation and proceed into a review round with an empty patch, where `implement()`'s equivalent path would"
  }
]"####;

    /// CodeRabbit's real trigger notice: a checkbox, a `<details>` block, and its own "skip review" marker.
    const CODERABBIT_TRIGGER: &str = r####"<!-- This is an auto-generated comment: summarize by coderabbit.ai -->
<!-- This is an auto-generated comment: skip review by coderabbit.ai -->

> [!IMPORTANT]
> - [ ] <!-- {"checkboxId":"e9bb8d72-00e8-4f67-9cb2-caf3b22574fe"} --> 🔍 Trigger review
> 
> This repository does not receive automatic reviews because it has fewer than 10 stars.
> 
> <details>
> <summary>⚙️ Run configuration</summary>
> 
> **Configuration used**: defaults
> 
> **Review profile**: CHILL
> 
> **Plan**: Team
> 
> **Run ID**: `c1e2a68f-87fc-4b35-9ec4-e75c7854966a`
> 
> </details>

<!-- end of auto-generated comment: skip review by coderabbit.ai -->

<!-- tips_start -->

---

Thanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=yukimemi/magi&utm_content=16)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.

<details>
<summary>❤️ Share</summary>

- [X](https://twitter.com/intent/tweet?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20off"####;

    /// The Claude review job's real comment while it is still working: a heading and a task list, and nothing that asks for a change.
    const CLAUDE_CHECKLIST: &str = r####"**Claude finished @yukimemi's task in 4m 14s** —— [View job](https://github.com/yukimemi/magi/actions/runs/33636587918)

---
### Reviewing PR #16

- [x] Read AGENTS.md conventions
- [x] Review `src/daemon.rs` changes
- [x] Review `src/main.rs` changes (new `doctor` reporting)
- [x] Review `src/web.rs` changes (reuse of unreadable-run count)
- [x] Check test coverage for new behavior
- [x] Run verification commands (blocked — see note)
- [x] Post findings"####;

    /// The same job's real comment on pull request #12 once it had something to say.
    const CLAUDE_FINDING: &str = r####"**Claude finished @yukimemi's task in 3m 52s** —— [View job](https://github.com/yukimemi/magi/actions/runs/33571212566)

---
### Review: `magi review <branch>` — cheap-half-only graph

Read through `src/graph.rs`, `src/main.rs`, `src/prompt.rs`, and the new/edited tests, and traced the claimed degeneration (`prep` short-circuits on a non-empty candidate list, `implement` skips because `commits != 0`, `judge`/`vote` skip on `viable().len() == 1`, `tally` skips because it's pre-set, `fold_losers` has no losers) against the actual code — it holds up. CI (`cargo make check`) is green on this PR.

**Correctness**

- One real bug, flagged inline on `src/graph.rs:1255`: the fixer-agent fallback (`self.roles.implementers[winner.index].clone()`) is unreachable in the normal graph (a real candidate's `winner.agent` always resolves via `config.agent(...)`), but a review-only run's `winner.agent` is always the `"(existing branch)"` sentinel, so this fallback now runs on *every* review-only fix that has no dedicated `[roles] fixer`. `graph.candidates` has no lower-bound validation, so a `magi.toml` tuned for review-only use (`candidates = 0`, plausible given this PR's own cost rationale) would panic with an out-of-bounds index the first time a"####;

    fn pr(checks: Checks, failing: &[&str], comments: usize) -> PrState {
        PrState {
            url: "https://github.com/yukimemi/magi/pull/16".to_owned(),
            number: 16,
            state: PrLifecycle::Open,
            checks,
            // These tests are about red-means-fix, so a red here is one the
            // forge gates on. Without saying so they would assert the new
            // "merge past a check nobody requires" path by accident.
            blocking: if matches!(checks, Checks::Red) {
                Blocking::Yes
            } else {
                Blocking::No
            },
            failing: failing.iter().map(|s| (*s).to_owned()).collect(),
            review_comments: (0..comments)
                .map(|i| ReviewComment {
                    author: "coderabbitai".to_owned(),
                    path: Some("src/graph.rs".to_owned()),
                    line: Some(231),
                    body: format!("finding {i}"),
                })
                .collect(),
        }
    }

    #[test]
    fn expected_ci_is_exactly_decide_and_absent_ci_never_waits_for_checks() {
        use CiExpectation::{Absent, Expected};
        for checks in [Checks::Pending, Checks::Unknown, Checks::Green, Checks::Red] {
            let p = pr(checks, &["x"], 0);
            for waited in [Duration::ZERO, CHECKS_GRACE] {
                assert_eq!(
                    decide_with(&p, 0, 4, waited, Expected),
                    decide(&p, 0, 4, waited)
                );
            }
        }
        // Nothing will ever report: no wait, no give-up, no fix round.
        for checks in [Checks::Pending, Checks::Unknown, Checks::Red] {
            let p = pr(checks, &["x"], 0);
            assert_eq!(decide_with(&p, 0, 4, Duration::ZERO, Absent), Step::Merge);
            assert_eq!(decide_with(&p, 4, 4, CHECKS_GRACE, Absent), Step::Merge);
        }
        // Third-party statuses never change the review decision, even at budget.
        for comments in [0, 1] {
            for round in [0, 4] {
                let absent = decide_with(
                    &pr(Checks::Unknown, &[], comments),
                    round,
                    4,
                    CHECKS_GRACE,
                    Absent,
                );
                for checks in [Checks::Green, Checks::Red, Checks::Pending] {
                    assert_eq!(
                        decide_with(
                            &pr(checks, &["third-party"], comments),
                            round,
                            4,
                            Duration::ZERO,
                            Absent
                        ),
                        absent
                    );
                }
                if comments != 0 {
                    assert!(matches!(absent, Step::Fix { .. } | Step::GiveUp { .. }));
                    assert_eq!(matches!(absent, Step::GiveUp { .. }), round == 4);
                }
            }
        }
        let empty = pr(Checks::Unknown, &[], 0);
        for waited in [Duration::ZERO, CHECKS_GRACE + POLL] {
            assert_eq!(decide_with(&empty, 0, 4, waited, Absent), Step::Merge);
        }
        assert_eq!(
            decide_with(&empty, 0, 4, Duration::ZERO, Expected),
            Step::Wait
        );
        assert_eq!(
            decide_with(&empty, 0, 4, CHECKS_GRACE, Expected),
            Step::GiveUp { reason: "no check status is readable on the pull request after 3 minute(s); refusing to merge on a guess".to_owned() }
        );
        // A conflict is not a check: it still wants the rebase.
        let mut p = pr(Checks::Unknown, &[], 0);
        p.blocking = Blocking::Conflict;
        assert_eq!(decide_with(&p, 0, 4, Duration::ZERO, Absent), Step::Rebase);
        // And a pull request that left our hands is still done.
        p.state = PrLifecycle::Merged;
        assert_eq!(
            decide_with(&p, 0, 4, Duration::ZERO, Absent),
            Step::Done { merged: true }
        );
    }

    #[test]
    fn a_green_pull_request_with_nothing_outstanding_parses_as_ready_to_merge() {
        let state = parse_pr(GREEN_OPEN).expect("green fixture parses");
        assert_eq!(state.number, 10);
        assert_eq!(state.state, PrLifecycle::Open);
        assert_eq!(state.checks, Checks::Green);
        assert!(state.failing.is_empty());
        assert!(
            state.review_comments.is_empty(),
            "the only comment is CodeRabbit's trigger notice: {:?}",
            state.review_comments
        );
        assert_eq!(decide(&state, 0, 4, Duration::ZERO), Step::Merge);
    }

    #[test]
    fn a_failing_check_parses_as_red_and_is_named() {
        let state = parse_pr(RED_OPEN).expect("red fixture parses");
        assert_eq!(state.checks, Checks::Red);
        assert_eq!(state.failing, vec!["editorconfig".to_owned()]);
        // The captured payload says `UNSTABLE` - mergeable, with a check
        // nobody requires red - which is exactly the shape that had to be
        // merged by hand. Asserted separately, in
        // `a_red_check_nobody_requires_does_not_buy_a_fix_round`. What this
        // test is about is that a red check is *named*, so the reason a fixer
        // is handed says which one; so it asks the blocking question here.
        let mut blocking = state.clone();
        blocking.blocking = Blocking::Yes;
        match decide(&blocking, 0, 4, Duration::ZERO) {
            Step::Fix { reason } => {
                assert!(reason.contains("editorconfig"), "reason: {reason}");
                assert!(reason.contains("failing"), "reason: {reason}");
            }
            other => panic!("expected a fix round, got {other:?}"),
        }
    }

    #[test]
    fn a_check_still_running_parses_as_pending_and_is_waited_for() {
        let state = parse_pr(PENDING_OPEN).expect("pending fixture parses");
        assert_eq!(state.checks, Checks::Pending);
        assert_eq!(decide(&state, 0, 4, Duration::ZERO), Step::Wait);
    }

    #[test]
    fn a_pull_request_merged_underneath_us_is_done_rather_than_a_failure() {
        let state = parse_pr(MERGED).expect("merged fixture parses");
        assert_eq!(state.state, PrLifecycle::Merged);
        assert_eq!(
            decide(&state, 0, 4, Duration::ZERO),
            Step::Done { merged: true }
        );
    }

    #[test]
    fn a_review_that_found_something_is_outstanding_and_holds_the_merge() {
        let state = parse_pr(REVIEWED_OPEN).expect("reviewed fixture parses");
        assert_eq!(state.checks, Checks::Green);
        let authors: Vec<&str> = state
            .review_comments
            .iter()
            .map(|c| c.author.as_str())
            .collect();
        assert_eq!(
            authors,
            vec!["claude"],
            "CodeRabbit's walkthrough is machinery; Claude's review is a finding"
        );
        match decide(&state, 0, 4, Duration::ZERO) {
            Step::Fix { reason } => assert!(reason.contains("unresolved"), "reason: {reason}"),
            other => panic!("expected a fix round, got {other:?}"),
        }
    }

    #[test]
    fn inline_review_comments_keep_their_file_and_line() {
        let comments = parse_inline_comments(INLINE).expect("inline fixture parses");
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].author, "claude[bot]");
        assert_eq!(comments[0].path.as_deref(), Some("src/graph.rs"));
        assert_eq!(comments[0].line, Some(231));
        assert!(comments[0].body.contains("empty"), "{}", comments[0].body);
    }

    #[test]
    fn a_status_only_bot_comment_does_not_trigger_a_fix_round() {
        assert!(
            is_noise(CODERABBIT_TRIGGER),
            "CodeRabbit's trigger notice declares itself not a review"
        );
        assert!(
            is_noise(CLAUDE_CHECKLIST),
            "a progress checklist asks for nothing"
        );
        assert!(
            !is_noise(CLAUDE_FINDING),
            "a review that names a bug is input, not noise"
        );

        let mut clean = pr(Checks::Green, &[], 0);
        clean.review_comments.push(ReviewComment {
            author: "coderabbitai".to_owned(),
            path: None,
            line: None,
            body: CODERABBIT_TRIGGER.to_owned(),
        });
        clean.review_comments.retain(|c| !is_noise(&c.body));
        assert_eq!(decide(&clean, 0, 4, Duration::ZERO), Step::Merge);

        let mut found = pr(Checks::Green, &[], 0);
        found.review_comments.push(ReviewComment {
            author: "claude".to_owned(),
            path: None,
            line: None,
            body: CLAUDE_FINDING.to_owned(),
        });
        found.review_comments.retain(|c| !is_noise(&c.body));
        assert!(matches!(
            decide(&found, 0, 4, Duration::ZERO),
            Step::Fix { .. }
        ));
    }

    #[test]
    fn the_policy_table_holds_for_every_combination_that_matters() {
        let cases: Vec<(&str, PrState, usize, usize, Duration, Step)> = vec![
            (
                "pending checks are waited for, even on the last round",
                pr(Checks::Pending, &[], 0),
                4,
                4,
                Duration::ZERO,
                Step::Wait,
            ),
            (
                "red checks are fixed",
                pr(Checks::Red, &["editorconfig"], 0),
                0,
                4,
                Duration::ZERO,
                Step::Fix {
                    reason: "1 check(s) failing: editorconfig".to_owned(),
                },
            ),
            (
                "green with comments is fixed, not merged",
                pr(Checks::Green, &[], 2),
                1,
                4,
                Duration::ZERO,
                Step::Fix {
                    reason: "checks are green but 2 review comment(s) are unresolved: coderabbitai"
                        .to_owned(),
                },
            ),
            (
                "green and clean merges",
                pr(Checks::Green, &[], 0),
                3,
                4,
                Duration::ZERO,
                Step::Merge,
            ),
            (
                "an unreadable rollup is waited on while the grace lasts",
                pr(Checks::Unknown, &[], 0),
                0,
                4,
                Duration::ZERO,
                Step::Wait,
            ),
            (
                "an unreadable rollup is never merged once the grace is spent",
                pr(Checks::Unknown, &[], 0),
                0,
                4,
                CHECKS_GRACE,
                Step::GiveUp {
                    reason: "no check status is readable on the pull request after 3 minute(s); \
                             refusing to merge on a guess"
                        .to_owned(),
                },
            ),
        ];
        for (what, state, round, budget, waited, want) in cases {
            assert_eq!(decide(&state, round, budget, waited), want, "{what}");
        }
    }

    #[test]
    fn the_forge_verdict_survives_the_round_trip_from_gh() {
        // Read off `gh pr view --json ...,mergeStateStatus`, because a field
        // requested but never parsed is the kind of thing that looks wired up
        // and answers `Unsaid` forever.
        let green = parse_pr(GREEN_OPEN).expect("parse");
        assert_eq!(green.blocking, Blocking::No);
        let red = parse_pr(RED_OPEN).expect("parse");
        assert_eq!(
            red.blocking,
            Blocking::No,
            "`UNSTABLE` is mergeable: the red check is one nobody requires"
        );
        assert_eq!(red.checks, Checks::Red, "and it is still reported as red");
        // A payload from an older `gh` has no such field at all.
        let quiet =
            parse_pr(&GREEN_OPEN.replace("\"mergeStateStatus\": \"CLEAN\",", "")).expect("parse");
        assert_eq!(quiet.blocking, Blocking::Unsaid);
    }

    #[test]
    fn a_red_check_nobody_requires_does_not_buy_a_fix_round() {
        // Pull request 37's only red check was `editorconfig`, failing
        // because the action could not fetch its own binary after
        // editorconfig-checker v4 renamed its release assets. The repository
        // does not require it. magi answered by asking a fixer to repair a
        // change that was fine, and the pull request had to be merged by hand.
        let mut nonblocking = pr(Checks::Red, &["editorconfig", "coverage"], 0);
        nonblocking.blocking = Blocking::No;
        assert_eq!(
            decide(&nonblocking, 0, 4, Duration::ZERO),
            Step::Merge,
            "the forge says nothing is in the way, so nothing is"
        );

        // The same red, gated on: that is a fix round, as before.
        let mut blocking = pr(Checks::Red, &["test (ubuntu-latest)"], 0);
        blocking.blocking = Blocking::Yes;
        assert!(matches!(
            decide(&blocking, 0, 4, Duration::ZERO),
            Step::Fix { .. }
        ));

        // A review comment still outranks green-enough: a non-required red
        // must not become a way to merge past an unanswered reviewer.
        let mut commented = pr(Checks::Red, &["coverage"], 1);
        commented.blocking = Blocking::No;
        assert!(matches!(
            decide(&commented, 0, 4, Duration::ZERO),
            Step::Fix { .. }
        ));

        // And silence from the forge is not consent.
        let mut unsaid = pr(Checks::Red, &["coverage"], 0);
        unsaid.blocking = Blocking::Unsaid;
        assert_eq!(decide(&unsaid, 0, 4, Duration::ZERO), Step::Wait);
        assert!(matches!(
            decide(&unsaid, 0, 4, CHECKS_GRACE),
            Step::Fix { .. }
        ));
    }

    #[test]
    fn a_red_merge_is_announced_with_every_failing_check_and_a_green_one_is_not() {
        let mut red = pr(Checks::Red, &["test (windows-latest)", "coverage"], 0);
        red.blocking = Blocking::No;
        assert_eq!(
            decide(&red, 0, 4, Duration::ZERO),
            Step::Merge,
            "announcing must not change the decision"
        );
        let said = red_merge_summary("yukimemi/magi", &red).expect("red merge is announced");
        assert!(said.contains("yukimemi/magi"), "{said}");
        assert!(said.contains("#16"), "{said}");
        assert!(
            said.contains("https://github.com/yukimemi/magi/pull/16"),
            "{said}"
        );
        assert!(
            said.contains("test (windows-latest)") && said.contains("coverage"),
            "{said}"
        );

        // `failing` can be left over on a green observation; only `checks` counts.
        let green = pr(Checks::Green, &["stale"], 0);
        assert_eq!(red_merge_summary("yukimemi/magi", &green), None);
    }

    #[test]
    fn red_merge_notices_omit_empty_check_details() {
        for checks in [vec![], vec!["", "  "]] {
            let red = pr(Checks::Red, &checks, 0);
            let summary = red_merge_summary("owner/repo", &red).unwrap();
            let notice = crate::notices::merged_red("run-1", &summary);
            assert_eq!(
                notice.message,
                format!("Merged owner/repo PR #16 with red checks ({})", red.url)
            );
            assert_eq!(notice.severity, crate::notices::Severity::Warn);
        }
        let red = pr(Checks::Red, &["", " test ", " "], 0);
        let summary = red_merge_summary("owner/repo", &red).unwrap();
        assert!(summary.contains("with red checks: test ("), "{summary}");
    }

    #[test]
    fn the_repo_label_comes_from_the_pull_request_url() {
        let p = Path::new("/tmp/checkout");
        assert_eq!(
            repo_label(p, "https://github.com/yukimemi/magi/pull/16"),
            "yukimemi/magi"
        );
        assert_eq!(repo_label(p, "not a url"), "checkout");
    }

    #[test]
    fn a_branch_the_base_moved_under_is_rebased_not_fixed() {
        // Pull requests 35 and 37 were both rebased by hand: a competition
        // that runs for two hours against a repository merging pull requests
        // all day conflicts on the way in, and that is arithmetic rather
        // than a defect in the change.
        let mut conflicted = pr(Checks::Green, &[], 0);
        conflicted.blocking = Blocking::Conflict;
        assert_eq!(decide(&conflicted, 0, 4, Duration::ZERO), Step::Rebase);

        // Decided before the checks, and even with the rounds spent: every
        // check on a branch that cannot land is an answer about a state that
        // cannot land, and a conflict is not the change's fault.
        let mut red = pr(Checks::Red, &["test (ubuntu-latest)"], 2);
        red.blocking = Blocking::Conflict;
        assert_eq!(decide(&red, 4, 4, Duration::ZERO), Step::Rebase);

        // The lifecycle still wins over everything, conflict included.
        let mut merged = pr(Checks::Red, &[], 0);
        merged.blocking = Blocking::Conflict;
        merged.state = PrLifecycle::Merged;
        assert_eq!(
            decide(&merged, 0, 4, Duration::ZERO),
            Step::Done { merged: true }
        );
    }

    #[test]
    fn the_forge_verdict_is_read_off_merge_state_status() {
        // The spellings that mean "mergeable". `UNSTABLE` is the one that
        // matters: mergeable, with a non-required check red or still running.
        for ok in ["CLEAN", "UNSTABLE", "unstable", "HAS_HOOKS"] {
            assert_eq!(Blocking::of(ok), Blocking::No, "{ok}");
            assert!(!Blocking::of(ok).stops_a_merge(), "{ok}");
        }
        assert_eq!(Blocking::of("DIRTY"), Blocking::Conflict);
        assert_eq!(Blocking::of("BLOCKED"), Blocking::Yes);
        assert_eq!(Blocking::of("BEHIND"), Blocking::Behind);
        // An older `gh`, or a token without the scope, says nothing - and
        // refusing to guess is the rule everywhere else in this module.
        for quiet in ["", "UNKNOWN"] {
            assert_eq!(Blocking::of(quiet), Blocking::Unsaid);
            assert!(Blocking::of(quiet).stops_a_merge());
        }
    }

    #[test]
    fn a_merge_command_that_failed_after_merging_is_still_a_merge() {
        let argv = merge_argv(28, "fix: retry uploads on transient network errors");
        // The exact stderr from run ec12, in a jj-colocated repository.
        let jj = "could not determine current branch: failed to run git: not on any branch";

        let landed = merged_after_all(&argv, jj, Some(PrLifecycle::Merged))
            .expect("the forge says merged, so it merged");
        assert!(landed.ok);
        assert!(
            landed.detail.contains("but the pull request is merged"),
            "the record must not read as a clean success: {}",
            landed.detail
        );
        assert!(
            landed.detail.contains("not on any branch"),
            "and it must keep what the command actually said: {}",
            landed.detail
        );

        // A pull request still open means the merge really failed.
        assert!(merged_after_all(&argv, jj, Some(PrLifecycle::Open)).is_none());
        assert!(merged_after_all(&argv, jj, Some(PrLifecycle::Closed)).is_none());
        // And an unreadable answer is not evidence of success.
        assert!(merged_after_all(&argv, jj, None).is_none());
    }

    #[test]
    fn a_pull_request_closed_underneath_us_is_done_and_not_merged() {
        let mut state = pr(Checks::Red, &["editorconfig"], 3);
        state.state = PrLifecycle::Closed;
        assert_eq!(
            decide(&state, 0, 4, Duration::ZERO),
            Step::Done { merged: false },
            "a human closing the pull request ends the loop, whatever CI says"
        );
    }

    #[test]
    fn the_last_round_gives_up_with_a_reason_naming_what_is_still_failing() {
        let red = decide(
            &pr(Checks::Red, &["editorconfig", "test (macos)"], 0),
            4,
            4,
            Duration::ZERO,
        );
        match red {
            Step::GiveUp { reason } => {
                assert!(reason.contains("editorconfig"), "reason: {reason}");
                assert!(reason.contains("test (macos)"), "reason: {reason}");
                assert!(reason.contains("4 fix round(s)"), "reason: {reason}");
            }
            other => panic!("expected a give-up, got {other:?}"),
        }

        let commented = decide(&pr(Checks::Green, &[], 1), 2, 2, Duration::ZERO);
        match commented {
            Step::GiveUp { reason } => {
                assert!(reason.contains("unresolved"), "reason: {reason}");
                assert!(reason.contains("2 fix round(s)"), "reason: {reason}");
            }
            other => panic!("expected a give-up, got {other:?}"),
        }
    }

    #[test]
    fn the_merge_command_squashes_deletes_the_branch_and_sets_its_own_subject() {
        let candidate_commit = "magi: candidate A (uncommitted work)";
        let subject = merge_subject(candidate_commit, "add retries to the uploader");
        let argv = merge_argv(16, &subject);

        assert!(argv.contains(&"--squash".to_owned()));
        assert!(argv.contains(&"--delete-branch".to_owned()));
        assert!(argv.contains(&"--subject".to_owned()));
        assert_eq!(
            argv.last().map(String::as_str),
            Some("add retries to the uploader"),
            "the subject must not be the candidate commit message"
        );
        assert_ne!(subject, candidate_commit);
    }

    #[test]
    fn a_real_pull_request_title_is_used_as_the_squash_subject_verbatim() {
        assert_eq!(
            merge_subject("feat: a queue, an unattended loop, and a phone UI", "task"),
            "feat: a queue, an unattended loop, and a phone UI"
        );
        assert_eq!(
            merge_subject("", "# port the retry logic\n\ndetails"),
            "port the retry logic",
            "an empty title falls back to the task's first line, heading marks stripped"
        );
    }

    #[test]
    fn a_failing_checks_details_url_yields_the_job_to_read_logs_from() {
        let url = "https://github.com/yukimemi/magi/actions/runs/33587406996/job/100114323572";
        assert_eq!(job_of(url).as_deref(), Some("100114323572"));
        assert_eq!(run_of(url).as_deref(), Some("33587406996"));
        assert_eq!(job_of("https://coderabbit.ai/status"), None);
        assert_eq!(run_of(""), None);
    }

    #[test]
    fn magis_own_stop_comment_is_never_read_back_as_a_finding() {
        let mut out = Vec::new();
        push_if_outstanding(
            &mut out,
            ReviewComment {
                author: "yukimemi".to_owned(),
                path: None,
                line: None,
                body: format!("{MARKER}\nmagi stopped landing this pull request: 1 check failing"),
            },
        );
        assert!(out.is_empty());
    }

    /// A run with no tally, so [`RunState::winner`] is `None` and the panel
    /// falls back to the repository - which keeps these tests free of a
    /// worktree, a `git` invocation and a network.
    fn run_state() -> RunState {
        let mut state = RunState::new(
            std::path::PathBuf::from("/repo/magi"),
            "main".to_owned(),
            "abcdef1234".to_owned(),
            "add retries to the uploader".to_owned(),
            crate::config::Config::default(),
        );
        // These fixtures test execution flow, independent of host disk capacity.
        state.config.disk.min_free_bytes = 0;
        // Tests run in parallel against one persistent home and the ids
        // `RunState::new` draws from the clock can repeat, so two tests would
        // share a run's questions. The home also outlives the process, so the
        // counter alone would reuse an earlier run's ids.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos() % 1_000_000);
        state.id = format!(
            "20261004-{nanos:06}-{:04x}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        state
    }

    fn green_pr() -> PrState {
        PrState {
            url: "https://github.com/yukimemi/magi/pull/42".to_owned(),
            number: 42,
            state: PrLifecycle::Open,
            checks: Checks::Green,
            // The forge sees nothing in the way unless a test says otherwise.
            blocking: Blocking::No,
            failing: Vec::new(),
            review_comments: vec![ReviewComment {
                author: "coderabbitai".to_owned(),
                path: Some("src/land.rs".to_owned()),
                line: Some(212),
                body: "this branch never checks the exit code".to_owned(),
            }],
        }
    }

    #[test]
    fn land_fixer_defers_review_and_verification_without_a_cache() {
        let state = run_state();
        let p = fix_prompt(&state, &green_pr(), 1, 2, "red", "");
        assert!(p.contains(crate::prompt::child_run_ownership()), "{p}");
        assert!(p.contains("Commit in this worktree"), "{p}");
    }

    #[test]
    fn github_facing_land_text_is_english_whatever_the_language() {
        let mut state = run_state();
        state.config.graph.language = "ja".to_owned();
        let comment = stop_comment(&state.id, "checks are still red");
        assert!(crate::github_text::check("", &comment).is_empty());
        assert!(comment.is_ascii(), "{comment}");
        assert!(comment.starts_with(MARKER));

        let p = fix_prompt(&state, &green_pr(), 1, 2, "red", "");
        let ja_at = p.find("Write all prose in ja").unwrap();
        let rule_at = p.find(crate::prompt::GITHUB_ENGLISH_HEADING).unwrap();
        assert!(ja_at < rule_at, "{p}");
        assert!(p.contains("stays in Japanese"), "{p}");

        state.config.graph.language = "en".to_owned();
        let p = fix_prompt(&state, &green_pr(), 1, 2, "red", "");
        assert!(p.contains(crate::prompt::GITHUB_ENGLISH_HEADING), "{p}");
        assert!(!p.contains("does not apply"), "{p}");
    }

    const NUMSTAT: &str = "12\t3\tsrc/land.rs\n40\t1\tsrc/web.rs\n-\t-\tassets/logo.png";

    fn panel() -> String {
        approval_panel(
            &run_state(),
            &green_pr(),
            NUMSTAT,
            "diff --git a/src/land.rs b/src/land.rs\n@@ -1,2 +1,2 @@\n-old line\n+new line\n context",
            &[
                "land: ask before merging".to_owned(),
                "land: colour the diff".to_owned(),
            ],
            "feat: merge approval from the phone",
        )
    }

    #[test]
    fn the_approval_panel_carries_the_whole_case_for_the_merge() {
        let html = panel();
        for needle in [
            "42",
            "main",
            "src/land.rs",
            "src/web.rs",
            "assets/logo.png",
            "feat: merge approval from the phone",
            "land: ask before merging",
            "land: colour the diff",
            "coderabbitai",
            "this branch never checks the exit code",
            "green",
        ] {
            assert!(html.contains(needle), "the panel must state `{needle}`");
        }
    }

    async fn landing_git_fixture() -> (tempfile::TempDir, RunState, String) {
        crate::run::pin_test_home();
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let remote = tmp.path().join("remote.git");
        std::fs::create_dir(&repo).unwrap();
        git::git(tmp.path(), &["init", "--bare", remote.to_str().unwrap()])
            .await
            .unwrap();
        git::git(&repo, &["init", "-b", "main"]).await.unwrap();
        git::git(&repo, &["config", "user.name", "Test"])
            .await
            .unwrap();
        git::git(&repo, &["config", "user.email", "test@example.test"])
            .await
            .unwrap();
        std::fs::write(repo.join("base"), "base").unwrap();
        git::git(&repo, &["add", "."]).await.unwrap();
        git::git(&repo, &["commit", "-m", "base"]).await.unwrap();
        git::git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await
        .unwrap();
        git::git(&repo, &["push", "origin", "main"]).await.unwrap();
        git::git(&repo, &["checkout", "-b", "winner"])
            .await
            .unwrap();
        std::fs::write(repo.join("change"), "change").unwrap();
        git::git(&repo, &["add", "."]).await.unwrap();
        git::git(&repo, &["commit", "-m", "change"]).await.unwrap();
        let head = git::rev_parse(&repo, "HEAD").await.unwrap();
        git::git(&repo, &["push", "origin", "HEAD:refs/heads/task-head"])
            .await
            .unwrap();
        let mut state = run_state();
        state.repo = repo.clone();
        state.base_commit = git::rev_parse(&repo, "origin/main").await.unwrap();
        state.config.graph.land = true;
        state.config.graph.land_approval = true;
        state.pr_head = Some("task-head".into());
        state.pr_pushed_head = Some(head.clone());
        state.candidates = vec![winning_candidate("change")];
        state.candidates[0].worktree = repo;
        state.candidates[0].branch = "winner".into();
        state.tally = Some(uncontested_tally());
        state.gate_ran = true;
        state.gate_head = Some(head.clone());
        state.land_sync_pending = true;
        state.save().unwrap();
        (tmp, state, head)
    }

    async fn resume_observed_head(state: &mut RunState, head: &str) -> Result<String> {
        let forge = Scripted::new(vec![seen(head, Checks::Green, "CLEAN", false)], vec![]);
        resume_landing_head(state, head, &green_pr().url, &forge, None).await
    }

    async fn advance_landing_base(state: &RunState) {
        git::git(&state.repo, &["checkout", "main"]).await.unwrap();
        std::fs::write(state.repo.join("advance"), "advance").unwrap();
        git::git(&state.repo, &["add", "."]).await.unwrap();
        git::git(&state.repo, &["commit", "-m", "advance base"])
            .await
            .unwrap();
        git::git(&state.repo, &["push", "origin", "main"])
            .await
            .unwrap();
        git::git(&state.repo, &["checkout", "winner"])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn rebase_preparation_failure_preserves_landing_budget_and_resumes() {
        let (_tmp, mut state, head) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        let scratch = state.dir().join("rebase");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("obstruction"), "keep").unwrap();
        let attempts = state.land_sync_attempts;
        let error = rebase_landing_worktree(&mut state, "origin/main")
            .await
            .unwrap_err();
        assert!(error.is::<crate::repo_lock::ResourceBlocked>(), "{error:#}");
        assert_eq!(state.land_sync_attempts, attempts);
        assert!(state.land_sync_target.is_none());
        assert!(state.rebase_fixes.is_empty());
        assert!(
            state
                .base_sync
                .as_ref()
                .is_none_or(|sync| sync.conflict.is_none())
        );
        let block = state.resource_block.as_ref().unwrap();
        assert_eq!(block.kind, crate::rebase::SEQUENCER_INFRASTRUCTURE);
        assert!(
            block.detail.contains("inspect scratch Git backlink"),
            "{}",
            block.detail
        );
        assert_eq!(
            std::fs::read_to_string(scratch.join("obstruction")).unwrap(),
            "keep"
        );
        assert_eq!(git::rev_parse(&state.repo, "winner").await.unwrap(), head);
        std::fs::remove_dir_all(&scratch).unwrap();
        state.resource_block = None;
        assert_eq!(
            rebase_landing_worktree(&mut state, "origin/main")
                .await
                .unwrap(),
            crate::rebase::Rebased::Applied
        );
        assert_eq!(state.land_sync_attempts, attempts + 1);
        assert!(git::is_ancestor(&state.repo, "origin/main", "winner").await);
        assert!(git::is_clean(&state.repo).await.unwrap());
        assert!(state.rebase_fixes.is_empty());
    }

    async fn foreign_landing_fixture() -> (tempfile::TempDir, RunState, String, std::path::PathBuf)
    {
        let (tmp, mut state, old) = landing_git_fixture().await;
        let path = tmp.path().join("foreign");
        git::worktree_add_branch(&state.repo, &path, "task-head", &old)
            .await
            .unwrap();
        state.foreign_checkout = Some(
            crate::foreign_checkout::inspect(&state.repo, "task-head", &path)
                .await
                .unwrap(),
        );
        state.config.merge.mode = crate::config::MergeMode::Pr;
        state.save().unwrap();
        (tmp, state, old, path)
    }

    #[tokio::test]
    async fn foreign_landing_sync_and_interrupted_resumes_preserve_delivery_ancestry() {
        for phase in 0..4 {
            let (_tmp, mut state, old, path) = foreign_landing_fixture().await;
            advance_landing_base(&state).await;
            state.config.verify.gate = vec!["test -f advance && test -f change".into()];
            if phase == 0 {
                // The live Step::Rebase path uses this same synchronization
                // and publication pair, without going through resume.
                assert_eq!(
                    rebase_landing_worktree(&mut state, "origin/main")
                        .await
                        .unwrap(),
                    crate::rebase::Rebased::Applied
                );
            } else {
                interrupt_landing_rebase(&mut state).await;
                let repaired_tree = git::tree_of(&state.repo, "HEAD").await.unwrap();
                if phase == 2 {
                    git::sync_to_head(&state.repo).await.unwrap();
                } else if phase == 3 {
                    // Crash after joining history, before clearing its saved
                    // start. Repeating restoration must not add another merge.
                    restore_landing_worktree(&mut state, None).await.unwrap();
                    let joined = git::rev_parse(&state.repo, "HEAD").await.unwrap();
                    state.land_rebase_from = Some(old.clone());
                    state.save().unwrap();
                    restore_landing_worktree(&mut state, None).await.unwrap();
                    assert_eq!(git::rev_parse(&state.repo, "HEAD").await.unwrap(), joined);
                }
                state.save().unwrap();
                state = RunState::load(&state.id).unwrap();
                restore_landing_worktree(&mut state, None).await.unwrap();
                assert_eq!(
                    git::tree_of(&state.repo, "HEAD").await.unwrap(),
                    repaired_tree
                );
            }
            let head = if phase == 0 {
                let forge = Scripted::new(vec![seen(&old, Checks::Green, "CLEAN", false)], vec![]);
                publish_landing_head(&mut state, &old, &green_pr().url, &forge)
                    .await
                    .unwrap()
            } else {
                resume_observed_head(&mut state, &old).await.unwrap()
            };
            assert!(git::is_ancestor(&state.repo, &old, &head).await);
            assert!(git::is_ancestor(&state.repo, "origin/main", &head).await);
            assert_eq!(git::rev_parse(&path, "HEAD").await.unwrap(), head);
            assert_eq!(
                git::remote_head(&state.repo, "origin", "task-head")
                    .await
                    .unwrap(),
                Some(head.clone())
            );
            assert_eq!(state.gate_head.as_deref(), Some(head.as_str()));
            assert_eq!(state.foreign_checkout.as_ref().unwrap().synced_head, head);
            assert!(state.gate_allows_progress());
            assert!(state.land_rebase_from.is_none());
            assert!(!state.land_sync_pending);
            assert!(git::is_clean(&path).await.unwrap());
        }
    }

    #[tokio::test]
    async fn foreign_landing_conflict_repair_can_resume_and_publish_without_losing_ancestry() {
        let (_tmp, mut state, old, path) = foreign_landing_fixture().await;
        git::git(&state.repo, &["checkout", "main"]).await.unwrap();
        std::fs::write(state.repo.join("change"), "conflicting base change").unwrap();
        git::commit_all(&state.repo, "conflicting base")
            .await
            .unwrap();
        git::git(&state.repo, &["push", "origin", "main"])
            .await
            .unwrap();
        git::git(&state.repo, &["checkout", "winner"])
            .await
            .unwrap();
        landing_gate_fixer(
            &mut state,
            "cat >/dev/null; printf resolved > change; printf '{\"addressed\":[],\"rejected\":[],\"notes\":\"resolved\"}'",
        );
        state.config.graph.gate_fix_rounds = 0;
        state.config.verify.gate = vec!["exit 1".into()];
        assert!(resume_observed_head(&mut state, &old).await.is_err());
        assert!(state.rebase_fixes.iter().any(|fix| fix.finished));
        let repaired = git::rev_parse(&state.repo, "HEAD").await.unwrap();
        assert!(git::is_ancestor(&state.repo, &old, &repaired).await);
        assert_eq!(
            std::fs::read_to_string(state.repo.join("change")).unwrap(),
            "resolved"
        );
        // A red gate must neither deliver nor publish the repaired tree.
        assert_eq!(git::rev_parse(&path, "HEAD").await.unwrap(), old);
        assert_eq!(
            git::remote_head(&state.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(old.clone())
        );
        state = RunState::load(&state.id).unwrap();
        state.config.verify.gate = vec!["grep -q resolved change".into()];
        let head = resume_observed_head(&mut state, &old).await.unwrap();
        assert_eq!(head, repaired);
        assert_eq!(git::rev_parse(&path, "HEAD").await.unwrap(), head);
        assert_eq!(
            std::fs::read_to_string(path.join("change")).unwrap(),
            "resolved"
        );
        assert_eq!(
            git::remote_head(&state.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(head.clone())
        );
        assert_eq!(state.gate_head.as_deref(), Some(head.as_str()));
        assert!(git::is_ancestor(&state.repo, "origin/main", &head).await);
        assert!(git::is_clean(&path).await.unwrap());
    }

    #[tokio::test]
    async fn landing_resume_completes_the_last_charged_sync_attempt() {
        for (scratch_started, saved_target) in [(false, true), (true, true), (true, false)] {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            git::git(&state.repo, &["checkout", "main"]).await.unwrap();
            std::fs::write(state.repo.join("change"), "conflicting base change").unwrap();
            git::commit_all(&state.repo, "conflicting base")
                .await
                .unwrap();
            git::git(&state.repo, &["push", "origin", "main"])
                .await
                .unwrap();
            git::git(&state.repo, &["checkout", "winner"])
                .await
                .unwrap();
            let target = git::rev_parse(&state.repo, "origin/main").await.unwrap();
            state.config.graph.land_rounds = 1;
            state.land_sync_attempts = 1;
            state.land_sync_target = saved_target.then(|| target.clone());
            state.land_rebase_from = Some(old.clone());
            landing_gate_fixer(
                &mut state,
                "cat >/dev/null; printf resolved > change; printf '{\"addressed\":[],\"rejected\":[],\"notes\":\"resolved\"}'",
            );
            state.config.verify.gate = vec!["grep -q resolved change".into()];
            state.save().unwrap();
            // Simulate interruption before the scratch start and at a conflict.
            if scratch_started {
                assert!(matches!(
                    git::rebase_start(&state.repo, &state.dir().join("rebase"), "winner", &target)
                        .await
                        .unwrap(),
                    git::RebaseStart::Conflicted(_)
                ));
            }
            state = RunState::load(&state.id).unwrap();
            let head = resume_observed_head(&mut state, &old).await.unwrap();
            assert_ne!(head, old);
            assert_eq!(state.land_sync_attempts, 1);
            assert!(state.land_sync_target.is_none());
            assert!(state.land_rebase_from.is_none());
            assert!(!state.land_sync_pending);
            assert_eq!(state.gate_head.as_deref(), Some(head.as_str()));
            assert!(state.gate_allows_progress());
            assert_eq!(
                git::remote_head(&state.repo, "origin", "task-head")
                    .await
                    .unwrap(),
                Some(head)
            );
            assert!(
                rebase_landing_worktree(&mut state, "origin/main")
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("budget exhausted")
            );
        }
    }

    #[tokio::test]
    async fn landing_resume_gates_rebased_sha_and_publishes_it_to_the_existing_head() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        state.config.verify.gate = vec!["test -f advance".into()];
        let head = resume_observed_head(&mut state, &old).await.unwrap();
        assert_ne!(head, old);
        assert_eq!(state.gate_head.as_deref(), Some(head.as_str()));
        assert!(state.gate_allows_progress());
        assert_eq!(
            git::remote_head(&state.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(head.clone())
        );
        assert_eq!(state.pr_pushed_head, Some(head));
        assert!(!state.land_sync_pending);
        assert!(state.config.graph.land_approval);
    }

    fn landing_gate_fixer(state: &mut RunState, script: &str) {
        state.config.disk.min_free_bytes = 0;
        state.config.graph.gate_fix_rounds = 1;
        state.config.agents = vec![crate::config::AgentSpec {
            id: "mock".into(),
            kind: crate::config::AgentKind::Command,
            model: None,
            command: vec!["sh".into(), "-c".into(), script.into()],
            extra_args: Vec::new(),
            env: Default::default(),
            prompt_delivery: None,
            max_turn_secs: None,
        }];
        state.candidates[0].agent = "mock".into();
    }

    #[tokio::test]
    async fn rebase_fixer_invocation_cap_survives_fallback_and_reload() {
        let (tmp, mut state, original) = landing_git_fixture().await;
        git::git(&state.repo, &["checkout", "main"]).await.unwrap();
        std::fs::write(state.repo.join("change"), "conflicting base change").unwrap();
        git::commit_all(&state.repo, "conflicting base")
            .await
            .unwrap();
        let target = git::rev_parse(&state.repo, "HEAD").await.unwrap();
        git::git(&state.repo, &["checkout", "winner"])
            .await
            .unwrap();
        let scratch = state.dir().join("rebase");
        let counter = tmp.path().join("calls");
        landing_gate_fixer(
            &mut state,
            "echo \"$REBASE_AGENT\" >> \"$REBASE_COUNTER\"; exit 1",
        );
        let template = state.config.agents[0].clone();
        let ids = ["mock", "fallback1", "fallback2", "fallback3"].map(str::to_owned);
        state.config.agents = ids
            .iter()
            .map(|id| {
                let mut spec = template.clone();
                spec.id.clone_from(id);
                spec.env.insert("REBASE_AGENT".into(), id.clone());
                spec.env
                    .insert("REBASE_COUNTER".into(), git::path_arg(&counter));
                spec
            })
            .collect();
        state.config.roles.fixer = Some(crate::config::AgentChoice::Chain(ids.to_vec()));
        state.config.graph.review_rounds = 3;
        state.config.verify.build_cache = crate::config::BuildCache::Isolated;
        state.config.graph.timeout_resource_wait = 0;
        let started = git::rebase_start(&state.repo, &scratch, "winner", &target)
            .await
            .unwrap();
        assert!(matches!(started, git::RebaseStart::Conflicted(_)));
        let home = crate::run::home();
        let cache = crate::build_target::resolve(&home, &scratch).unwrap();
        let owner = crate::cache::Owner::here("other-run", "e2e", "e2e", &scratch, &original);
        let crate::cache::AcquireOutcome::Acquired(lease) =
            crate::cache::try_acquire(&home, &cache, &owner).unwrap()
        else {
            panic!("test target was already leased");
        };
        let error = crate::rebase::rebase_with_fixer(&mut state, &scratch, "winner", &target)
            .await
            .unwrap_err();
        assert!(error.is::<crate::agent::IsolatedSeatWait>(), "{error:#}");
        assert!(!counter.exists());
        assert_eq!(git::unmerged_paths(&scratch).await.unwrap(), ["change"]);
        drop(lease);
        state = RunState::load(&state.id).unwrap();
        for _ in 0..2 {
            let crate::rebase::Rebased::Stopped(why) =
                crate::rebase::rebase_with_fixer(&mut state, &scratch, "winner", &target)
                    .await
                    .unwrap()
            else {
                panic!("the unresolved conflict must stop");
            };
            assert!(why.contains("after 3 of 3 fixer round(s)"), "{why}");
            assert_eq!(
                std::fs::read_to_string(&counter)
                    .unwrap()
                    .lines()
                    .collect::<Vec<_>>(),
                ["mock", "fallback1", "fallback2"]
            );
            assert_eq!(
                git::rev_parse(&state.repo, "winner").await.unwrap(),
                original
            );
            state = RunState::load(&state.id).unwrap();
        }
    }

    #[tokio::test]
    async fn landing_resume_revalidates_an_operator_published_winner_extension() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        std::fs::write(state.repo.join("change"), "operator update").unwrap();
        git::commit_all(&state.repo, "extend winner").await.unwrap();
        let updated = git::rev_parse(&state.repo, "HEAD").await.unwrap();
        git::git(
            &state.repo,
            &["push", "origin", "HEAD:refs/heads/task-head"],
        )
        .await
        .unwrap();
        state.config.verify.gate = vec!["exit 1".into()];
        state.config.graph.gate_fix_rounds = 0;
        assert!(resume_observed_head(&mut state, &updated).await.is_err());
        assert_ne!(old, updated);
        assert_eq!(state.gate_head.as_ref(), Some(&updated));
        assert!(!state.gate_allows_progress());
        assert!(state.land_sync_pending);
        state.config.verify.gate = vec!["grep -q 'operator update' change".into()];
        let head = resume_observed_head(&mut state, &updated).await.unwrap();
        assert_eq!(head, updated);
        assert!(state.gate_allows_progress());
        assert!(!state.land_sync_pending);
        let forge = Scripted::new(vec![seen(&head, Checks::Green, "CLEAN", false)], vec![]);
        land_with(&mut state, &green_pr().url, &forge)
            .await
            .unwrap();
        assert!(state.parked);
        assert_eq!(state.land_approval.as_ref().unwrap().head, head);
        assert!(forge.argvs().is_empty());
    }

    #[tokio::test]
    async fn landing_resume_refuses_remote_only_and_divergent_operator_updates() {
        for divergent in [false, true] {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            if divergent {
                git::git(&state.repo, &["reset", "--hard", "origin/main"])
                    .await
                    .unwrap();
            }
            std::fs::write(state.repo.join("external"), "external").unwrap();
            git::commit_all(&state.repo, "external update")
                .await
                .unwrap();
            let external = git::rev_parse(&state.repo, "HEAD").await.unwrap();
            git::git(
                &state.repo,
                &["push", "--force", "origin", "HEAD:refs/heads/task-head"],
            )
            .await
            .unwrap();
            if !divergent {
                git::git(&state.repo, &["reset", "--hard", &old])
                    .await
                    .unwrap();
            }
            let error = resume_observed_head(&mut state, &external)
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("public head moved outside this run")
            );
            assert_eq!(state.pr_pushed_head.as_ref(), Some(&old));
            assert_eq!(
                git::remote_head(&state.repo, "origin", "task-head")
                    .await
                    .unwrap(),
                Some(external)
            );
        }
    }

    #[test]
    fn fixer_prompt_carries_the_adopted_instruction_not_the_obsolete_one() {
        let mut state = repair_state(true, true);
        state.reviews[0].reviews[0].findings[0].detail = "require teravars 0.7.0".into();
        state.instruction = "use teravars 0.7.0".into();
        crate::instruction_revision_control::adopt_into_run(
            &mut state,
            "cli/r",
            "instruction-cli-r",
            "use teravars 0.8.0",
            1,
            "h",
            &green_pr().url,
        );
        state.merge_repairs[0].phase = crate::run::MergeRepairPhase::Fixing;
        let reason = merge_repair_reason(&state, &state.merge_repairs[0]).unwrap();
        let prompt = fix_prompt(&state, &green_pr(), 1, 4, &reason, "");
        assert!(prompt.contains("# The task\n\nuse teravars 0.8.0"));
        assert!(prompt.contains("require teravars 0.7.0"));
        assert!(prompt.contains("evidence is historical, not a list of requirements"));
        assert!(prompt.contains("Implement the revised task"));
        assert!(!prompt.contains("Address the unresolved Major findings"));
        assert!(!prompt.contains("Change nothing the checks and the comments did not raise"));
    }

    /// A repair publication leaves a checkpoint; a forge still showing the
    /// leased head is then this run's own lagging view, and nothing else is.
    #[tokio::test]
    async fn only_a_checkpointed_self_push_counts_as_a_lagging_observation() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        let repo = state.repo.clone();
        std::fs::write(repo.join("repair"), "repair").unwrap();
        git::git(&repo, &["add", "."]).await.unwrap();
        git::git(&repo, &["commit", "-m", "repair"]).await.unwrap();
        let new = git::rev_parse(&repo, "HEAD").await.unwrap();
        git::git(&repo, &["push", "origin", "HEAD:refs/heads/task-head"])
            .await
            .unwrap();
        state.pr_pushed_head = Some(new.clone());
        // Without the pre-push checkpoint the refusal path is untouched.
        assert!(!lagging_self_publication(&state, &old).await.unwrap());
        state.pr_publication = Some(crate::run::PrPublication {
            previous: old.clone(),
            head: new.clone(),
            branch: "task-head".into(),
        });
        assert!(!lagging_self_publication(&state, &old).await.unwrap());
        state.gate_head = Some(new.clone());
        assert!(lagging_self_publication(&state, &old).await.unwrap());
        state.gate_ran = false;
        assert!(!lagging_self_publication(&state, &old).await.unwrap());
        state.gate_ran = true;
        std::fs::write(repo.join("dirty"), "unverified").unwrap();
        assert!(!lagging_self_publication(&state, &old).await.unwrap());
        std::fs::remove_file(repo.join("dirty")).unwrap();
        // The new head itself is not stale, and a third commit never is.
        assert!(!lagging_self_publication(&state, &new).await.unwrap());
        assert!(
            !lagging_self_publication(&state, &"d".repeat(40))
                .await
                .unwrap()
        );
        // The saved lease must name the checkpointed commit.
        let mut unsaved = state.clone();
        unsaved.pr_pushed_head = Some(old.clone());
        assert!(!lagging_self_publication(&unsaved, &old).await.unwrap());
        let checkpoint = unsaved.pr_publication.clone().unwrap();
        assert!(
            repair_publication_observed(&unsaved, &checkpoint)
                .await
                .unwrap()
        );
        let mut other = checkpoint.clone();
        other.previous = "other lease".into();
        assert!(!repair_publication_observed(&unsaved, &other).await.unwrap());
        unsaved.pr_publication = None;
        assert!(
            !repair_publication_observed(&unsaved, &checkpoint)
                .await
                .unwrap()
        );
        unsaved.pr_publication = Some(checkpoint.clone());
        // A remote-only update after the push is not self-publication.
        git::git(&repo, &["commit", "--allow-empty", "-m", "external"])
            .await
            .unwrap();
        git::git(
            &repo,
            &["push", "--force", "origin", "HEAD:refs/heads/task-head"],
        )
        .await
        .unwrap();
        git::git(&repo, &["reset", "--hard", &new]).await.unwrap();
        assert!(!lagging_self_publication(&state, &old).await.unwrap());
        assert!(
            !repair_publication_observed(&unsaved, &checkpoint)
                .await
                .unwrap()
        );
        // The existing refusal for a foreign head is retained.
        assert!(
            resume_observed_head(&mut state, &"d".repeat(40))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn repair_publication_lag_binds_fresh_approval() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        let new = resume_observed_head(&mut state, &old).await.unwrap();
        state.pr_publication = Some(crate::run::PrPublication {
            previous: old.clone(),
            head: new.clone(),
            branch: "task-head".into(),
        });
        state.land_sync_pending = true;
        state.save().unwrap();
        let mut state = RunState::load(&state.id).unwrap();
        let forge = Scripted::new(
            vec![
                seen(&old, Checks::Green, "CLEAN", false),
                seen(&new, Checks::Green, "CLEAN", false),
            ],
            vec![],
        );
        land_with(&mut state, &green_pr().url, &forge)
            .await
            .unwrap();
        assert!(forge.calls().contains(&"poll"));
        assert_eq!(state.land_approval.as_ref().unwrap().head, new);
        assert!(forge.argvs().is_empty());
    }

    #[tokio::test]
    async fn landing_resume_repairs_a_failed_rebased_gate_before_publication() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        landing_gate_fixer(
            &mut state,
            "cat >/dev/null; printf fixed > change; printf '{\"addressed\":[],\"rejected\":[],\"notes\":\"fixed\"}'",
        );
        state.config.verify.gate =
            vec!["grep -q fixed change || { echo 'change needs repair'; exit 1; }".into()];
        state.config.verify.e2e = vec!["test -f advance".into()];
        // First save a red gate without spending a fixer round. Resume must
        // still offer the remaining budget for this exact same failed head.
        state.config.graph.gate_fix_rounds = 0;
        assert!(resume_observed_head(&mut state, &old).await.is_err());
        assert_eq!(
            git::remote_head(&state.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(old.clone())
        );
        state.config.graph.gate_fix_rounds = 1;
        let head = resume_observed_head(&mut state, &old).await.unwrap();
        assert_eq!(state.gate_fixes.len(), 1);
        assert!(state.gate_fixes[0].committed);
        assert!(state.gate_allows_progress());
        assert_eq!(state.gate_head.as_ref(), Some(&head));
        assert_eq!(
            git::remote_head(&state.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(head.clone())
        );
        let forge = Scripted::new(vec![seen(&head, Checks::Green, "CLEAN", false)], vec![]);
        land_with(&mut state, &green_pr().url, &forge)
            .await
            .unwrap();
        assert!(state.parked);
        assert_eq!(state.land_approval.as_ref().unwrap().head, head);
        assert!(forge.argvs().is_empty());
    }

    #[tokio::test]
    async fn landing_gate_repairs_stop_at_the_saved_budget_without_publishing() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        landing_gate_fixer(
            &mut state,
            "cat >/dev/null; printf fixed > change; printf '{\"addressed\":[],\"rejected\":[],\"notes\":\"fixed\"}'",
        );
        state.config.verify.gate = vec!["echo still red; exit 1".into()];
        for _ in 0..2 {
            assert!(resume_observed_head(&mut state, &old).await.is_err());
            assert_eq!(state.gate_fixes.len(), 1);
            assert_eq!(
                git::remote_head(&state.repo, "origin", "task-head")
                    .await
                    .unwrap(),
                Some(old.clone())
            );
        }
    }

    #[tokio::test]
    async fn landing_gate_repair_cannot_publish_failed_e2e_on_repeated_resumes() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        landing_gate_fixer(
            &mut state,
            "cat >/dev/null; printf fixed > change; printf '{\"addressed\":[],\"rejected\":[],\"notes\":\"fixed\"}'",
        );
        state.config.verify.gate =
            vec!["grep -q fixed change || { echo 'change needs repair'; exit 1; }".into()];
        // The repair makes the gate green while breaking an e2e invariant.
        state.config.verify.e2e = vec!["grep -q '^change$' change".into()];
        let mut saved_comparison = None;
        for resume in 0..3 {
            assert!(resume_observed_head(&mut state, &old).await.is_err());
            state = RunState::load(&state.id).unwrap();
            let evidence = state.gate_repair_e2e.as_ref().unwrap();
            let head = git::rev_parse(&state.repo, "HEAD").await.unwrap();
            assert_eq!(evidence.head, head);
            assert!(!evidence.passed);
            assert!(evidence.outcomes.iter().any(|o| !o.ok()));
            let comparison = evidence.outcomes[0].rerun_comparison.as_ref().unwrap();
            if let Some(saved) = &saved_comparison {
                assert_eq!(comparison, saved);
            } else {
                saved_comparison = Some(comparison.clone());
            }
            assert_eq!(state.gate_fixes.len(), 1);
            assert_eq!(
                git::remote_head(&state.repo, "origin", "task-head")
                    .await
                    .unwrap(),
                Some(old.clone())
            );
            if resume > 0 {
                assert!(
                    state.gate_allows_progress(),
                    "a green gate must not bypass red e2e"
                );
            }
        }
        // A changed command is not new evidence about the already checked SHA.
        state.config.verify.e2e = vec!["grep -q fixed change".into()];
        assert!(resume_observed_head(&mut state, &old).await.is_err());
        assert_eq!(
            state.gate_repair_e2e.as_ref().unwrap().outcomes[0].rerun_comparison,
            saved_comparison
        );
    }

    #[tokio::test]
    async fn landing_resumes_recheck_pending_deferred_and_stale_repair_e2e() {
        for phase in 0..3 {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            advance_landing_base(&state).await;
            let head = resume_observed_head(&mut state, &old).await.unwrap();
            // Persist the shapes left by interruption, resource deferral,
            // and a successful check for a different (older) SHA.
            state.land_sync_pending = true;
            state.config.verify.e2e = vec!["echo e2e is red; exit 1".into()];
            state.gate_repair_e2e = Some(crate::run::GateRepairE2e::new(
                if phase == 2 {
                    old.clone()
                } else {
                    head.clone()
                },
                phase == 2,
                if phase == 1 {
                    vec![crate::run::CommandOutcome {
                        command: state.config.verify.e2e[0].clone(),
                        code: None,
                        output_tail: "verification resource unavailable".into(),
                        duration_ms: 0,
                        resource_blocked: true,
                        ..Default::default()
                    }]
                } else {
                    Vec::new()
                },
            ));
            state.save().unwrap();
            for _ in 0..2 {
                state = RunState::load(&state.id).unwrap();
                assert!(resume_observed_head(&mut state, &head).await.is_err());
                let evidence = state.gate_repair_e2e.as_ref().unwrap();
                assert_eq!(evidence.head, head);
                assert!(!evidence.passed);
                assert!(!evidence.outcomes.is_empty());
                assert_eq!(
                    git::remote_head(&state.repo, "origin", "task-head")
                        .await
                        .unwrap(),
                    Some(head.clone())
                );
                assert!(state.land_sync_pending);
            }
        }
    }

    #[tokio::test]
    async fn landing_resumes_recheck_abnormal_repair_e2e_exit() {
        for code in [None, Some(126), Some(127)] {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            advance_landing_base(&state).await;
            let head = resume_observed_head(&mut state, &old).await.unwrap();
            state.land_sync_pending = true;
            state.config.verify.e2e = vec!["true".into()];
            state.gate_repair_e2e = Some(crate::run::GateRepairE2e::new(
                head.clone(),
                false,
                vec![crate::run::CommandOutcome {
                    command: state.config.verify.e2e[0].clone(),
                    code,
                    output_tail: "verification command did not complete".into(),
                    ..Default::default()
                }],
            ));
            state.save().unwrap();
            state = RunState::load(&state.id).unwrap();
            assert_eq!(resume_observed_head(&mut state, &head).await.unwrap(), head);
            let evidence = state.gate_repair_e2e.as_ref().unwrap();
            assert_eq!(evidence.head, head);
            assert!(evidence.passed);
            assert_eq!(evidence.outcomes[0].code, Some(0));
        }
    }

    async fn interrupt_landing_rebase(state: &mut RunState) {
        state.land_rebase_from = Some(git::rev_parse(&state.repo, "HEAD").await.unwrap());
        state.save().unwrap();
        let scratch = state.dir().join("rebase");
        assert_eq!(
            crate::rebase::rebase_with_fixer(state, &scratch, "winner", "origin/main")
                .await
                .unwrap(),
            crate::rebase::Rebased::Applied
        );
        assert!(!git::is_clean(&state.repo).await.unwrap());
    }

    async fn landing_setup(state: &mut RunState) {
        git::git(
            &state.repo,
            &["config", "extensions.worktreeConfig", "true"],
        )
        .await
        .unwrap();
        state.config.worktree.setup =
            vec![toml::from_str("run = \"printf secret > .env\"").unwrap()];
        crate::worktree_setup::prepare(&state.config, &state.repo, &state.repo)
            .await
            .unwrap();
        state.config.verify.gate = vec!["test -f advance && test -f .env".into()];
    }

    #[tokio::test]
    async fn landing_restores_isolated_setup_in_a_linked_checkout() {
        let (tmp, mut state, head) = landing_git_fixture().await;
        git::git(&state.repo, &["checkout", "main"]).await.unwrap();
        git::acquire_worktree_config(&state.repo).await.unwrap();
        let winner = tmp.path().join("landing");
        git::worktree_add_existing(&state.repo, &winner, "winner", false)
            .await
            .unwrap();
        state.candidates[0].worktree = winner.clone();
        state.config.verify.build_cache = crate::config::BuildCache::Isolated;
        state.config.verify.shell = Some(vec!["sh".into(), "-c".into()]);
        state.config.disk.min_free_bytes = 0;
        state.config.worktree.setup = vec![crate::config::SetupStep {
            run: Some("touch setup-completed".into()),
            ..Default::default()
        }];
        #[cfg(unix)]
        {
            std::fs::write(state.repo.join(".git/fixture-contract"), "fixture-v1").unwrap();
            state.config.coordination = Some(crate::config::Coordination {
                contract_file: "fixture-contract".into(),
                contract_token: "fixture-v1".into(),
                lock_file: "fixture-lock".into(),
            });
        }
        state.land_rebase_from = Some(head);
        let restore = restore_landing_worktree(&mut state, None);
        // Only the registered Unix fixture can deadlock by reacquiring its
        // own operation lease. Don't time the whole Git/setup path elsewhere.
        #[cfg(unix)]
        let restore = async {
            tokio::time::timeout(Duration::from_secs(15), restore)
                .await
                .expect("landing setup must not wait for its own repository operation")
        };
        restore.await.unwrap();
        assert!(winner.join("setup-completed").is_file());
        assert!(git::is_clean(&winner).await.unwrap());
        assert!(state.land_rebase_from.is_none());
    }

    #[tokio::test]
    async fn landing_resume_restores_setup_after_both_fresh_and_interrupted_rebases() {
        for phase in 0..3 {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            advance_landing_base(&state).await;
            landing_setup(&mut state).await;
            if phase > 0 {
                interrupt_landing_rebase(&mut state).await;
                if phase == 2 {
                    // Crash after clean removed setup products, before setup.
                    git::sync_to_head(&state.repo).await.unwrap();
                    assert!(!state.repo.join(".env").exists());
                }
                state = RunState::load(&state.id).unwrap();
            }
            let head = resume_observed_head(&mut state, &old).await.unwrap();
            assert_ne!(head, old);
            assert!(state.gate_allows_progress());
            assert!(state.land_rebase_from.is_none());
            assert_eq!(
                std::fs::read_to_string(state.repo.join(".env")).unwrap(),
                "secret"
            );
            assert!(git::is_clean(&state.repo).await.unwrap());
            assert!(
                !git::git(&state.repo, &["ls-tree", "--name-only", "HEAD"])
                    .await
                    .unwrap()
                    .contains(".env")
            );
        }
    }

    #[tokio::test]
    async fn landing_restoration_protects_ignored_files_outside_setup_products() {
        let (_tmp, mut state, _) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        landing_setup(&mut state).await;
        interrupt_landing_rebase(&mut state).await;
        // Exercise unusual names without asking Windows to create an invalid
        // control-character filename. Unix also covers embedded newlines.
        let locals = [
            "local notes",
            #[cfg(unix)]
            "local\nnotes",
        ];
        let excludes = git::git(&state.repo, &["rev-parse", "--git-path", "info/exclude"])
            .await
            .unwrap();
        std::fs::write(state.repo.join(excludes), "local*\n").unwrap();
        for local in locals {
            std::fs::write(state.repo.join(local), "keep these notes").unwrap();
            assert!(
                git::git_raw(&state.repo, &["check-ignore", "--quiet", local])
                    .await
                    .unwrap()
                    .ok()
            );
        }
        restore_landing_worktree(&mut state, None).await.unwrap();
        for local in locals {
            assert_eq!(
                std::fs::read_to_string(state.repo.join(local)).unwrap(),
                "keep these notes"
            );
        }
        assert_eq!(
            std::fs::read_to_string(state.repo.join(".env")).unwrap(),
            "secret"
        );
        assert!(git::is_clean(&state.repo).await.unwrap());
        assert!(state.land_rebase_from.is_none());
    }

    #[tokio::test]
    async fn landing_restoration_rejects_ignored_paths_conflicting_with_the_new_tree() {
        for local in ["advance", "advance/notes", "new-directory"] {
            let (_tmp, mut state, _) = landing_git_fixture().await;
            advance_landing_base(&state).await;
            // Also cover a local file blocking a new tracked directory.
            git::git(&state.repo, &["checkout", "main"]).await.unwrap();
            std::fs::create_dir(state.repo.join("new-directory")).unwrap();
            std::fs::write(state.repo.join("new-directory/tracked"), "new").unwrap();
            git::git(&state.repo, &["add", "."]).await.unwrap();
            git::git(&state.repo, &["commit", "-m", "add directory"])
                .await
                .unwrap();
            git::git(&state.repo, &["push", "origin", "main"])
                .await
                .unwrap();
            git::git(&state.repo, &["checkout", "winner"])
                .await
                .unwrap();
            let excludes = git::git(&state.repo, &["rev-parse", "--git-path", "info/exclude"])
                .await
                .unwrap();
            std::fs::write(state.repo.join(excludes), "advance\nnew-directory\n").unwrap();
            let path = state.repo.join(local);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "local notes").unwrap();
            interrupt_landing_rebase(&mut state).await;
            let before = git::git(&state.repo, &["diff", "HEAD"]).await.unwrap();
            let checkpoint = state.land_rebase_from.clone();
            let error = restore_landing_worktree(&mut state, None)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("conflicting with HEAD"),
                "{error:#}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "local notes");
            assert_eq!(
                git::git(&state.repo, &["diff", "HEAD"]).await.unwrap(),
                before
            );
            assert_eq!(state.land_rebase_from, checkpoint);
        }
    }

    #[tokio::test]
    async fn landing_resume_preserves_ignored_gate_artifacts_without_setup() {
        for interrupted in [false, true] {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            assert!(state.config.worktree.setup.is_empty());
            // A gate product exists before the base moves, without setup metadata.
            let excludes = git::git(&state.repo, &["rev-parse", "--git-path", "info/exclude"])
                .await
                .unwrap();
            std::fs::write(state.repo.join(excludes), "target/\n").unwrap();
            state.config.verify.gate =
                vec!["mkdir -p target && printf artifact > target/probe".into()];
            state.gate_ran = false;
            resume_observed_head(&mut state, &old).await.unwrap();
            assert_eq!(
                std::fs::read_to_string(state.repo.join("target/probe")).unwrap(),
                "artifact"
            );
            advance_landing_base(&state).await;
            if interrupted {
                interrupt_landing_rebase(&mut state).await;
                state = RunState::load(&state.id).unwrap();
            }
            state.config.verify.gate =
                vec!["test -f advance && test \"$(cat target/probe)\" = artifact".into()];
            let head = resume_observed_head(&mut state, &old).await.unwrap();
            assert_ne!(head, old);
            assert!(state.gate_allows_progress());
            assert_eq!(state.gate_head.as_deref(), Some(head.as_str()));
            assert_eq!(
                std::fs::read_to_string(state.repo.join("target/probe")).unwrap(),
                "artifact"
            );
            assert!(state.land_rebase_from.is_none());
            assert_eq!(
                git::remote_head(&state.repo, "origin", "task-head")
                    .await
                    .unwrap(),
                Some(head.clone())
            );
            let forge = Scripted::new(vec![seen(&head, Checks::Green, "CLEAN", false)], vec![]);
            land_with(&mut state, &green_pr().url, &forge)
                .await
                .unwrap();
            assert!(state.parked);
            assert_eq!(state.land_approval.as_ref().unwrap().head, head);
            assert!(forge.argvs().is_empty());
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn landing_restoration_waits_for_external_coordination_before_changing_files() {
        use std::os::fd::AsRawFd as _;

        for interrupted in [false, true] {
            let (_tmp, mut state, _) = landing_git_fixture().await;
            advance_landing_base(&state).await;
            landing_setup(&mut state).await;
            if interrupted {
                interrupt_landing_rebase(&mut state).await;
            }
            state.config.worktree.setup =
                vec![toml::from_str("run = \"printf restored > .env\"").unwrap()];
            let common = crate::repo_lock::common_dir(&state.repo)
                .await
                .unwrap()
                .unwrap();
            std::fs::write(common.join("updater.contract"), "test-protocol-v1\n").unwrap();
            state.config.coordination = crate::config::test_coordination();
            state.config.graph.timeout_resource_wait = 0;
            let external = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(common.join("updater.lock"))
                .unwrap();
            // SAFETY: the descriptor belongs to `external` and remains open.
            let locked =
                unsafe { libc::flock(external.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(locked, 0);
            let before = git::git(&state.repo, &["diff", "HEAD"]).await.unwrap();
            let checkpoint = state.land_rebase_from.clone();
            let error = restore_landing_worktree(&mut state, None)
                .await
                .unwrap_err();
            assert!(error.is::<crate::repo_lock::ResourceBlocked>(), "{error:#}");
            assert_eq!(
                git::git(&state.repo, &["diff", "HEAD"]).await.unwrap(),
                before
            );
            assert_eq!(state.land_rebase_from, checkpoint);
            assert_eq!(
                std::fs::read_to_string(state.repo.join(".env")).unwrap(),
                "secret"
            );

            drop(external);
            state.config.graph.timeout_resource_wait = 2;
            restore_landing_worktree(&mut state, None).await.unwrap();
            assert!(git::is_clean(&state.repo).await.unwrap());
            assert!(state.land_rebase_from.is_none());
            assert_eq!(
                std::fs::read_to_string(state.repo.join(".env")).unwrap(),
                "restored"
            );
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn landing_restoration_inherits_cancellation_while_waiting_for_a_local_seat() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_tmp, mut state, _) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        landing_setup(&mut state).await;
        interrupt_landing_rebase(&mut state).await;
        let common = crate::repo_lock::common_dir(&state.repo)
            .await
            .unwrap()
            .unwrap();
        std::fs::write(common.join("updater.contract"), "test-protocol-v1\n").unwrap();
        state.config.coordination = crate::config::test_coordination();
        let holder = crate::repo_lock::SeatLease::for_checkout(
            &state.repo,
            true,
            state.config.coordination.as_ref(),
        )
        .await
        .unwrap();
        assert!(holder.is_some());
        let cancelled = Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        let wait = crate::repo_lock::WaitPolicy::new(Duration::from_secs(30), move || {
            signal.load(Ordering::SeqCst)
        });
        let before = git::git(&state.repo, &["diff", "HEAD"]).await.unwrap();
        let checkpoint = state.land_rebase_from.clone();
        let (result, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(2),
                wait.scope(restore_landing_worktree(&mut state, None)),
            ),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                cancelled.store(true, Ordering::SeqCst);
            }
        );
        let error = result
            .expect("cancellation must release the waiting driver")
            .unwrap_err();
        assert!(error.is::<crate::repo_lock::ResourceBlocked>(), "{error:#}");
        assert_eq!(
            git::git(&state.repo, &["diff", "HEAD"]).await.unwrap(),
            before
        );
        assert_eq!(state.land_rebase_from, checkpoint);
        assert_eq!(
            std::fs::read_to_string(state.repo.join(".env")).unwrap(),
            "secret"
        );
        drop(holder);
        restore_landing_worktree(&mut state, None).await.unwrap();
        assert!(state.land_rebase_from.is_none());
        assert!(git::is_clean(&state.repo).await.unwrap());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn landing_verification_inherits_cancellation_while_waiting_for_a_local_seat() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        for e2e in [false, true] {
            let (_tmp, mut state, head) = landing_git_fixture().await;
            let common = crate::repo_lock::common_dir(&state.repo)
                .await
                .unwrap()
                .unwrap();
            std::fs::write(common.join("updater.contract"), "test-protocol-v1\n").unwrap();
            state.config.coordination = crate::config::test_coordination();
            if e2e {
                state.config.verify.e2e = vec!["true".into()];
                state.gate_repair_e2e = Some(crate::run::GateRepairE2e::new(
                    head.clone(),
                    false,
                    Vec::new(),
                ));
            } else {
                state.config.verify.gate = vec!["true".into()];
                state.gate_ran = false;
            }
            let holder = crate::repo_lock::SeatLease::for_checkout(
                &state.repo,
                true,
                state.config.coordination.as_ref(),
            )
            .await
            .unwrap();
            assert!(holder.is_some());
            let cancelled = Arc::new(AtomicBool::new(false));
            let signal = cancelled.clone();
            let waiting = Arc::new(tokio::sync::Notify::new());
            let observed = waiting.clone();
            let wait = crate::repo_lock::WaitPolicy::new(Duration::from_secs(30), move || {
                observed.notify_one();
                signal.load(Ordering::SeqCst)
            });
            let forge = Scripted::new(vec![seen(&head, Checks::Green, "CLEAN", false)], vec![]);
            let url = green_pr().url;
            let result = {
                let mut publishing =
                    Box::pin(wait.scope(publish_landing_head(&mut state, &head, &url, &forge)));
                // Git and fixture I/O precede local coordination. Start the
                // cancellation deadline only once the inherited wait policy
                // is polled, rather than timing those unrelated subprocesses.
                tokio::time::timeout(Duration::from_secs(30), async {
                    tokio::select! {
                        result = &mut publishing => panic!(
                            "verification must wait behind the held seat: {result:?}"
                        ),
                        () = waiting.notified() => {}
                    }
                })
                .await
                .expect("verification must reach the inherited coordination wait");
                cancelled.store(true, Ordering::SeqCst);
                tokio::time::timeout(Duration::from_secs(2), publishing).await
            };
            let error = result
                .expect("cancellation must release the verification waiter")
                .unwrap_err();
            assert!(error.is::<crate::repo_lock::ResourceBlocked>(), "{error:#}");
            assert!(error.to_string().contains("cancelled"), "{error:#}");
            assert!(forge.argvs().is_empty());
            assert_eq!(
                git::remote_head(&state.repo, "origin", "task-head")
                    .await
                    .unwrap(),
                Some(head.clone())
            );
            drop(holder);
            // Cancellation must release its reservation so another attempt can verify.
            assert_eq!(
                publish_landing_head(&mut state, &head, &url, &forge)
                    .await
                    .unwrap(),
                head
            );
        }
    }

    #[tokio::test]
    async fn landing_resume_preserves_user_edits_after_an_interrupted_rebase() {
        for staged in [false, true] {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            advance_landing_base(&state).await;
            interrupt_landing_rebase(&mut state).await;
            std::fs::write(state.repo.join("change"), "user edit").unwrap();
            if staged {
                git::git(&state.repo, &["add", "change"]).await.unwrap();
            }
            assert!(resume_observed_head(&mut state, &old).await.is_err());
            assert_eq!(
                std::fs::read_to_string(state.repo.join("change")).unwrap(),
                "user edit"
            );
            assert_eq!(
                git::remote_head(&state.repo, "origin", "task-head")
                    .await
                    .unwrap(),
                Some(old)
            );
        }
    }

    #[tokio::test]
    async fn landing_resume_returns_to_approval_wait_and_closed_pr_skips_sync() {
        let (_tmp, mut state, head) = landing_git_fixture().await;
        let forge = Scripted::new(vec![seen(&head, Checks::Green, "CLEAN", false)], vec![]);
        let id = state.id.clone();
        let pr = land_with(&mut state, &green_pr().url, &forge)
            .await
            .unwrap();
        assert_eq!(pr.state, PrLifecycle::Open);
        assert_eq!(state.id, id);
        assert!(state.parked);
        assert_eq!(state.status, RunStatus::Landing);
        assert_eq!(state.land_approval.as_ref().unwrap().head, head);
        assert!(forge.argvs().is_empty());

        state.land_sync_pending = true;
        std::fs::write(state.repo.join("dirty"), "do not touch").unwrap();
        let mut closed = seen("foreign", Checks::Green, "CLEAN", false);
        closed.pr.state = PrLifecycle::Closed;
        let forge = Scripted::new(vec![closed], vec![]);
        assert_eq!(
            land_with(&mut state, &green_pr().url, &forge)
                .await
                .unwrap()
                .state,
            PrLifecycle::Closed
        );
        assert_eq!(
            std::fs::read_to_string(state.repo.join("dirty")).unwrap(),
            "do not touch"
        );
        assert!(forge.argvs().is_empty());
    }

    #[tokio::test]
    async fn landing_resume_does_not_publish_a_failed_rebased_gate() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        state.config.verify.gate = vec!["exit 1".into()];
        assert!(resume_observed_head(&mut state, &old).await.is_err());
        assert_ne!(state.gate_head.as_deref(), Some(old.as_str()));
        assert!(!state.gate_allows_progress());
        assert_eq!(
            git::remote_head(&state.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(old)
        );
        assert!(state.land_sync_pending);
    }

    #[tokio::test]
    async fn landing_publication_recovers_a_push_before_save_and_refuses_a_lease_conflict() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        advance_landing_base(&state).await;
        let pushed = resume_observed_head(&mut state, &old).await.unwrap();
        // Model a crash after the push but before saving its published SHA.
        state.pr_pushed_head = Some(old.clone());
        state.land_sync_pending = true;
        assert_eq!(
            resume_observed_head(&mut state, &pushed).await.unwrap(),
            pushed
        );
        // A writer races the observed PR snapshot: the explicit remote lease
        // must reject the push even though preflight saw our expected head.
        git::git(
            &state.repo,
            &["push", "--force", "origin", "main:refs/heads/task-head"],
        )
        .await
        .unwrap();
        assert!(
            publish_landing_head(
                &mut state,
                &pushed,
                &green_pr().url,
                &Scripted::new(vec![seen(&pushed, Checks::Green, "CLEAN", false)], vec![])
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("publishing gated")
        );
        assert!(
            resume_observed_head(&mut state, "foreign-head")
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn landing_publication_refuses_a_pr_closed_during_gate() {
        let (_tmp, mut state, head) = landing_git_fixture().await;
        let mut closed = seen(&head, Checks::Green, "CLEAN", false);
        closed.pr.state = PrLifecycle::Closed;
        let forge = Scripted::new(vec![closed], vec![]);
        assert!(
            publish_landing_head(&mut state, &head, &green_pr().url, &forge)
                .await
                .unwrap_err()
                .to_string()
                .contains("PR closed or merged")
        );
    }

    /// A candidate selected by the uncontested tally.
    fn winning_candidate(summary: &str) -> Candidate {
        Candidate {
            index: 0,
            label: 'A',
            agent: "opus".to_owned(),
            branch: "magi/x/A".to_owned(),
            worktree: PathBuf::from("/wt/A"),
            summary: summary.to_owned(),
            stat: String::new(),
            files: 1,
            commits: 1,
            empty: false,
            failed: None,
            verified_noop: None,
            duration_ms: 0,
            folded: false,
        }
    }

    fn uncontested_tally() -> Tally {
        Tally {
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
        }
    }

    fn review_record(reviewer: usize, agent: &str, summary: &str) -> ReviewRecord {
        ReviewRecord {
            attempts: 0,
            reviewer,
            agent: agent.to_owned(),
            summary: summary.to_owned(),
            findings: Vec::new(),
            vote: None,
            failed: None,
            duration_ms: 0,
        }
    }

    fn review_round(round: usize, reviews: Vec<ReviewRecord>) -> ReviewRound {
        let answered = reviews.len();
        ReviewRound {
            round,
            head: "abc1234".to_owned(),
            verified_head: None,
            verified_at: None,
            reviews,
            e2e: Vec::new(),
            verify_retried: false,
            e2e_deferred: false,
            e2e_defer_reason: None,
            fix: None,
            blocking: 0,
            answered,
            expected: answered,
            clean: true,
            progressed: false,
            vote_split: false,
            reconsideration: Vec::new(),
            verdict: None,
        }
    }

    #[test]
    fn the_approval_panel_states_the_task_verbatim_in_either_language() {
        let en = panel();
        assert!(en.contains("Task"), "{en}");
        assert!(en.contains("add retries to the uploader"), "{en}");

        let mut state = run_state();
        state.config.graph.language = "ja".to_owned();
        let ja = approval_panel(&state, &green_pr(), NUMSTAT, "", &[], "feat: x");
        assert!(ja.contains("タスク"), "{ja}");
        assert!(
            ja.contains("add retries to the uploader"),
            "the task itself is not translated: {ja}"
        );
    }

    #[test]
    fn the_approval_panel_omits_what_changed_and_review_verdict_with_no_data() {
        // `run_state()` has no candidates, no tally and no reviews - exactly
        // the shape a run has before anything has judged or reviewed it, and
        // the panel must not print an empty box for either.
        let html = panel();
        assert!(!html.contains("What changed"), "{html}");
        assert!(!html.contains("Review verdict"), "{html}");
    }

    #[test]
    fn the_approval_panel_omits_what_changed_when_the_winners_summary_is_empty() {
        let mut state = run_state();
        state.candidates = vec![winning_candidate("")];
        state.tally = Some(uncontested_tally());
        let html = approval_panel(&state, &green_pr(), NUMSTAT, "", &[], "feat: x");
        assert!(
            !html.contains("What changed"),
            "an empty summary must not render an empty box: {html}"
        );
    }

    #[test]
    fn the_approval_panel_shows_the_winners_own_account_in_either_language() {
        let mut state = run_state();
        state.candidates = vec![winning_candidate(
            "Added a retry loop around the uploader PUT call.",
        )];
        state.tally = Some(uncontested_tally());
        let en = approval_panel(&state, &green_pr(), NUMSTAT, "", &[], "feat: x");
        assert!(en.contains("What changed"), "{en}");
        assert!(
            en.contains("Added a retry loop around the uploader PUT call."),
            "{en}"
        );

        state.config.graph.language = "ja".to_owned();
        let ja = approval_panel(&state, &green_pr(), NUMSTAT, "", &[], "feat: x");
        assert!(ja.contains("変更内容"), "{ja}");
        assert!(
            ja.contains("Added a retry loop around the uploader PUT call."),
            "{ja}"
        );
    }

    #[test]
    fn the_approval_panel_shows_only_the_last_review_rounds_verdict() {
        let mut state = run_state();
        state.reviews = vec![
            review_round(
                1,
                vec![review_record(1, "alpha", "found a race, sent back")],
            ),
            review_round(2, vec![review_record(1, "alpha", "race is fixed, clean")]),
        ];
        let en = approval_panel(&state, &green_pr(), NUMSTAT, "", &[], "feat: x");
        assert!(en.contains("Review verdict"), "{en}");
        assert!(en.contains("race is fixed, clean"), "{en}");
        assert!(
            !en.contains("found a race, sent back"),
            "only the round that actually cleared the merge should show: {en}"
        );

        state.config.graph.language = "ja".to_owned();
        let ja = approval_panel(&state, &green_pr(), NUMSTAT, "", &[], "feat: x");
        assert!(ja.contains("レビューの結論"), "{ja}");
        assert!(ja.contains("レビュアー"), "{ja}");
        assert!(ja.contains("race is fixed, clean"), "{ja}");
    }

    /// The `incomplete_review = "warn"` policy (see
    /// `graph::Runner::review_loop`) can push a `clean` round to
    /// `state.reviews` while one seat's own record still has `failed: Some`
    /// and an empty `summary` - a seat that never answered, not one that
    /// answered with nothing to say.
    fn unanswered_review_record(reviewer: usize, agent: &str, reason: &str) -> ReviewRecord {
        ReviewRecord {
            attempts: 0,
            reviewer,
            agent: agent.to_owned(),
            summary: String::new(),
            findings: Vec::new(),
            vote: None,
            failed: Some(reason.to_owned()),
            duration_ms: 0,
        }
    }

    #[test]
    fn the_approval_panel_never_shows_an_unanswered_seat_as_a_blank_verdict() {
        let mut state = run_state();
        state.reviews = vec![review_round(
            1,
            vec![
                review_record(1, "alpha", "clean, nothing to add"),
                unanswered_review_record(2, "beta", "timed out"),
            ],
        )];
        let en = approval_panel(&state, &green_pr(), NUMSTAT, "", &[], "feat: x");
        assert!(en.contains("clean, nothing to add"), "{en}");
        assert!(
            en.contains("produced no answer: timed out"),
            "a seat that never answered must say so, not render a blank box: {en}"
        );
        assert!(
            !en.contains("<div style=\"white-space:pre-wrap;font-size:13px\"></div>"),
            "no reviewer box may be left empty: {en}"
        );

        state.config.graph.language = "ja".to_owned();
        let ja = approval_panel(&state, &green_pr(), NUMSTAT, "", &[], "feat: x");
        assert!(ja.contains("回答なし: timed out"), "{ja}");
    }

    #[test]
    fn the_approval_panel_contains_nothing_the_frames_policy_would_block() {
        let html = panel();
        assert!(!html.contains("<script"), "no script survives the csp");
        assert!(!html.contains("<form"), "form-action is 'none'");
        let pr = green_pr();
        assert_eq!(
            html.matches("http").count(),
            html.matches(pr.url.as_str()).count(),
            "the only http url in the panel is the pull request's own link"
        );
        assert!(
            html.contains("target=\"_blank\""),
            "the PR link must open in a new tab so it escapes the iframe"
        );
        assert!(
            html.contains("rel=\"noopener noreferrer\""),
            "external links opening in new tabs must carry noopener noreferrer"
        );
    }

    #[test]
    fn added_and_removed_diff_lines_are_distinguishable_without_colour() {
        let html = panel();
        assert!(
            html.contains(">+</span>"),
            "an added line carries a `+` in the gutter, not only a background"
        );
        assert!(
            html.contains(">-</span>"),
            "a removed line carries a `-` in the gutter, not only a background"
        );
        assert!(
            html.contains(">new line</span>"),
            "the marker is moved to the gutter, so the body is printed once without it"
        );
    }

    #[test]
    fn a_diff_past_the_threshold_is_cut_with_an_honest_count() {
        let total = DIFF_MAX_LINES + 100;
        let diff: String = (0..total).map(|i| format!("+line {i}\n")).collect();
        let html = approval_panel(
            &run_state(),
            &green_pr(),
            NUMSTAT,
            &diff,
            &[],
            "feat: something long",
        );
        assert!(
            html.contains(&format!("100 of {total} diff lines omitted")),
            "the note must say exactly how much was cut"
        );
        assert!(html.contains(&format!("line {}", DIFF_MAX_LINES - 1)));
        assert!(
            !html.contains(&format!("line {DIFF_MAX_LINES}")),
            "nothing past the threshold is rendered"
        );
        assert!(
            html.contains("/repo/magi"),
            "the note says where the rest is"
        );
    }

    #[test]
    fn a_path_with_html_metacharacters_is_escaped_rather_than_rendered() {
        let html = approval_panel(
            &run_state(),
            &green_pr(),
            "1\t2\tsrc/<b>&\"x\"'.rs",
            "",
            &[],
            "subject",
        );
        assert!(html.contains("src/&lt;b&gt;&amp;&quot;x&quot;&#39;.rs"));
        assert!(
            !html.contains("<b>"),
            "an agent-influenced path must never become markup"
        );
    }

    pub(crate) fn repair_state(major: bool, reject: bool) -> RunState {
        let mut state = landing_state();
        let mut rec = review_record(1, "alpha", "precise rejection reason");
        rec.vote = Some(if reject {
            crate::verdict::ReviewVote::Reject
        } else {
            crate::verdict::ReviewVote::Approve
        });
        if major {
            rec.findings = contested().findings;
        }
        let mut round = review_round(1, vec![rec]);
        round.clean = false;
        round.blocking = usize::from(major);
        state.reviews.push(round);
        state.config.graph.review_rounds = 1;
        state
    }

    #[test]
    fn approval_policy_controls_are_independent_and_keep_all_reasons() {
        for every in [false, true] {
            for contested in [false, true] {
                for major in [false, true] {
                    for reject in [false, true] {
                        let mut state = repair_state(major, reject);
                        state.config.graph.land_approval = every;
                        state.config.graph.hold_contested_merge = contested;
                        let reasons = approval_reasons(&state);
                        assert_eq!(reasons.contains(&ApprovalReason::EveryMerge), every);
                        assert_eq!(
                            reasons.contains(&ApprovalReason::OpenBlockingFindings),
                            contested && major
                        );
                        assert_eq!(
                            reasons.contains(&ApprovalReason::FinalReject),
                            contested && reject
                        );
                        assert_eq!(
                            reasons.len(),
                            usize::from(every)
                                + usize::from(contested && major)
                                + usize::from(contested && reject)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn approval_policy_and_rendering_follow_reconsideration_in_both_directions() {
        use crate::verdict::ReviewVote::{Approve, Reject};
        for (initial_reject, final_vote) in [(true, Approve), (false, Reject)] {
            let mut state = repair_state(false, initial_reject);
            state.reviews[0]
                .reconsideration
                .push(crate::run::ReviewRevoteRecord {
                    reviewer: 1,
                    agent: "alpha".into(),
                    vote: Some(final_vote),
                    reason: "changed after reading the panel <evidence>".into(),
                    failed: None,
                });
            assert_eq!(
                approval_reasons(&state).contains(&ApprovalReason::FinalReject),
                final_vote == Reject
            );
            for language in ["en", "ja"] {
                state.config.graph.language = language.into();
                let evidence = approval_evidence(&state);
                assert!(evidence.contains(&format!("→ {}", final_vote.label())));
                assert!(evidence.contains("changed after reading the panel <evidence>"));
                let html = approval_panel(&state, &green_pr(), "", "", &[], "subject");
                assert!(html.contains("changed after reading the panel &lt;evidence&gt;"));
                assert!(!html.contains("<evidence>"));
            }
            state.reviews[0].reconsideration[0].vote = None;
            state.reviews[0].reconsideration[0].failed = Some("timed out".into());
            assert_eq!(
                approval_reasons(&state).contains(&ApprovalReason::FinalReject),
                initial_reject
            );
            assert!(approval_evidence(&state).contains("timed out"));
        }
    }

    #[tokio::test]
    async fn approval_merge_paths_apply_controls_to_major_and_reject_independently() {
        for every in [false, true] {
            for contested in [false, true] {
                for (major, reject) in [(false, false), (false, true), (true, false), (true, true)]
                {
                    let mut state = repair_state(major, reject);
                    state.config.graph.land_approval = every;
                    state.config.graph.hold_contested_merge = contested;
                    let forge = Scripted::new(
                        vec![seen("abc", Checks::Green, "CLEAN", false)],
                        vec![(true, "")],
                    );
                    land_with(&mut state, URL, &forge).await.unwrap();
                    let expected = every || (contested && (major || reject));
                    assert_eq!(state.land_approval.is_some(), expected);
                    assert_eq!(forge.calls().contains(&"merge"), !expected);
                    if expected {
                        assert!(state.parked);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn reviewed_branch_hold_is_read_before_landing_decision() {
        for (base, control) in [
            (false, "land_approval"),
            (true, "land_approval"),
            (false, "hold_contested_merge"),
        ] {
            let (_tmp, mut state, _) = landing_git_fixture().await;
            state.config.graph.land_approval = base;
            state.config.graph.hold_contested_merge = false;
            state.reviewed_commits = Some(Vec::new());
            if control == "hold_contested_merge" {
                state.reviews = repair_state(false, true).reviews;
            }
            std::fs::write(
                state.repo.join("magi.toml"),
                format!("[graph]\n{control} = {}\n", !base),
            )
            .unwrap();
            git::git(&state.repo, &["add", "magi.toml"]).await.unwrap();
            git::git(&state.repo, &["commit", "-m", "approval policy"])
                .await
                .unwrap();
            let head = git::rev_parse(&state.repo, "HEAD").await.unwrap();
            state.land_sync_pending = false;
            state.pr_pushed_head = Some(head.clone());
            state.gate_head = Some(head.clone());
            let forge = Scripted::new(
                vec![seen(&head, Checks::Green, "CLEAN", false)],
                vec![(true, "")],
            );
            land_with(&mut state, URL, &forge).await.unwrap();
            assert!(
                state.land_approval.is_some(),
                "base={base}, control={control}"
            );
            assert!(!forge.calls().contains(&"merge"));
            if !base {
                let question = ask::Questions::open()
                    .get(&state.land_approval.as_ref().unwrap().question)
                    .unwrap();
                assert!(question.detail.contains(&format!(
                    "{control}=true from the reviewed branch's magi.toml"
                )));
            }
        }
    }

    #[tokio::test]
    async fn reviewed_branch_hold_asks_and_survives_removal_and_resume() {
        for file in ["magi.toml", ".magi/config.toml"] {
            for control in crate::config::OwnerHold::ALL {
                let (_tmp, mut state, _) = landing_git_fixture().await;
                state.config.graph.land_approval = false;
                state.config.graph.hold_contested_merge = false;
                state.reviewed_commits = Some(Vec::new());
                if control == crate::config::OwnerHold::HoldContestedMerge {
                    state.reviews = repair_state(false, true).reviews;
                }
                let config = state.repo.join(file);
                std::fs::create_dir_all(config.parent().unwrap()).unwrap();
                std::fs::write(
                    &config,
                    format!(
                        "[graph]\n{} = true\n[verify]\ngate = ['untrusted']\n",
                        control.key()
                    ),
                )
                .unwrap();
                git::git(&state.repo, &["add", file]).await.unwrap();
                git::git(&state.repo, &["commit", "-m", "require approval"])
                    .await
                    .unwrap();
                let head = git::rev_parse(&state.repo, "HEAD").await.unwrap();
                let gate = state.config.verify.gate.clone();
                state.observe_branch_owner_holds(&head).await;
                assert_eq!(state.config.verify.gate, gate);
                assert!(state.owner_hold(control));
                let holds = state.branch_owner_holds.clone();
                git::git(&state.repo, &["rm", file]).await.unwrap();
                git::git(&state.repo, &["commit", "-m", "remove config"])
                    .await
                    .unwrap();
                let later = git::rev_parse(&state.repo, "HEAD").await.unwrap();
                state.save().unwrap();
                state = RunState::load(&state.id).unwrap();
                state.observe_branch_owner_holds(&later).await;
                assert_eq!(state.branch_owner_holds, holds);
                assert_eq!(state.branch_owner_holds[0].head, head);
                state.land_sync_pending = false;
                state.pr_pushed_head = Some(later.clone());
                state.gate_head = Some(later.clone());
                let forge = Scripted::new(
                    vec![seen(&later, Checks::Green, "CLEAN", false)],
                    vec![(true, "")],
                );
                land_with(&mut state, URL, &forge).await.unwrap();
                assert!(!forge.calls().contains(&"merge"));
                assert!(state.parked);
                let question = ask::Questions::open()
                    .get(&state.land_approval.as_ref().unwrap().question)
                    .unwrap();
                assert!(question.detail.contains("Approval required because:"));
                assert!(question.detail.contains(&format!(
                    "{}=true from the reviewed branch's {file}",
                    control.key()
                )));
                assert_eq!(state.branch_owner_holds, holds);
                state.save().unwrap();
                let resumed = RunState::load(&state.id).unwrap();
                assert!(resumed.owner_hold(control));
                assert_eq!(resumed.branch_owner_holds, holds);
                assert_eq!(
                    resumed.land_approval.unwrap().question,
                    state.land_approval.unwrap().question
                );
            }
        }
    }

    #[tokio::test]
    async fn approval_snapshot_exposes_minor_findings_and_survives_disabled_controls() {
        let mut state = repair_state(false, true);
        state.reviews[0].clean = true;
        let mut finding = contested().findings.remove(0);
        finding.severity = crate::verdict::Severity::Minor;
        state.reviews[0].reviews[0].findings.push(finding);
        assert!(state.open_findings().is_empty());
        let mut pr = green_pr();
        pr.review_comments.clear();
        for language in ["en", "ja"] {
            state.config.graph.language = language.into();
            let html = approval_panel(&state, &pr, "", "", &[], "subject");
            assert!(html.contains("[R3-1-1] minor"));
            assert!(html.contains(if language == "ja" {
                "内部指摘の解決を意味するものではありません"
            } else {
                "This does not mean internal findings are resolved"
            }));
            assert!(
                html.find(if language == "ja" {
                    "承認が必要な理由:"
                } else {
                    "Approval required because:"
                })
                .unwrap()
                    < html.find("[R3-1-1]").unwrap()
            );
        }
        state.config.graph.language = "en".into();
        let observed = seen("abc", Checks::Green, "CLEAN", false);
        assert_eq!(
            approval_gate(&mut state, &observed.pr, "subject", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Pending
        );
        let id = state.land_approval.as_ref().unwrap().question.clone();
        let q = ask::Questions::open().get(&id).unwrap();
        assert!(q.detail.starts_with("Approval required because:"));
        assert!(q.detail.contains("final reviewer reject"));
        assert!(q.detail.contains("[R3-1-1] minor"));
        assert!(
            q.detail
                .contains("No adoption or resolution evidence recorded")
        );
        state.config.graph.land_approval = false;
        state.config.graph.hold_contested_merge = false;
        state.reviews.clear();
        assert_eq!(approval_reasons(&state), [ApprovalReason::ExistingDecision]);
        assert!(deputy_brief(&q, Some(&state)).contains("final reviewer reject"));
        assert!(deputy_brief(&q, None).contains("[R3-1-1] minor"));
        let forge = Scripted::new(vec![observed], vec![]);
        land_with(&mut state, URL, &forge).await.unwrap();
        assert!(!forge.calls().contains(&"merge"));
        assert_eq!(state.land_approval.as_ref().unwrap().question, id);
        assert_eq!(ask::Questions::open().get(&id).unwrap().detail, q.detail);
    }

    #[tokio::test]
    async fn approval_evidence_keeps_all_findings_and_bounds_unicode_prose() {
        let mut state = repair_state(false, true);
        state.config.graph.land_approval = false;
        let long_reason = format!("{}REASON_TAIL", "拒否🦀".repeat(200));
        let long_detail = format!("{}DETAIL_TAIL", "詳細🦀".repeat(200));
        let long_title = format!("{}TITLE_TAIL", "題🦀".repeat(100));
        state.reviews[0].reviews[0].summary = long_reason.clone();
        for i in 1..=10 {
            let mut finding = contested().findings.remove(0);
            finding.id = format!("R1-1-{i}");
            finding.severity = if i == 9 {
                crate::verdict::Severity::Major
            } else {
                crate::verdict::Severity::Minor
            };
            finding.title = long_title.clone();
            finding.detail = long_detail.clone();
            state.reviews[0].reviews[0].findings.push(finding);
        }
        state.reviews[0].fix = Some(crate::run::FixRecord {
            agent: "fixer".into(),
            addressed: vec!["R1-1-9".into()],
            rejected: vec![crate::verdict::Rejection {
                id: "R1-1-10".into(),
                why: long_reason.clone(),
            }],
            notes: long_detail.clone(),
            committed: false,
            failed: None,
            duration_ms: 0,
            continuation: None,
        });
        assert_eq!(
            approval_reasons(&state),
            [
                ApprovalReason::OpenBlockingFindings,
                ApprovalReason::FinalReject
            ]
        );
        let excerpt = approval_excerpt(&long_reason, 300);
        assert_eq!(excerpt.chars().count(), 300);
        assert!(excerpt.ends_with('…'));
        let boundary = "拒".repeat(300);
        assert_eq!(approval_excerpt(&boundary, 300), boundary);
        for language in ["en", "ja"] {
            state.config.graph.language = language.into();
            for revote in [
                None,
                Some(crate::verdict::ReviewVote::Reject),
                Some(crate::verdict::ReviewVote::Approve),
            ] {
                state.reviews[0].reviews[0].vote = Some(crate::verdict::ReviewVote::Reject);
                state.reviews[0].reconsideration.clear();
                if let Some(vote) = revote {
                    state.reviews[0].reviews[0].vote = Some(crate::verdict::ReviewVote::Approve);
                    state.reviews[0]
                        .reconsideration
                        .push(crate::run::ReviewRevoteRecord {
                            reviewer: 1,
                            agent: "alpha".into(),
                            vote: Some(vote),
                            reason: long_reason.clone(),
                            failed: None,
                        });
                }
                let evidence = approval_evidence(&state);
                let final_vote = revote.unwrap_or(crate::verdict::ReviewVote::Reject);
                assert!(evidence.contains(&format!("#1 (alpha): {}", final_vote.label())));
                assert!(approval_reasons(&state).contains(&ApprovalReason::OpenBlockingFindings));
                assert_eq!(
                    approval_reasons(&state).contains(&ApprovalReason::FinalReject),
                    final_vote == crate::verdict::ReviewVote::Reject
                );
                assert!(evidence.contains(&excerpt));
                assert!(evidence.contains("[R1-1-8] minor"));
                assert!(evidence.contains("[R1-1-9] major"));
                assert!(evidence.contains("[R1-1-10] minor"));
                for tail in ["REASON_TAIL", "DETAIL_TAIL", "TITLE_TAIL"] {
                    assert!(!evidence.contains(tail));
                }
                assert!(evidence.contains(if language == "ja" {
                    "採用申告（解決未確認）"
                } else {
                    "claimed addressed (resolution unconfirmed)"
                }));
                assert!(evidence.contains(if language == "ja" {
                    "不採用理由"
                } else {
                    "declined"
                }));
                let major_evidence = evidence
                    .split("[R1-1-9] major")
                    .nth(1)
                    .unwrap()
                    .split("[R1-1-10]")
                    .next()
                    .unwrap();
                assert!(major_evidence.contains(if language == "ja" {
                    "採用申告（解決未確認）"
                } else {
                    "claimed addressed (resolution unconfirmed)"
                }));
                let last_evidence = evidence.split("[R1-1-10] minor").nth(1).unwrap();
                assert!(last_evidence.contains(if language == "ja" {
                    "不採用理由"
                } else {
                    "declined"
                }));
                let html = approval_panel(&state, &green_pr(), "", "", &[], "subject");
                assert!(html.contains(&esc(&evidence)));
                assert_eq!(
                    approval_gate(&mut state, &green_pr(), "subject", None, "abc")
                        .await
                        .unwrap(),
                    ApprovalGate::Pending
                );
                let id = &state.land_approval.take().unwrap().question;
                let q = ask::Questions::open().get(id).unwrap();
                assert!(q.detail.starts_with(&evidence));
            }
            state.reviews[0].reviews[0].vote = Some(crate::verdict::ReviewVote::Reject);
        }
    }

    #[test]
    fn merge_repair_choice_covers_major_only_and_reject_only_without_contested_and() {
        for (major, reject) in [(true, false), (false, true), (true, true)] {
            let state = repair_state(major, reject);
            assert!(repair_available(&state));
            assert_eq!(&approval_choices(&state)[..3], [APPROVE, HOLD, REPAIR]);
        }
        assert!(!repair_available(&repair_state(false, false)));
        let mut clean = repair_state(true, false);
        clean.reviews[0].clean = true;
        assert_eq!(&approval_choices(&clean)[..3], [APPROVE, HOLD, REPAIR]);
        assert_eq!(approval(Some(REPAIR)), Approval::Repair);
    }

    #[tokio::test]
    async fn merge_repair_upgrades_legacy_questions_and_snapshots_exact_evidence_once() {
        let mut state = repair_state(true, false);
        let pr = green_pr();
        approval_gate(&mut state, &pr, "feat: x", None, "abc")
            .await
            .unwrap();
        let store = ask::Questions::open();
        let id = state.land_approval.as_ref().unwrap().question.clone();
        // Simulate an unanswered two-choice question created by an older build.
        store
            .update(&id, |q| {
                q.choices = vec![APPROVE.into(), HOLD.into()];
                Ok(())
            })
            .unwrap();
        let upgraded = store.get(&id).unwrap();
        assert_eq!(upgraded.choices, approval_choices(&state));
        assert!(!upgraded.actions.contains_key(HOLD));
        assert_eq!(store.get(&id).unwrap().choices, upgraded.choices);
        assert!(
            store
                .list()
                .iter()
                .any(|q| q.id == id && q.choices == upgraded.choices)
        );
        assert!(
            crate::prompt::chat_consult(&upgraded).contains("--reply 'fix findings and re-review'")
        );
        assert!(deputy_brief(&upgraded, Some(&state)).contains("never approves a merge"));
        store
            .update(&id, |q| q.answer(ask::Answer::Choice(REPAIR.into())))
            .unwrap();
        // An earlier build may have recorded the repair answer and stopped
        // before any driver consumed it. Reconcile that durable decision too.
        store
            .update(&id, |q| {
                q.actions.clear();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store.get(&id).unwrap().chosen_action(),
            Some(&ask::ChoiceAction::Resume {
                run: state.id.clone()
            })
        );
        let binding = state.land_approval.clone();
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Repair
        );
        assert!(state.land_approval.is_none());
        assert_eq!(state.merge_repairs.len(), 1);
        let request = &state.merge_repairs[0];
        assert_eq!(request.question, id);
        assert_eq!(request.head, "abc");
        assert_eq!(request.pr, pr.url);
        assert_eq!(
            request.reviews[0].reviews[0].summary,
            "precise rejection reason"
        );
        assert_eq!(request.reviews[0].reviews[0].findings[0].id, "R3-1-1");
        assert_eq!(
            request.reviews[0].reviews[0].findings[0].detail,
            state.reviews[0].reviews[0].findings[0].detail
        );
        // A repeated consumption of the same answer never dispatches another repair.
        state.land_approval = binding;
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Repair
        );
        assert_eq!(state.merge_repairs.len(), 1);
        state.land_approval = None;
        state.config.graph.land_approval = false;
        state.config.graph.hold_contested_merge = false;
        state.reviews.clear();
        assert_eq!(approval_reasons(&state), [ApprovalReason::AfterRepair]);
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Pending
        );
        let fresh_id = &state.land_approval.as_ref().unwrap().question;
        assert_ne!(fresh_id, &id);
        let fresh = store.get(fresh_id).unwrap();
        assert!(
            fresh
                .detail
                .contains("fresh owner approval after merge repair")
        );
        assert!(fresh.detail.contains("No review recorded"));
        assert!(!fresh.detail.contains("precise rejection reason"));
    }

    #[tokio::test]
    async fn merge_repair_answer_never_merges_and_hold_never_requests_repair() {
        for choice in [REPAIR, HOLD] {
            let mut state = repair_state(false, true);
            let observed = seen("abc", Checks::Green, "CLEAN", false);
            approval_gate(&mut state, &observed.pr, "feat: x", None, "abc")
                .await
                .unwrap();
            let id = state.land_approval.as_ref().unwrap().question.clone();
            ask::Questions::open()
                .update(&id, |q| q.answer(ask::Answer::Choice(choice.into())))
                .unwrap();
            let forge = Scripted::new(vec![observed], vec![(true, "")]);
            land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
                .await
                .unwrap();
            assert!(
                forge
                    .argvs()
                    .iter()
                    .all(|a| a.iter().any(|s| s == "--disable-auto"))
            );
            assert!(!forge.calls().contains(&"fix"));
            assert_eq!(state.merge_repairs.len(), usize::from(choice == REPAIR));
            assert_ne!(state.status, RunStatus::Merged);
        }
    }

    #[test]
    fn only_the_merge_choice_merges_and_silence_holds() {
        let table = [
            (None, Approval::Hold),
            (Some("merge"), Approval::Merge),
            (Some(" merge\n"), Approval::Merge),
            (Some("hold"), Approval::Hold),
            (Some(""), Approval::Hold),
            (Some("yes"), Approval::Hold),
        ];
        for (answer, want) in table {
            assert_eq!(
                approval(answer),
                want,
                "answer {answer:?} must resolve to {want:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_first_visit_to_the_merge_gate_files_a_question_and_returns_pending_at_once() {
        let mut state = landing_state();
        state.config.graph.land_approval = true;
        let pr = green_pr();

        let gate = approval_gate(&mut state, &pr, "feat: x", None, "abc")
            .await
            .unwrap();
        assert_eq!(gate, ApprovalGate::Pending, "nobody has answered yet");
        assert!(
            !state.parked,
            "approval_gate itself never sets `parked`; only its caller does"
        );

        let store = ask::Questions::open();
        let filed: Vec<_> = store
            .list()
            .into_iter()
            .filter(|q| q.run == state.id)
            .collect();
        assert_eq!(filed.len(), 1, "exactly one question is filed");
        assert_eq!(filed[0].node, APPROVAL_NODE);
        assert_eq!(filed[0].choices, approval_choices(&state));
        assert!(filed[0].status.open());

        // A second visit - standing in for a resumed run whose slot the
        // daemon handed to something else while nobody had answered - must
        // find the same question rather than filing a second one.
        let again = approval_gate(&mut state, &pr, "feat: x", None, "abc")
            .await
            .unwrap();
        assert_eq!(again, ApprovalGate::Pending);
        let still_one = store
            .list()
            .into_iter()
            .filter(|q| q.run == state.id)
            .count();
        assert_eq!(
            still_one, 1,
            "asking twice must not double-file the question"
        );
    }

    #[tokio::test]
    async fn approving_the_existing_question_is_read_back_as_approved() {
        crate::run::pin_test_home();
        let mut state = run_state();
        state.config.graph.land_approval = true;
        let pr = green_pr();
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Pending
        );

        let store = ask::Questions::open();
        let mut q = store
            .list()
            .into_iter()
            .find(|q| q.run == state.id)
            .expect("filed above");
        let talks = crate::talk::Talks::open();
        let cfg = crate::config::Config {
            agents: vec![crate::config::AgentSpec {
                id: "mock".into(),
                kind: crate::config::AgentKind::Command,
                model: None,
                command: vec!["true".into()],
                extra_args: Vec::new(),
                env: Default::default(),
                prompt_delivery: None,
                max_turn_secs: None,
            }],
            ..crate::config::Config::default()
        };
        let mut talk = crate::talk::begin(&talks, &cfg, state.repo.clone(), Some("mock")).unwrap();
        crate::consult::begin(&store, &talks, &q, &talk).unwrap();
        crate::talk::drain(&mut talk, &talks).unwrap();
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Pending,
            "consultation cannot approve or hold the merge"
        );
        q = store.get(&q.id).unwrap();
        assert!(q.answer.is_none());
        // The owner's merge answer (from the chat or the card) is the approval.
        q.answer(ask::Answer::Choice(APPROVE.to_owned())).unwrap();
        store.put(&mut q).unwrap();

        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Approved
        );
    }

    #[tokio::test]
    async fn legacy_hold_actions_are_removed_on_get_and_list_before_answering() {
        crate::run::pin_test_home();
        let store = ask::Questions::open();
        for via_list in [false, true] {
            let mut state = repair_state(false, true);
            let pr = green_pr();
            approval_gate(&mut state, &pr, "feat: x", None, "abc")
                .await
                .unwrap();
            let id = state.land_approval.as_ref().unwrap().question.clone();
            store
                .update(&id, |q| {
                    q.actions.insert(
                        HOLD.to_owned(),
                        ask::ChoiceAction::Resume {
                            run: state.id.clone(),
                        },
                    );
                    Ok(())
                })
                .unwrap();
            let q = if via_list {
                store.list().into_iter().find(|q| q.id == id).unwrap()
            } else {
                store.get(&id).unwrap()
            };
            assert!(!q.actions.contains_key(HOLD));
            store
                .update(&id, |q| {
                    // Check the persisted migration, without another read upgrade.
                    assert!(!q.actions.contains_key(HOLD));
                    assert!(!upgrade_repair_choice(q, &state));
                    q.answer(ask::Answer::Choice(HOLD.to_owned()))
                })
                .unwrap();
            assert!(store.get(&id).unwrap().chosen_action().is_none());
            assert_eq!(
                approval_gate(&mut state, &pr, "feat: x", None, "abc")
                    .await
                    .unwrap(),
                ApprovalGate::Held
            );
        }
    }

    #[tokio::test]
    async fn explicit_hold_stays_held_but_expired_approval_is_reasked() {
        crate::run::pin_test_home();
        let store = ask::Questions::open();

        let mut held_state = run_state();
        held_state.config.graph.land_approval = true;
        let pr = green_pr();
        approval_gate(&mut held_state, &pr, "feat: x", None, "abc")
            .await
            .unwrap();
        let mut q = store
            .list()
            .into_iter()
            .find(|q| q.run == held_state.id)
            .expect("filed above");
        q.answer(ask::Answer::Choice(HOLD.to_owned())).unwrap();
        store.put(&mut q).unwrap();
        assert_eq!(
            approval_gate(&mut held_state, &pr, "feat: x", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Held
        );

        let mut abandoned_state = run_state();
        abandoned_state.config.graph.land_approval = true;
        approval_gate(&mut abandoned_state, &pr, "feat: x", None, "abc")
            .await
            .unwrap();
        let mut q = store
            .list()
            .into_iter()
            .find(|q| q.run == abandoned_state.id)
            .expect("filed above");
        q.abandon("no answer within the timeout");
        store.put(&mut q).unwrap();
        assert_eq!(
            approval_gate(&mut abandoned_state, &pr, "feat: x", None, "abc")
                .await
                .unwrap(),
            ApprovalGate::Pending,
            "an expired approval must ask again without merging"
        );
        assert_eq!(
            store.get(&q.id).unwrap().status,
            ask::QuestionStatus::Abandoned
        );
        assert_ne!(
            abandoned_state.land_approval.as_ref().unwrap().question,
            q.id
        );
    }

    fn contested() -> ContestedHandoff {
        let finding = |id: &str, n: u32| crate::verdict::Finding {
            id: id.to_owned(),
            severity: crate::verdict::Severity::Major,
            file: Some("src/a.rs".to_owned()),
            line: Some(n),
            title: format!("problem {id}"),
            detail: String::new(),
        };
        ContestedHandoff {
            findings: (1..=7).map(|n| finding(&format!("R3-1-{n}"), n)).collect(),
            rejecters: vec![(1, "alpha".to_owned())],
        }
    }

    #[test]
    fn the_contested_record_is_asked_about_unless_the_switch_is_off() {
        let mut state = run_state();
        assert!(contested_to_ask(&state).is_none(), "nothing recorded");
        state.contested_handoff = Some(contested());
        assert!(contested_to_ask(&state).is_some());
        state.config.graph.hold_contested_merge = false;
        assert!(
            contested_to_ask(&state).is_none(),
            "the switch restores today"
        );
    }

    #[test]
    fn the_deputy_brief_carries_the_pr_the_findings_and_names_what_is_missing() {
        let q = ask::Question::new(
            "run-1".to_owned(),
            APPROVAL_NODE.to_owned(),
            "land".to_owned(),
            "Merge?".to_owned(),
            String::new(),
            vec![APPROVE.to_owned(), HOLD.to_owned()],
        );
        let none = deputy_brief(&q, None);
        assert!(none.contains("could not be read"), "{none}");
        assert!(none.contains("Silence is a hold"), "{none}");

        let mut state = run_state();
        state.pr = Some(crate::run::PrRecord {
            url: "https://example.test/pull/7".to_owned(),
            number: 7,
            state: "open".to_owned(),
            checks: "green".to_owned(),
            round: 0,
            rounds: 3,
            red_at_merge: Vec::new(),
        });
        state.contested_handoff = Some(contested());
        let b = deputy_brief(&q, Some(&state));
        assert!(b.contains("https://example.test/pull/7"), "{b}");
        assert!(b.contains("not recorded in this legacy question"), "{b}");
        assert!(!b.contains("This question was filed although"));
        state.contested_handoff = None;
        assert!(deputy_brief(&q, Some(&state)).contains("not recorded in this legacy question"));
    }

    #[test]
    fn the_contested_question_names_the_pr_the_findings_and_the_rejecter() {
        for lang in ["en", "ja"] {
            let mut cfg = crate::config::Config::default();
            cfg.graph.language = lang.to_owned();
            let w = words(&cfg.graph.language);
            let text = w.approval_detail(
                "https://github.com/yukimemi/magi/pull/42",
                "main",
                "feat: x",
                Some(&contested()),
            );
            assert!(text.contains("pull/42"), "{text}");
            assert!(
                text.contains("R3-1-1 major src/a.rs:1: problem R3-1-1"),
                "{text}"
            );
            assert!(text.contains("R3-1-5"), "{text}");
            assert!(!text.contains("R3-1-6"), "the list is capped: {text}");
            assert!(text.contains("2"), "the rest are counted: {text}");
            assert!(text.contains("#1 (alpha)"), "{text}");
        }
        let plain = words("en").approval_detail("u", "main", "s", None);
        assert!(!plain.contains("reject"), "{plain}");
    }

    #[tokio::test]
    async fn a_contested_question_is_filed_once_and_a_resume_finds_the_same_one() {
        crate::run::pin_test_home();
        let mut state = run_state();
        state.config.graph.land_approval = false;
        state.contested_handoff = Some(contested());
        let pr = green_pr();
        let c = contested_to_ask(&state);
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", c.as_ref(), "abc")
                .await
                .unwrap(),
            ApprovalGate::Pending,
            "silence is a hold"
        );
        let store = ask::Questions::open();
        let filed: Vec<_> = store
            .list()
            .into_iter()
            .filter(|q| q.run == state.id)
            .collect();
        assert_eq!(filed.len(), 1);
        assert!(filed[0].detail.contains("R3-1-1"), "{}", filed[0].detail);

        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", c.as_ref(), "abc")
                .await
                .unwrap(),
            ApprovalGate::Pending
        );
        let mut q = store
            .list()
            .into_iter()
            .find(|q| q.run == state.id)
            .unwrap();
        assert_eq!(q.id, filed[0].id, "the same question after a resume");
        q.answer(ask::Answer::Choice(APPROVE.to_owned())).unwrap();
        store.put(&mut q).unwrap();
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", c.as_ref(), "abc")
                .await
                .unwrap(),
            ApprovalGate::Approved
        );
    }

    #[test]
    fn the_diffstat_table_is_ordered_by_churn_with_binaries_last() {
        let rows = parse_numstat(NUMSTAT);
        assert_eq!(
            rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            ["src/web.rs", "src/land.rs", "assets/logo.png"]
        );
        assert_eq!(rows[2].added, None, "a binary file has no line counts");
    }
    #[test]
    fn the_approval_speaks_the_language_the_repository_is_configured_for() {
        // Reported from a real run: the merge question arrived in English on a
        // repository with `language = "ja"`. magi's own strings have to follow
        // that setting too - "it is a literal in Rust" is not an answer.
        let mut state = run_state();
        state.config.graph.language = "ja".to_owned();
        let pr = green_pr();
        let commits = ["c1".to_owned()];

        let ja = approval_panel(&state, &pr, "3\t1\tsrc/a.rs", "+ x", &commits, "feat: x");
        assert!(ja.contains("lang=\"ja\""), "the document must declare it");
        assert!(ja.contains("squash されるコミット"), "{ja}");
        assert!(ja.contains("レビューコメント"), "{ja}");
        assert!(ja.contains("差分"), "{ja}");
        assert!(
            !ja.contains("Commits being squashed"),
            "no English left over"
        );

        let w = words("ja");
        assert!(w.approval_summary(17, "feat: x").contains("マージ"));
        assert!(
            w.approval_detail("http://x/1", "main", "feat: x", None)
                .contains("パネル")
        );

        // The evidence itself is language-neutral and must survive either way.
        assert!(ja.contains("src/a.rs"), "the diffstat is not prose");
        assert!(ja.contains("feat: x"), "nor is the merge subject");

        // English stays the default, and a language magi cannot check falls
        // back to it rather than shipping a guess.
        state.config.graph.language = "en".to_owned();
        let en = approval_panel(&state, &pr, "3\t1\tsrc/a.rs", "+ x", &commits, "feat: x");
        assert!(en.contains("Commits being squashed"), "{en}");
        assert_eq!(words("Klingon").html_lang, "en");
    }

    /// A `gh pr list` result naming exactly one pull request whose base and
    /// merge time both fit the run is exactly the case
    /// [`find_external_merge`] exists to act on.
    #[test]
    fn pick_open_pr_classifies_by_count_and_base() {
        let one = r#"[{"number":58,"url":"https://x/pull/58","title":"t","baseRefName":"main"}]"#;
        assert_eq!(
            pick_open_pr(one, "main").unwrap(),
            OpenPr::One {
                url: "https://x/pull/58".into(),
                title: "t".into()
            }
        );
        assert_eq!(pick_open_pr("[]", "main").unwrap(), OpenPr::None);
        assert_eq!(pick_open_pr(one, "dev").unwrap(), OpenPr::None);
        let two = r#"[{"number":1,"url":"u1","title":"","baseRefName":"main"},
                     {"number":2,"url":"u2","title":"","baseRefName":"main"}]"#;
        assert_eq!(
            pick_open_pr(two, "main").unwrap(),
            OpenPr::Many(vec!["u1".into(), "u2".into()])
        );
        // A fork's same-named branch is not a pull request for this head.
        let fork = r#"[{"url":"f","baseRefName":"main","isCrossRepository":true}]"#;
        assert_eq!(pick_open_pr(fork, "main").unwrap(), OpenPr::None);
        assert!(pick_open_pr("not json", "main").is_err());
        // An incomplete record is an error, never "nothing open".
        assert!(pick_open_pr(r#"[{"url":"u","title":"t"}]"#, "main").is_err());
        assert!(pick_open_pr(r#"[{"title":"t","baseRefName":"main"}]"#, "main").is_err());
    }

    #[test]
    fn pick_merged_pr_picks_the_unique_match() {
        let json = r#"[
            {"url": "https://github.com/o/r/pull/42", "number": 42,
             "mergedAt": "2026-09-20T10:00:00Z", "baseRefName": "main"}
        ]"#;
        let created_at: Timestamp = "2026-09-19T00:00:00Z".parse().unwrap();
        let found = pick_merged_pr(json, "main", created_at)
            .expect("valid json")
            .expect("one unambiguous match");
        assert_eq!(found.url, "https://github.com/o/r/pull/42");
        assert_eq!(found.number, 42);
    }

    /// Two candidates surviving the filter is exactly as uninformative as
    /// zero — a branch name can be reused across runs — so neither is
    /// preferred over the other and nothing is recorded automatically.
    #[test]
    fn pick_merged_pr_refuses_when_more_than_one_candidate_survives() {
        let json = r#"[
            {"url": "https://github.com/o/r/pull/42", "number": 42,
             "mergedAt": "2026-09-20T10:00:00Z", "baseRefName": "main"},
            {"url": "https://github.com/o/r/pull/43", "number": 43,
             "mergedAt": "2026-09-21T10:00:00Z", "baseRefName": "main"}
        ]"#;
        let created_at: Timestamp = "2026-09-19T00:00:00Z".parse().unwrap();
        assert_eq!(pick_merged_pr(json, "main", created_at).unwrap(), None);
        let error = pick_merged_pr_with(json, "main", created_at, true).unwrap_err();
        assert!(error.to_string().contains("ambiguous"), "{error:#}");
    }

    /// A pull request that targets a different base branch cannot be this
    /// run's, whatever its head branch is named — a reused branch name from
    /// an unrelated task must not be recorded as this run's merge.
    #[test]
    fn pick_merged_pr_ignores_a_different_base_branch() {
        let json = r#"[
            {"url": "https://github.com/o/r/pull/42", "number": 42,
             "mergedAt": "2026-09-20T10:00:00Z", "baseRefName": "release"}
        ]"#;
        let created_at: Timestamp = "2026-09-19T00:00:00Z".parse().unwrap();
        assert_eq!(pick_merged_pr(json, "main", created_at).unwrap(), None);
    }

    /// A pull request merged before this run was even created cannot be this
    /// run's winner, no matter how its head branch is spelled.
    #[test]
    fn pick_merged_pr_ignores_a_merge_that_predates_the_run() {
        let json = r#"[
            {"url": "https://github.com/o/r/pull/42", "number": 42,
             "mergedAt": "2026-09-18T10:00:00Z", "baseRefName": "main"}
        ]"#;
        let created_at: Timestamp = "2026-09-19T00:00:00Z".parse().unwrap();
        assert_eq!(pick_merged_pr(json, "main", created_at).unwrap(), None);
    }

    #[test]
    fn slug_of_pr_url_reads_host_owner_and_repo() {
        assert_eq!(
            slug_of_pr_url("https://github.com/yukimemi/shun/pull/272").as_deref(),
            Some("github.com/yukimemi/shun")
        );
    }

    #[test]
    fn slug_of_pr_url_refuses_a_url_with_no_pull_segment() {
        assert_eq!(slug_of_pr_url("https://github.com/yukimemi/shun"), None);
        assert_eq!(slug_of_pr_url("not a url at all"), None);
        assert_eq!(slug_of_pr_url("https://github.com"), None);
    }

    #[test]
    fn slug_of_repo_url_reads_host_owner_and_repo() {
        assert_eq!(
            slug_of_repo_url("https://github.com/yukimemi/magi").as_deref(),
            Some("github.com/yukimemi/magi")
        );
        assert_eq!(slug_of_repo_url("https://github.com"), None);
    }

    #[test]
    fn ensure_same_repo_accepts_a_matching_slug_regardless_of_case() {
        ensure_same_repo("github.com/yukimemi/magi", "GitHub.Com/YukiMemi/Magi")
            .expect("same repo, different case");
    }

    /// The shun/8c75 incident: an id-less `--merged` picked this repository's
    /// own in-progress run and rewrote its status from a pull request in a
    /// completely different repository. This is the guard that must catch
    /// that even when an explicit (but wrong) id is given.
    #[test]
    fn ensure_same_repo_refuses_a_different_repo() {
        let err =
            ensure_same_repo("github.com/yukimemi/magi", "github.com/yukimemi/shun").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("github.com/yukimemi/magi"), "{msg}");
        assert!(msg.contains("github.com/yukimemi/shun"), "{msg}");
    }

    /// Same owner/repo on two different forge hosts (a GitHub Enterprise
    /// instance mirroring a `github.com` repository's name, say) must not be
    /// treated as the same repository just because the trailing path
    /// matches.
    #[test]
    fn ensure_same_repo_refuses_the_same_slug_on_a_different_host() {
        let err = ensure_same_repo(
            "github.com/yukimemi/magi",
            "github.example.com/yukimemi/magi",
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("github.com/yukimemi/magi"), "{msg}");
        assert!(msg.contains("github.example.com/yukimemi/magi"), "{msg}");
    }

    /// No winner decided yet means there is no branch to ask GitHub about at
    /// all — `find_external_merge` must return `None` without ever spawning
    /// `gh`, which this proves by never providing a real repository to spawn
    /// it in.
    #[tokio::test]
    async fn find_external_merge_returns_none_without_a_winner() {
        let state = RunState::new(
            PathBuf::from("/no/such/repo"),
            "main".to_owned(),
            "0000000000000000000000000000000000000000".to_owned(),
            "irrelevant".to_owned(),
            crate::config::Config::default(),
        );
        assert_eq!(find_external_merge(&state).await.unwrap(), None);
    }

    fn pr_run(home: &Path, id: &str, repo: &str, status: RunStatus, url: &str, state: &str) {
        let mut run = RunState::new(
            PathBuf::from(repo),
            "main".to_owned(),
            "abcdef1234".to_owned(),
            "x".to_owned(),
            crate::config::Config::default(),
        );
        run.id = id.to_owned();
        run.status = status;
        run.driver_exited = true;
        run.pr = Some(crate::run::PrRecord {
            number: url.rsplit('/').next().unwrap().parse().unwrap(),
            url: url.to_owned(),
            state: state.to_owned(),
            checks: "red".to_owned(),
            round: 0,
            rounds: 2,
            red_at_merge: Vec::new(),
        });
        run.save_under(home).unwrap();
    }

    fn recorded(home: &Path, id: &str) -> String {
        let body = std::fs::read_to_string(home.join("runs").join(id).join("run.json")).unwrap();
        serde_json::from_str::<RunState>(&body)
            .unwrap()
            .pr
            .unwrap()
            .state
    }

    const PR: &str = "https://github.com/o/r/pull/7";

    #[test]
    fn write_through_updates_predecessors_and_siblings_only() {
        let tmp = tempfile::tempdir().unwrap();
        let h = tmp.path();
        pr_run(
            h,
            "20261004-100000-aaaa",
            "/repo/r",
            RunStatus::Superseded,
            PR,
            "open",
        );
        pr_run(
            h,
            "20261004-100100-bbbb",
            "/repo/r",
            RunStatus::Blocked,
            PR,
            "open",
        );
        // Not terminal: a driver may be writing it.
        pr_run(
            h,
            "20261004-100200-cccc",
            "/repo/r",
            RunStatus::Landing,
            PR,
            "open",
        );
        // Another repository's pull request with the same number.
        pr_run(
            h,
            "20261004-100300-dddd",
            "/repo/other",
            RunStatus::Blocked,
            "https://github.com/o/other/pull/7",
            "open",
        );
        // A different pull request of the same repository.
        pr_run(
            h,
            "20261004-100400-eeee",
            "/repo/r",
            RunStatus::Blocked,
            "https://github.com/o/r/pull/8",
            "open",
        );
        pr_run(
            h,
            "20261004-100500-ffff",
            "/repo/r",
            RunStatus::Merged,
            PR,
            "open",
        );
        let source = RunState::load_under("20261004-100500-ffff", h).unwrap();

        assert_eq!(
            write_pr_state_through_in(h, &source, PrLifecycle::Merged),
            2
        );
        assert_eq!(recorded(h, "20261004-100000-aaaa"), "merged");
        assert_eq!(recorded(h, "20261004-100100-bbbb"), "merged");
        assert_eq!(recorded(h, "20261004-100200-cccc"), "open");
        assert_eq!(recorded(h, "20261004-100300-dddd"), "open");
        assert_eq!(recorded(h, "20261004-100400-eeee"), "open");
        // The source's own record is the caller's to write.
        assert_eq!(recorded(h, "20261004-100500-ffff"), "open");
        // Idempotent.
        assert_eq!(
            write_pr_state_through_in(h, &source, PrLifecycle::Merged),
            0
        );
        let hit = RunState::load_under("20261004-100000-aaaa", h).unwrap();
        assert!(hit.events.iter().any(|e| e.message.contains("merged")));
    }

    #[test]
    fn lifecycle_updates_preserve_live_and_unknown_terminal_drivers() {
        let home = tempfile::tempdir().unwrap();
        let live_id = "20261004-100000-aaaa";
        let unknown_id = "20261004-100100-bbbb";
        for id in [live_id, unknown_id] {
            pr_run(home.path(), id, "repo", RunStatus::Ready, PR, "open");
            let mut s = RunState::load_under(id, home.path()).unwrap();
            s.driver_exited = false;
            // Model legacy driver evidence, not a newly reserved unstarted run.
            s.driver_claimed = None;
            if id == live_id {
                s.driver_pid = Some(std::process::id());
                s.driver_started_at = crate::proc::process_started_at(std::process::id());
            }
            s.save_under(home.path()).unwrap();
            if id == unknown_id {
                assert_eq!(
                    s.liveness_under(home.path(), false),
                    crate::run::Liveness::Unknown
                );
            }
        }
        let known = BTreeMap::from([(PR.to_owned(), PrLifecycle::Merged)]);
        assert_eq!(apply_pr_states(home.path(), &known), 0);
        for id in [live_id, unknown_id] {
            assert_eq!(recorded(home.path(), id), "open");
        }
    }

    #[test]
    fn repair_rewrites_merged_and_closed_and_leaves_open_and_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let h = tmp.path();
        let url = |n: u32| format!("https://github.com/o/r/pull/{n}");
        pr_run(
            h,
            "20261004-100000-aaaa",
            "/repo/r",
            RunStatus::Superseded,
            &url(1),
            "open",
        );
        pr_run(
            h,
            "20261004-100100-bbbb",
            "/repo/r",
            RunStatus::Blocked,
            &url(2),
            "open",
        );
        pr_run(
            h,
            "20261004-100200-cccc",
            "/repo/r",
            RunStatus::Ready,
            &url(3),
            "open",
        );
        pr_run(
            h,
            "20261004-100300-dddd",
            "/repo/r",
            RunStatus::Ready,
            &url(4),
            "open",
        );
        pr_run(
            h,
            "20261004-100400-eeee",
            "/repo/r",
            RunStatus::Implementing,
            &url(1),
            "open",
        );
        assert_eq!(stale_open_prs(h).len(), 4);

        let mut known = BTreeMap::new();
        known.insert(url(1), PrLifecycle::Merged);
        known.insert(url(2), PrLifecycle::Closed);
        known.insert(url(3), PrLifecycle::Open);
        // #4: the forge could not be read, so it has no answer.
        assert_eq!(apply_pr_states(h, &known), 2);
        assert_eq!(recorded(h, "20261004-100000-aaaa"), "merged");
        assert_eq!(recorded(h, "20261004-100100-bbbb"), "closed");
        assert_eq!(recorded(h, "20261004-100200-cccc"), "open");
        assert_eq!(recorded(h, "20261004-100300-dddd"), "open");
        assert_eq!(recorded(h, "20261004-100400-eeee"), "open");
        assert_eq!(apply_pr_states(h, &known), 0);
    }

    // --- the land loop against a scripted forge -------------------------

    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Answers views from a script (the last one repeats), merges from a
    /// queue, and records every call so a test can assert the order.
    struct Scripted {
        public_repo: Option<PathBuf>,
        evidence: Mutex<Option<CiEvidence>>,
        views: Mutex<VecDeque<Seen>>,
        merges: Mutex<VecDeque<(bool, String)>>,
        fix: Mutex<Option<Fixed>>,
        log: Mutex<Vec<&'static str>>,
        argvs: Mutex<Vec<Vec<String>>>,
        required: Mutex<Option<BTreeSet<String>>>,
        /// Set once a merge answered ok: the forge then reports `merged`,
        /// unless `queued` says the merge only entered a queue.
        merged: Mutex<bool>,
        queued: Mutex<bool>,
        /// Views fail once a merge answered ok.
        unreadable_after_merge: Mutex<bool>,
        /// Workflow runs asked to rerun, and whether that call fails.
        reruns: Mutex<Vec<String>>,
        rerun_fails: Mutex<bool>,
        /// Probe exclusive ownership during integrated CI waiting.
        lane_probe: Option<crate::landing_lane::LaneKey>,
        /// Unix seconds; every poll moves it on by `POLL`.
        clock: Mutex<i64>,
    }

    impl Scripted {
        fn new(views: Vec<Seen>, merges: Vec<(bool, &str)>) -> Self {
            Self {
                public_repo: None,
                evidence: Mutex::new(None),
                views: Mutex::new(views.into()),
                merges: Mutex::new(
                    merges
                        .into_iter()
                        .map(|(ok, m)| (ok, m.to_owned()))
                        .collect(),
                ),
                fix: Mutex::new(None),
                log: Mutex::new(Vec::new()),
                argvs: Mutex::new(Vec::new()),
                required: Mutex::new(None),
                merged: Mutex::new(false),
                queued: Mutex::new(false),
                unreadable_after_merge: Mutex::new(false),
                reruns: Mutex::new(Vec::new()),
                rerun_fails: Mutex::new(false),
                clock: Mutex::new(1_000),
                lane_probe: None,
            }
        }
        fn for_pr(url: &str, mut views: Vec<Seen>) -> Self {
            for view in &mut views {
                view.pr.url = url.to_owned();
            }
            Self::new(views, vec![])
        }
        fn argvs(&self) -> Vec<Vec<String>> {
            self.argvs.lock().unwrap().clone()
        }
        fn calls(&self) -> Vec<&'static str> {
            self.log.lock().unwrap().clone()
        }
    }

    impl Forge for Scripted {
        async fn attribution(&self, _state: &RunState, _seen: &Seen) -> Option<CiEvidence> {
            self.evidence.lock().unwrap().clone()
        }
        async fn view(&self, _repo: &Path, _url: &str) -> Result<Seen> {
            self.log.lock().unwrap().push("view");
            if *self.unreadable_after_merge.lock().unwrap()
                && !self.argvs.lock().unwrap().is_empty()
            {
                anyhow::bail!("forge unreachable");
            }
            let mut seen = {
                let mut v = self.views.lock().unwrap();
                if v.len() > 1 {
                    v.pop_front().unwrap()
                } else {
                    v[0].clone()
                }
            };
            if seen.head == "@published" {
                let head =
                    git::remote_head(self.public_repo.as_ref().unwrap(), "origin", "task-head")
                        .await?
                        .context("missing published head")?;
                seen.head.clone_from(&head);
                seen.rollup_head = head;
            }
            if *self.merged.lock().unwrap() {
                seen.pr.state = PrLifecycle::Merged;
            }
            Ok(seen)
        }
        async fn merge(&self, _repo: &Path, argv: &[String]) -> Result<(bool, String)> {
            self.log.lock().unwrap().push("merge");
            self.argvs.lock().unwrap().push(argv.to_vec());
            let out = self
                .merges
                .lock()
                .unwrap()
                .pop_front()
                .expect("unscripted merge");
            if out.0 && !*self.queued.lock().unwrap() && !argv.iter().any(|a| a == "--disable-auto")
            {
                *self.merged.lock().unwrap() = true;
            }
            Ok(out)
        }
        async fn poll(&self) {
            self.log.lock().unwrap().push("poll");
            *self.clock.lock().unwrap() += POLL.as_secs() as i64;
            if let Some(key) = &self.lane_probe {
                let result = crate::landing_lane::acquire(
                    &lane_home(),
                    key,
                    "integrated-ci-probe",
                    &crate::landing_lane::Wait::bounded(Duration::ZERO),
                )
                .await;
                assert!(matches!(result, Err(e) if e.is::<crate::repo_lock::ResourceBlocked>()));
            }
        }
        async fn rerun(&self, _repo: &Path, run: &str) -> Result<()> {
            self.log.lock().unwrap().push("rerun");
            self.reruns.lock().unwrap().push(run.to_owned());
            if *self.rerun_fails.lock().unwrap() {
                anyhow::bail!("gh run rerun: no");
            }
            Ok(())
        }
        fn now(&self) -> i64 {
            *self.clock.lock().unwrap()
        }
        async fn required_contexts(&self, _repo: &Path, _base: &str) -> Option<BTreeSet<String>> {
            self.required.lock().unwrap().clone()
        }
        async fn fix(
            &self,
            _state: &mut RunState,
            _pr: &PrState,
            _round: usize,
            _budget: usize,
            _reason: &str,
            _logs: &str,
        ) -> Result<Fixed> {
            self.log.lock().unwrap().push("fix");
            Ok(self.fix.lock().unwrap().take().expect("unscripted fix"))
        }
    }

    const REFUSED: &str =
        "X Pull request #42 is not mergeable: the base branch policy prohibits the merge.";

    fn seen(head: &str, checks: Checks, merge_state: &str, comments: bool) -> Seen {
        let mut pr = green_pr();
        pr.checks = checks;
        pr.blocking = Blocking::of(merge_state);
        if !comments {
            pr.review_comments.clear();
        }
        Seen {
            pr,
            title: "feat: x".to_owned(),
            failing_urls: Vec::new(),
            head: head.to_owned(),
            rollup_head: head.to_owned(),
            merge_state: merge_state.to_owned(),
            contexts: Vec::new(),
            base: "main".to_owned(),
        }
    }

    fn landing_state() -> RunState {
        crate::run::pin_test_home();
        let mut state = run_state();
        state.config.graph.land_approval = false;
        state
    }

    #[test]
    fn a_pushed_head_is_awaited_case_insensitively_and_an_unreadable_one_is_not_a_match() {
        assert!(!awaiting_new_head(None, "aaa"));
        assert!(!awaiting_new_head(Some("abc123"), "ABC123"));
        assert!(awaiting_new_head(Some("abc123"), "def456"));
        assert!(awaiting_new_head(Some("abc123"), ""));
    }

    #[test]
    fn a_refusal_is_judged_by_the_pull_requests_state_not_by_its_wording() {
        let open = |c, m: &str| seen("a", c, m, false);
        let table = [
            (None, false, Refused::Pending),
            (
                Some(open(Checks::Pending, "BLOCKED")),
                false,
                Refused::Pending,
            ),
            (
                Some(open(Checks::Unknown, "BLOCKED")),
                false,
                Refused::Pending,
            ),
            (
                Some(open(Checks::Green, "UNKNOWN")),
                false,
                Refused::Pending,
            ),
            (Some(open(Checks::Green, "")), false, Refused::Pending),
            (
                Some(open(Checks::Green, "BLOCKED")),
                false,
                Refused::Recheck,
            ),
            (Some(open(Checks::Green, "BLOCKED")), true, Refused::Final),
        ];
        for (after, rechecked, want) in table {
            assert_eq!(
                classify_refusal(after.as_ref(), rechecked, "a", CiExpectation::Expected),
                want
            );
        }
        let mut closed = open(Checks::Green, "CLEAN");
        closed.pr.state = PrLifecycle::Closed;
        assert_eq!(
            classify_refusal(Some(&closed), false, "a", CiExpectation::Expected),
            Refused::Final
        );
    }

    #[test]
    fn behind_precedes_old_ci_and_other_blocking_policies_stay_distinct() {
        for checks in [Checks::Pending, Checks::Unknown, Checks::Red, Checks::Green] {
            let pr = seen("a", checks, "BEHIND", false).pr;
            assert_eq!(
                decide_with(&pr, 0, 4, Duration::ZERO, CiExpectation::Expected),
                Step::Rebase
            );
        }
        for status in ["DRAFT", "BLOCKED", "UNKNOWN"] {
            let current = seen("a", Checks::Green, status, false);
            assert_ne!(
                decide_with(&current.pr, 0, 4, Duration::ZERO, CiExpectation::Expected),
                Step::Rebase
            );
            assert_ne!(
                classify_refusal(Some(&current), false, "a", CiExpectation::Expected),
                Refused::Behind
            );
        }
        let mut current = seen("a", Checks::Pending, "BEHIND", false);
        current.rollup_head = "old".into();
        assert_eq!(
            classify_refusal(Some(&current), true, "a", CiExpectation::Expected),
            Refused::Behind
        );
        assert_eq!(
            classify_refusal(Some(&current), true, "other", CiExpectation::Expected),
            Refused::Pending
        );
        current.pr.state = PrLifecycle::Closed;
        assert_eq!(
            classify_refusal(Some(&current), true, "a", CiExpectation::Expected),
            Refused::Final
        );
    }

    #[tokio::test]
    async fn behind_at_each_landing_boundary_syncs_and_requires_new_head_approval() {
        for boundary in ["initial", "premerge", "refusal"] {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            state.land_sync_pending = false;
            advance_landing_base(&state).await;
            state.config.verify.gate = vec!["test -f advance".into()];
            state.config.verify.e2e = vec!["test -f advance".into()];
            approval_gate(&mut state, &green_pr(), "feat: x", None, &old)
                .await
                .unwrap();
            let old_binding = state.land_approval.clone().unwrap();
            let store = ask::Questions::open();
            let mut question = store.get(&old_binding.question).unwrap();
            question
                .answer(ask::Answer::Choice(APPROVE.to_owned()))
                .unwrap();
            store.put(&mut question).unwrap();
            let mut views = Vec::new();
            if boundary != "initial" {
                views.push(seen(&old, Checks::Green, "CLEAN", false));
            }
            if boundary == "refusal" {
                views.push(seen(&old, Checks::Green, "CLEAN", false));
            }
            let mut behind = seen(&old, Checks::Pending, "BEHIND", false);
            behind.rollup_head = "old-ci-head".into();
            views.push(behind);
            // Publication checks the PR lease while verification has completed.
            views.push(seen(&old, Checks::Green, "CLEAN", false));
            views.push(seen("@published", Checks::Pending, "CLEAN", false));
            views.push(seen("@published", Checks::Green, "CLEAN", false));
            let merges = if boundary == "refusal" {
                vec![(false, REFUSED)]
            } else {
                vec![]
            };
            let mut forge = Scripted::new(views, merges);
            forge.public_repo = Some(state.repo.clone());
            let run = state.id.clone();
            land_with(&mut state, URL, &forge).await.unwrap();
            let head = state.pr_pushed_head.clone().unwrap();
            assert_ne!(head, old, "{boundary}");
            assert_eq!(state.id, run);
            assert_eq!(state.pr_branch(), Some("task-head"));
            assert_eq!(state.winner().unwrap().branch, "winner");
            assert_eq!(state.gate_head.as_deref(), Some(head.as_str()));
            assert!(state.gate_allows_progress());
            let e2e = state.head_e2e.as_ref().unwrap();
            assert_eq!(e2e.head, head);
            assert!(e2e.passed);
            assert_eq!(state.land_sync_attempts, 1);
            assert!(!state.land_sync_pending);
            assert!(state.parked);
            let binding = state.land_approval.as_ref().unwrap();
            assert_eq!(binding.head, head);
            assert_ne!(binding.question, old_binding.question);
            assert_eq!(forge.argvs().len(), usize::from(boundary == "refusal"));
            // The new question authorizes only the synchronized head on resume.
            let mut question = store.get(&binding.question).unwrap();
            question
                .answer(ask::Answer::Choice(APPROVE.to_owned()))
                .unwrap();
            store.put(&mut question).unwrap();
            let forge = Scripted::new(
                vec![seen(&head, Checks::Green, "CLEAN", false)],
                vec![(true, "")],
            );
            land_with(&mut state, URL, &forge).await.unwrap();
            assert_eq!(state.status, RunStatus::Merged);
            assert_eq!(
                value_of(&forge.argvs()[0], "--match-head-commit"),
                Some(head.as_str())
            );
        }
    }

    #[tokio::test]
    async fn behind_refusal_remains_actionable_when_the_next_view_is_clean() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        state.land_sync_pending = false;
        state.config.graph.land_approval = false;
        state.config.verify.gate = vec!["test -f advance && test -f change".into()];
        advance_landing_base(&state).await;
        let mut forge = Scripted::new(
            vec![
                seen(&old, Checks::Green, "CLEAN", false),
                seen(&old, Checks::Green, "CLEAN", false),
                seen(&old, Checks::Green, "BEHIND", false),
                // The next observation is the publication lease check. The
                // refusal's evidence still applies to exactly this old head.
                seen(&old, Checks::Green, "CLEAN", false),
                seen("@published", Checks::Green, "CLEAN", false),
            ],
            vec![(false, REFUSED), (true, "")],
        );
        forge.public_repo = Some(state.repo.clone());
        land_with(&mut state, URL, &forge).await.unwrap();
        let head = state.pr_pushed_head.as_deref().unwrap();
        assert_ne!(head, old);
        assert_eq!(state.land_sync_attempts, 1);
        assert_eq!(state.gate_head.as_deref(), Some(head));
        assert_eq!(state.status, RunStatus::Merged);
        let requests = forge.argvs();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            value_of(&requests[0], "--match-head-commit"),
            Some(old.as_str())
        );
        assert_eq!(value_of(&requests[1], "--match-head-commit"), Some(head));
    }

    #[tokio::test]
    async fn behind_ancestry_failure_stops_without_rebasing_or_publishing() {
        let (tmp, mut state, old) = landing_git_fixture().await;
        state.land_sync_pending = false;
        // A damaged history must not be interpreted as a missing base. Keep
        // the head's tree intact so worktree restoration itself can succeed.
        let tree = git::rev_parse(&state.repo, "HEAD^{tree}").await.unwrap();
        let commit = tmp.path().join("broken-commit");
        std::fs::write(
            &commit,
            format!(
                "tree {tree}\nparent {}\nauthor Test <test@example.test> 1 +0000\ncommitter Test <test@example.test> 1 +0000\n\nbroken history\n",
                "f".repeat(40)
            ),
        )
        .unwrap();
        let replacement = git::git(
            &state.repo,
            &[
                "hash-object",
                "-t",
                "commit",
                "-w",
                commit.to_str().unwrap(),
            ],
        )
        .await
        .unwrap();
        git::git(&state.repo, &["replace", &old, replacement.trim()])
            .await
            .unwrap();
        let forge = Scripted::new(vec![seen(&old, Checks::Green, "BEHIND", false)], vec![]);
        land_with(&mut state, URL, &forge).await.unwrap();
        assert_eq!(state.land_sync_attempts, 0);
        assert_eq!(state.pr_pushed_head.as_deref(), Some(old.as_str()));
        assert_eq!(git::rev_parse(&state.repo, "HEAD").await.unwrap(), old);
        assert!(forge.argvs().is_empty());
        assert!(
            state.events.iter().any(|e| e.message.contains(
                "could not determine whether the landing head contains the fetched base"
            ))
        );
    }

    #[tokio::test]
    async fn behind_fetch_failure_stops_without_rebasing_or_publishing() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        state.land_sync_pending = false;
        git::git(
            &state.repo,
            &["remote", "set-url", "origin", "missing-remote"],
        )
        .await
        .unwrap();
        let forge = Scripted::new(vec![seen(&old, Checks::Green, "BEHIND", false)], vec![]);
        land_with(&mut state, URL, &forge).await.unwrap();
        assert_eq!(state.land_sync_attempts, 0);
        assert_eq!(git::rev_parse(&state.repo, "HEAD").await.unwrap(), old);
        assert!(
            state
                .events
                .iter()
                .any(|e| e.message.contains("cannot fetch landing base"))
        );
        assert!(forge.argvs().is_empty());
    }

    #[tokio::test]
    async fn behind_without_base_progress_and_exhausted_resume_budget_never_publish() {
        let (_tmp, mut state, old) = landing_git_fixture().await;
        state.land_sync_pending = false;
        let forge = Scripted::new(vec![seen(&old, Checks::Green, "BEHIND", false)], vec![]);
        land_with(&mut state, URL, &forge).await.unwrap();
        assert_eq!(state.pr_pushed_head.as_deref(), Some(old.as_str()));
        assert_eq!(state.land_sync_attempts, 0);
        assert!(
            state
                .events
                .iter()
                .any(|e| e.message.contains("already included"))
        );
        advance_landing_base(&state).await;
        state.land_sync_attempts = state.config.graph.land_rounds;
        state.land_sync_pending = true;
        state.save().unwrap();
        let mut restored = RunState::load(&state.id).unwrap();
        assert!(
            resume_observed_head(&mut restored, &old)
                .await
                .unwrap_err()
                .to_string()
                .contains("budget exhausted")
        );
        assert_eq!(
            git::remote_head(&state.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(old)
        );
    }

    #[tokio::test]
    async fn a_normal_landing_merges_on_the_first_look() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![seen("a", Checks::Green, "CLEAN", false)],
            vec![(true, "")],
        );
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        // One fresh read, then the head-bound merge.
        assert_eq!(forge.calls(), ["view", "view", "merge", "view"]);
        assert_eq!(state.status, RunStatus::Merged);
    }

    #[tokio::test]
    async fn a_busy_lane_holds_the_merge_back_until_released_and_independent_targets_proceed() {
        let mut state = landing_state();
        state.base_branch = "lane-busy".to_owned();
        track_pr(&mut state);
        let url = state.pr.as_ref().unwrap().url.clone();
        let key = lane_key(&state).await;
        let mut holder = landing_state();
        holder.base_branch.clone_from(&state.base_branch);
        track_pr(&mut holder);
        holder.pr.as_mut().unwrap().url = "https://github.com/YUKIMEMI/MAGI/pull/9".into();
        assert_eq!(
            lane_key(&holder).await,
            key,
            "aliases and run ids share the lane"
        );
        let held = lane_grant(&holder).await.unwrap();
        let mut view = seen("a", Checks::Green, "CLEAN", false);
        view.base.clone_from(&state.base_branch);
        let forge = Scripted::new(vec![view], vec![(true, "")]);
        let mut other = landing_state();
        other.base_branch = "lane-free".to_owned();
        track_pr(&mut other);
        assert_ne!(
            lane_key(&other).await,
            key,
            "a different base has its own lane"
        );
        let mut view = seen("a", Checks::Green, "CLEAN", false);
        view.base.clone_from(&other.base_branch);
        let free = Scripted::new(vec![view], vec![(true, "")]);
        {
            let waiting = land_with(&mut state, &url, &forge);
            tokio::pin!(waiting);
            tokio::select! {
                _ = &mut waiting => panic!("landed past a held lane"),
                _ = tokio::time::sleep(Duration::from_millis(800)) => {}
            }
            assert!(!forge.calls().contains(&"merge"));
            // Another target branch of the same repository is not blocked.
            tokio::time::timeout(Duration::from_secs(2), land_with(&mut other, &url, &free))
                .await
                .expect("independent target must not queue")
                .unwrap();
            assert_eq!(other.status, RunStatus::Merged);
            drop(held);
            waiting.await.unwrap();
        }
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(state.land_sync_attempts, 0, "queueing spends no budget");
        assert_eq!(
            forge.calls().iter().filter(|c| **c == "merge").count(),
            1,
            "{:?}",
            forge.calls()
        );
    }

    fn track_pr(state: &mut RunState) {
        state.pr = Some(crate::run::PrRecord {
            url: green_pr().url,
            number: 42,
            state: "open".into(),
            checks: "green".into(),
            round: 0,
            rounds: 1,
            red_at_merge: Vec::new(),
        });
    }

    #[tokio::test]
    async fn resumed_sync_holds_lane_from_before_rebase_through_ci_and_releases_on_owner_wait() {
        for pending in [true, false] {
            let (_tmp, mut state, old) = landing_git_fixture().await;
            state.land_sync_pending = pending;
            state.config.verify.gate = vec!["test -f advance".into()];
            state.config.verify.e2e = vec!["test -f advance".into()];
            track_pr(&mut state);
            let url = state.pr.as_ref().unwrap().url.clone();
            advance_landing_base(&state).await;
            let key = lane_key(&state).await;
            let mut holder = landing_state();
            track_pr(&mut holder);
            let held = lane_grant(&holder).await.unwrap();
            let direct_error = crate::repo_lock::WaitPolicy::immediate()
                .scope(resume_observed_head(&mut state, &old))
                .await
                .unwrap_err();
            assert!(direct_error.is::<crate::repo_lock::ResourceBlocked>());
            let mut forge = Scripted::new(
                vec![
                    seen(
                        &old,
                        Checks::Green,
                        if pending { "CLEAN" } else { "BEHIND" },
                        false,
                    ),
                    seen(&old, Checks::Green, "CLEAN", false),
                    seen("@published", Checks::Pending, "CLEAN", false),
                    seen("@published", Checks::Green, "CLEAN", false),
                ],
                vec![],
            );
            forge.public_repo = Some(state.repo.clone());
            forge.lane_probe = Some(key);
            let error = crate::repo_lock::WaitPolicy::immediate()
                .scope(land_with(&mut state, &url, &forge))
                .await
                .unwrap_err();
            assert!(error.is::<crate::repo_lock::ResourceBlocked>());
            assert!(forge.calls().is_empty(), "queued before final sync");
            assert_eq!(state.land_sync_attempts, 0);
            assert_eq!(git::rev_parse(&state.repo, "HEAD").await.unwrap(), old);
            drop(held);

            land_with(&mut state, &url, &forge).await.unwrap();
            assert!(
                forge.calls().contains(&"poll"),
                "integrated CI was polled under the lane"
            );
            assert!(state.parked);
            let head = state.pr_pushed_head.as_ref().unwrap();
            assert_ne!(head, &old);
            assert_eq!(state.land_sync_attempts, 1);
            assert_eq!(state.gate_head.as_ref(), Some(head));
            assert_eq!(state.land_approval.as_ref().unwrap().head, *head);
            assert!(forge.argvs().is_empty(), "owner has not approved this head");
            let _released = crate::repo_lock::WaitPolicy::immediate()
                .scope(lane_grant(&holder))
                .await
                .expect("parked owner question releases the lane");
        }
    }

    #[tokio::test]
    async fn a_contended_resume_disarm_is_a_resource_block_not_a_landing_failure() {
        let mut state = landing_state();
        track_pr(&mut state);
        state.land_armed_head = Some("a".into());
        let url = state.pr.as_ref().unwrap().url.clone();
        let mut holder = landing_state();
        track_pr(&mut holder);
        let held = lane_grant(&holder).await.unwrap();
        let forge = Scripted::new(
            vec![seen("a", Checks::Green, "CLEAN", false)],
            vec![(true, ""), (true, "")],
        );
        let repo = state.repo.clone();
        let direct_error = crate::repo_lock::WaitPolicy::immediate()
            .scope(disarm(&forge, &mut state, &repo, 42))
            .await
            .unwrap_err();
        assert!(direct_error.is::<crate::repo_lock::ResourceBlocked>());
        let error = crate::repo_lock::WaitPolicy::immediate()
            .scope(land_with(&mut state, &url, &forge))
            .await
            .unwrap_err();
        assert!(error.is::<crate::repo_lock::ResourceBlocked>());
        assert!(state.merge.is_none());
        assert_eq!(state.land_armed_head.as_deref(), Some("a"));
        assert!(forge.calls().is_empty());
        drop(held);
        land_with(&mut state, &url, &forge).await.unwrap();
        assert_eq!(state.status, RunStatus::Merged);
        assert!(forge.argvs()[0].iter().any(|arg| arg == "--disable-auto"));
    }

    #[tokio::test]
    async fn an_unconfirmed_submission_is_observed_never_replayed_and_quarantines_its_lane() {
        let mut state = landing_state();
        track_pr(&mut state);
        let url = state.pr.as_ref().unwrap().url.clone();
        let key = lane_key(&state).await;
        let home = lane_home();
        let grant = crate::landing_lane::acquire(
            &home,
            &key,
            &state.id,
            &crate::landing_lane::Wait::standard(),
        )
        .await
        .unwrap();
        // A crash after the receipt and before the answer leaves exactly this.
        grant
            .begin_receipt_at(&merge_op(&state, "a"), &url, "a", &state.base_branch, 1_000)
            .unwrap();
        drop(grant);
        let forge = Scripted::new(vec![seen("b", Checks::Green, "BEHIND", false)], vec![]);
        land_with(&mut state, &url, &forge).await.unwrap();
        assert!(!forge.calls().contains(&"merge"), "{:?}", forge.calls());
        assert_ne!(state.status, RunStatus::Merged);
        assert!(crate::landing_lane::quarantined(&home, &key));
    }

    #[tokio::test]
    async fn landing_refuses_unfinished_instruction_revision_before_observing_pr() {
        let mut state = landing_state();
        let url = "https://github.com/o/r/pull/42";
        crate::instruction_revision_control::adopt_into_run(
            &mut state,
            "cli/revision",
            "revision-repair",
            "revised task",
            1,
            "a",
            url,
        );
        for phase in [
            crate::run::MergeRepairPhase::Requested,
            crate::run::MergeRepairPhase::Fixing,
            crate::run::MergeRepairPhase::Reviewing,
            crate::run::MergeRepairPhase::Failed,
        ] {
            state.merge_repairs[0].phase = phase;
            let forge = Scripted::new(
                vec![seen("a", Checks::Green, "CLEAN", false)],
                vec![(true, "")],
            );
            let error = land_with(&mut state, url, &forge).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("instruction revision repair did not complete")
            );
            assert!(forge.calls().is_empty());
            assert!(state.land_approval.is_none());
        }
        state.merge_repairs[0].phase = crate::run::MergeRepairPhase::Complete;
        assert!(state.unfinished_instruction_revision().is_none());
    }

    #[tokio::test]
    async fn a_successful_merge_command_that_only_queued_is_not_a_merge() {
        let mut state = landing_state();
        track_pr(&mut state);
        let url = state.pr.as_ref().unwrap().url.clone();
        let grant = lane_grant(&state).await.unwrap();
        let op = merge_op(&state, "a");
        let forge = Scripted::new(
            vec![seen("a", Checks::Green, "CLEAN", false)],
            vec![(true, "")],
        );
        *forge.queued.lock().unwrap() = true;
        land_with(&mut state, &url, &forge).await.unwrap();
        assert_ne!(state.status, RunStatus::Merged);
        assert_eq!(forge.argvs().len(), 1);
        let receipt = grant
            .receipt(&op)
            .unwrap()
            .expect("accepted request remains durable");
        assert_eq!(receipt.state, crate::landing_lane::ReceiptState::Accepted);
        assert!(
            forge.calls().iter().filter(|&&call| call == "poll").count()
                >= (WAIT_CEILING.as_secs() / POLL.as_secs()) as usize
        );
        drop(grant);
        assert!(crate::landing_lane::quarantined(
            &lane_home(),
            &lane_key(&state).await
        ));
    }

    #[tokio::test]
    async fn accepted_merge_queue_can_finish_after_more_than_five_polls() {
        let mut state = landing_state();
        track_pr(&mut state);
        let url = state.pr.as_ref().unwrap().url.clone();
        let mut views = vec![seen("a", Checks::Green, "CLEAN", false); 12];
        let mut terminal = seen("a", Checks::Green, "CLEAN", false);
        terminal.pr.state = PrLifecycle::Merged;
        views.push(terminal);
        let forge = Scripted::new(views, vec![(true, "")]);
        *forge.queued.lock().unwrap() = true;
        land_with(&mut state, &url, &forge).await.unwrap();
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(forge.argvs().len(), 1);
        assert!(forge.calls().iter().filter(|&&call| call == "poll").count() > 5);
        assert!(!crate::landing_lane::quarantined(
            &lane_home(),
            &lane_key(&state).await
        ));
    }

    #[tokio::test]
    async fn a_nonzero_merge_with_readable_open_pr_is_not_a_refusal_or_replayed() {
        let mut state = landing_state();
        track_pr(&mut state);
        let url = state.pr.as_ref().unwrap().url.clone();
        let grant = lane_grant(&state).await.unwrap();
        let op = merge_op(&state, "a");
        let forge = Scripted::new(
            vec![
                seen("a", Checks::Green, "CLEAN", false),
                seen("a", Checks::Green, "CLEAN", false),
                seen("b", Checks::Green, "BEHIND", false),
            ],
            vec![(false, "connection reset by peer")],
        );
        land_with(&mut state, &url, &forge).await.unwrap();
        assert_eq!(forge.argvs().len(), 1);
        assert_eq!(
            state.land_sync_attempts, 0,
            "must not rebase an uncertain submission"
        );
        assert_eq!(state.status, RunStatus::Blocked);
        assert!(grant.receipt(&op).unwrap().is_some());
        drop(grant);
        assert!(crate::landing_lane::quarantined(
            &lane_home(),
            &lane_key(&state).await
        ));
    }

    #[tokio::test]
    async fn a_resumed_receipt_is_reconciled_without_repair_or_merge_even_on_a_moved_head() {
        let mut state = landing_state();
        track_pr(&mut state);
        state.land_sync_pending = true;
        let url = state.pr.as_ref().unwrap().url.clone();
        let grant = lane_grant(&state).await.unwrap();
        let op = merge_op(&state, "a");
        grant
            .begin_receipt_at(&op, &url, "a", &state.base_branch, 1_000)
            .unwrap();
        drop(grant);
        let mut terminal = seen("a", Checks::Green, "UNKNOWN", false);
        terminal.pr.state = PrLifecycle::Merged;
        let forge = Scripted::new(
            vec![seen("b", Checks::Pending, "BEHIND", false), terminal],
            vec![],
        );
        land_with(&mut state, &url, &forge).await.unwrap();
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(state.pr_merged_head.as_deref(), Some("a"));
        assert_eq!(state.land_sync_attempts, 0);
        assert!(forge.argvs().is_empty());
        let grant = lane_grant(&state).await.unwrap();
        assert!(grant.receipt(&op).unwrap().is_none());
    }

    #[tokio::test]
    async fn an_unreadable_forge_after_a_merge_command_is_not_a_confirmation() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![seen("a", Checks::Green, "CLEAN", false)],
            std::iter::repeat_n((true, ""), 100).collect(),
        );
        *forge.unreadable_after_merge.lock().unwrap() = true;
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .ok();
        assert_ne!(state.status, RunStatus::Merged);
    }

    #[tokio::test]
    async fn a_task_public_head_is_awaited_on_land_entry() {
        let mut state = landing_state();
        state.pr_head = Some("magi/task-abcd-1234".into());
        state.pr_pushed_head = Some("new".into());
        let forge = Scripted::new(
            vec![
                seen("old", Checks::Green, "CLEAN", false),
                seen("new", Checks::Green, "CLEAN", false),
            ],
            vec![(true, "")],
        );
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        assert_eq!(
            forge.calls(),
            ["view", "poll", "view", "view", "merge", "view"]
        );
        assert_eq!(state.status, RunStatus::Merged);
    }

    #[tokio::test]
    async fn a_superseded_public_head_owner_cannot_reenter_land() {
        let mut state = landing_state();
        state.pr_taken_over_by = Some("next".into());
        let forge = Scripted::new(vec![seen("a", Checks::Green, "CLEAN", false)], vec![]);
        assert!(
            land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
                .await
                .is_err()
        );
        assert!(forge.calls().is_empty());
    }

    #[tokio::test]
    async fn after_a_pushed_fix_no_merge_is_tried_until_the_head_matches() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                seen("old", Checks::Green, "CLEAN", true),
                // The forge has not moved to the new head yet: still green.
                seen("old", Checks::Green, "CLEAN", true),
                seen("new", Checks::Pending, "BLOCKED", true),
                seen("new", Checks::Green, "CLEAN", true),
            ],
            vec![(true, "")],
        );
        *forge.fix.lock().unwrap() = Some(Fixed::Committed {
            head: "NEW".to_owned(),
        });
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        assert_eq!(
            forge.calls(),
            [
                "view", "fix", "poll", "view", "poll", "view", "poll", "view", "view", "merge",
                "view"
            ]
        );
        assert_eq!(state.status, RunStatus::Merged);
    }

    #[tokio::test]
    async fn a_head_that_never_arrives_stops_naming_both_commits() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                seen("old", Checks::Green, "CLEAN", true),
                seen("someone-elses", Checks::Green, "CLEAN", true),
            ],
            vec![],
        );
        *forge.fix.lock().unwrap() = Some(Fixed::Committed {
            head: "mine".to_owned(),
        });
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        assert!(!forge.calls().contains(&"merge"));
        let why = state.merge.as_ref().unwrap().detail.clone();
        assert!(
            why.contains("mine") && why.contains("someone-elses"),
            "{why}"
        );
        assert_eq!(state.status, RunStatus::Blocked);
    }

    #[tokio::test]
    async fn a_policy_refusal_while_checks_run_waits_and_then_merges() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                seen("a", Checks::Green, "CLEAN", false),
                seen("a", Checks::Green, "CLEAN", false),
                seen("a", Checks::Pending, "BLOCKED", false),
                seen("a", Checks::Pending, "BLOCKED", false),
                seen("a", Checks::Green, "CLEAN", false),
            ],
            vec![(false, REFUSED), (true, "")],
        );
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        assert_eq!(
            forge.calls(),
            [
                "view", "view", "merge", "view", "poll", "view", "poll", "view", "view", "merge",
                "view"
            ]
        );
        assert_eq!(state.status, RunStatus::Merged);
    }

    #[tokio::test]
    async fn a_refusal_that_outlives_settled_checks_stops_with_the_merge_state() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                seen("a", Checks::Green, "CLEAN", false),
                seen("a", Checks::Green, "BLOCKED", false),
            ],
            vec![(false, REFUSED), (false, REFUSED)],
        );
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        // One re-look is allowed for the forge's own lag, then it is final.
        assert_eq!(forge.calls().iter().filter(|c| **c == "merge").count(), 2);
        let why = state.merge.as_ref().unwrap().detail.clone();
        assert!(
            why.contains("policy prohibits") && why.contains("BLOCKED") && why.contains("refused"),
            "{why}"
        );
        assert_eq!(state.status, RunStatus::Blocked);
    }

    #[test]
    fn a_decision_is_bound_to_a_head_only_when_every_signal_agrees() {
        assert_eq!(bound_head("abc", "abc", None), Some("abc"));
        assert_eq!(bound_head("abc", "ABC", Some("abc")), Some("abc"));
        // The pull request is still on the commit before the push.
        assert_eq!(bound_head("old", "old", Some("new")), None);
        // The checks are the previous commit's.
        assert_eq!(bound_head("new", "old", Some("new")), None);
        assert_eq!(bound_head("new", "old", None), None);
        // Nothing readable.
        assert_eq!(bound_head("", "", None), None);
        assert_eq!(bound_head("", "", Some("new")), None);
        assert_eq!(bound_head("abc", "", None), None);
    }

    fn view_json(head: &str) -> String {
        format!(
            r#"{{"url":"https://github.com/o/r/pull/42","number":42,"state":"OPEN",
            "title":"t","headRefOid":"{head}","mergeStateStatus":"CLEAN",
            "reviews":[],"comments":[]}}"#
        )
    }

    fn node_json(oid: &str, check: &str, has_next: bool) -> String {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"commits":{{"nodes":[{{"commit":
            {{"oid":"{oid}","statusCheckRollup":{{"contexts":{{"pageInfo":{{"hasNextPage":{has_next}}},
            "nodes":[{{"__typename":"CheckRun","name":"ci","status":"COMPLETED",
            "conclusion":"{check}","detailsUrl":"https://example.test/1"}}]}}}}}}}}]}}}}}}}}}}"#
        )
    }

    #[test]
    fn rollup_is_bound_to_the_commit_in_the_same_node() {
        // The view already points at the new head, but the node still answers
        // for the old commit with its red check: the head stays unbound.
        let s = seen_from(&view_json("new"), Some(&node_json("old", "FAILURE", false))).unwrap();
        assert_eq!(s.rollup_head, "old");
        assert_eq!(s.pr.checks, Checks::Red);
        assert_eq!(bound_head(&s.head, &s.rollup_head, Some("new")), None);
        assert_eq!(s.failing_urls.len(), 1);
    }

    #[test]
    fn checks_come_from_the_node_not_the_view() {
        let view = view_json("new").replace(
            r#""reviews""#,
            r#""statusCheckRollup":[{"name":"ci","status":"COMPLETED","conclusion":"FAILURE"}],"reviews""#,
        );
        let s = seen_from(&view, Some(&node_json("new", "SUCCESS", false))).unwrap();
        assert_eq!(s.pr.checks, Checks::Green);
        assert!(s.pr.failing.is_empty());
        assert_eq!(
            bound_head(&s.head, &s.rollup_head, Some("new")),
            Some("new")
        );
    }

    #[test]
    fn an_unreadable_or_paged_node_leaves_the_head_unbound() {
        for node in [
            None,
            Some("not json".to_owned()),
            Some(r#"{"errors":[{"message":"x"}]}"#.to_owned()),
            Some(node_json("new", "SUCCESS", true)),
        ] {
            let s = seen_from(&view_json("new"), node.as_deref()).unwrap();
            assert!(s.rollup_head.is_empty());
            assert_eq!(s.pr.checks, Checks::Unknown);
            assert_eq!(bound_head(&s.head, &s.rollup_head, None), None);
        }
    }

    #[test]
    fn the_merge_command_is_pinned_to_the_observed_head() {
        let argv = merge_argv_at(7, "feat: x", "deadbeef");
        let at = argv
            .iter()
            .position(|a| a == "--match-head-commit")
            .unwrap();
        assert_eq!(argv[at + 1], "deadbeef");
    }

    #[tokio::test]
    async fn stale_checks_after_a_fix_push_never_reach_a_merge() {
        let mut state = landing_state();
        // The pull request is on the pushed head but the rollup is still the
        // previous commit's red, non-required result.
        let mut stale = seen("new", Checks::Red, "CLEAN", false);
        stale.rollup_head = "old".to_owned();
        let forge = Scripted::new(
            vec![seen("old", Checks::Green, "CLEAN", true), stale],
            vec![],
        );
        *forge.fix.lock().unwrap() = Some(Fixed::Committed {
            head: "new".to_owned(),
        });
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        assert!(!forge.calls().contains(&"merge"));
        assert_eq!(state.status, RunStatus::Blocked);
        let why = state.merge.as_ref().unwrap().detail.clone();
        assert!(why.contains("new") && why.contains("old"), "{why}");
    }

    #[test]
    fn a_refusal_read_against_another_commits_checks_is_pending() {
        let mut after = seen("a", Checks::Green, "BLOCKED", false);
        after.rollup_head = "old".to_owned();
        assert_eq!(
            classify_refusal(Some(&after), true, "a", CiExpectation::Expected),
            Refused::Pending
        );
    }

    #[tokio::test]
    async fn absent_ci_empty_rollup_reaches_approval_then_merges_on_the_approved_head() {
        let mut state = landing_state();
        state.config.merge.ci = crate::config::MergeCi::None;
        state.config.graph.land_approval = true;
        let forge = Scripted::new(
            vec![seen("a", Checks::Unknown, "CLEAN", false)],
            vec![(true, "")],
        );
        land_with(&mut state, URL, &forge).await.unwrap();
        assert!(state.parked);
        assert_eq!(forge.calls(), ["view"]);
        let store = ask::Questions::open();
        let mut q = store
            .get(&state.land_approval.as_ref().unwrap().question)
            .unwrap();
        q.answer(ask::Answer::Choice(APPROVE.to_owned())).unwrap();
        store.put(&mut q).unwrap();

        land_with(&mut state, URL, &forge).await.unwrap();
        assert_eq!(forge.calls(), ["view", "view", "view", "merge", "view"]);
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(
            value_of(&forge.argvs()[0], "--match-head-commit"),
            Some("a")
        );
    }

    #[tokio::test]
    async fn absent_ci_ignores_failed_workflow_runs_without_rerunning_them() {
        let mut state = landing_state();
        state.config.merge.ci = crate::config::MergeCi::None;
        let forge = Scripted::new(vec![red("a", Some("7"))], vec![(true, "")]);
        land_with(&mut state, URL, &forge).await.unwrap();
        assert!(forge.reruns.lock().unwrap().is_empty());
        assert_eq!(forge.calls(), ["view", "view", "merge", "view"]);
        assert_eq!(state.status, RunStatus::Merged);
    }

    #[test]
    fn absent_ci_still_requires_a_readable_matching_head_and_resolved_comments() {
        let shown = BTreeSet::new();
        let guard = |s: Option<&Seen>| {
            direct_merge_is_safe(s, "a", &shown, 0, 4, Duration::ZERO, CiExpectation::Absent)
        };
        let mut fresh = seen("a", Checks::Unknown, "CLEAN", false);
        assert!(guard(Some(&fresh)));
        assert!(!guard(None));
        fresh.rollup_head = "old".to_owned();
        assert!(!guard(Some(&fresh)));
        fresh.rollup_head = "a".to_owned();
        fresh.head = "b".to_owned();
        assert!(!guard(Some(&fresh)));
        assert!(!guard(Some(&seen("a", Checks::Unknown, "CLEAN", true))));
        assert!(!guard(Some(&seen("a", Checks::Unknown, "DIRTY", false))));
    }

    #[test]
    fn absent_ci_refusal_does_not_wait_for_third_party_checks() {
        for checks in [Checks::Unknown, Checks::Pending, Checks::Red, Checks::Green] {
            let after = seen("a", checks, "BLOCKED", false);
            assert_eq!(
                classify_refusal(Some(&after), false, "a", CiExpectation::Absent),
                Refused::Recheck
            );
            assert_eq!(
                classify_refusal(Some(&after), true, "a", CiExpectation::Absent),
                Refused::Final
            );
        }
    }

    #[tokio::test]
    async fn a_matching_head_with_red_non_required_checks_still_merges() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![seen("a", Checks::Red, "CLEAN", false)],
            vec![(true, "")],
        );
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        assert_eq!(forge.calls(), ["view", "view", "merge", "view"]);
        assert_eq!(state.status, RunStatus::Merged);
    }

    #[tokio::test]
    async fn a_merge_refused_because_the_head_moved_looks_again_instead_of_failing() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                seen("a", Checks::Green, "CLEAN", false),
                seen("a", Checks::Green, "CLEAN", false),
                // Re-viewed after the refusal: someone pushed.
                seen("b", Checks::Green, "BLOCKED", false),
                seen("b", Checks::Green, "CLEAN", false),
            ],
            vec![
                (
                    false,
                    "GraphQL: Head sha was modified. Review and try the merge again. (mergePullRequest)",
                ),
                (true, ""),
            ],
        );
        land_with(&mut state, "https://github.com/o/r/pull/42", &forge)
            .await
            .unwrap();
        assert_eq!(
            forge.calls(),
            [
                "view", "view", "merge", "view", "poll", "view", "view", "merge", "view"
            ]
        );
        assert_eq!(state.status, RunStatus::Merged);
    }

    fn merged_view(head: &str) -> Seen {
        let mut m = seen(head, Checks::Green, "CLEAN", false);
        m.pr.state = PrLifecycle::Merged;
        m
    }

    fn has(argv: &[String], flag: &str) -> bool {
        argv.iter().any(|a| a == flag)
    }

    fn value_of<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
        let at = argv.iter().position(|a| a == flag)?;
        argv.get(at + 1).map(String::as_str)
    }

    const URL: &str = "https://github.com/o/r/pull/42";

    #[tokio::test]
    async fn the_merge_step_merges_directly_on_the_observed_head_and_never_arms() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                seen("abc", Checks::Green, "CLEAN", false),
                seen("abc", Checks::Green, "CLEAN", false),
            ],
            vec![(true, "")],
        );
        land_with(&mut state, URL, &forge).await.unwrap();
        assert_eq!(forge.calls(), ["view", "view", "merge", "view"]);
        let argv = &forge.argvs()[0];
        assert!(has(argv, "--squash") && has(argv, "--subject"));
        assert!(!has(argv, "--auto") && !has(argv, "--admin"));
        assert_eq!(value_of(argv, "--match-head-commit"), Some("abc"));
        assert_eq!(state.status, RunStatus::Merged);
        assert!(state.land_armed_head.is_none());
    }

    #[tokio::test]
    async fn a_resume_disables_an_arm_left_by_an_older_build_before_merging() {
        let mut state = landing_state();
        state.land_armed_head = Some("a".to_owned());
        let forge = Scripted::new(
            vec![seen("a", Checks::Green, "CLEAN", false)],
            vec![(true, ""), (true, "")],
        );
        land_with(&mut state, URL, &forge).await.unwrap();
        let argvs = forge.argvs();
        assert!(has(&argvs[0], "--disable-auto"));
        assert!(!has(&argvs[1], "--auto"));
        assert_eq!(value_of(&argvs[1], "--match-head-commit"), Some("a"));
        assert_eq!(state.status, RunStatus::Merged);
        assert!(state.land_armed_head.is_none());
    }

    #[tokio::test]
    async fn an_approval_never_carries_over_to_a_new_head() {
        crate::run::pin_test_home();
        let mut state = run_state();
        state.config.graph.land_approval = true;
        let pr = green_pr();
        let store = ask::Questions::open();

        approval_gate(&mut state, &pr, "feat: x", None, "aaa")
            .await
            .unwrap();
        let mut q = store
            .list()
            .into_iter()
            .find(|q| q.run == state.id)
            .unwrap();
        q.answer(ask::Answer::Choice(APPROVE.to_owned())).unwrap();
        store.put(&mut q).unwrap();
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "AAA")
                .await
                .unwrap(),
            ApprovalGate::Approved,
            "the same head keeps its approval"
        );

        // A new head is a new question, not the old word.
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "bbb")
                .await
                .unwrap(),
            ApprovalGate::Pending
        );
        let all: Vec<_> = store
            .list()
            .into_iter()
            .filter(|q| q.run == state.id)
            .collect();
        assert_eq!(all.len(), 2);

        // A question recorded before heads were tracked is not reused either.
        state.land_approval = None;
        assert_eq!(
            approval_gate(&mut state, &pr, "feat: x", None, "bbb")
                .await
                .unwrap(),
            ApprovalGate::Pending
        );
        let open = store
            .list()
            .into_iter()
            .filter(|q| q.run == state.id && q.status.open())
            .count();
        assert_eq!(open, 1, "the superseded question was retired");
    }

    #[tokio::test]
    async fn the_merge_is_bound_to_the_head_it_was_decided_on() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                seen("a", Checks::Green, "CLEAN", false),
                // The fresh read before the merge: someone pushed.
                seen("b", Checks::Green, "CLEAN", false),
            ],
            vec![(true, "")],
        );
        land_with(&mut state, URL, &forge).await.unwrap();
        let argvs = forge.argvs();
        assert_eq!(argvs.len(), 1, "no merge was tried on the moved head");
        assert!(!has(&argvs[0], "--auto"));
        assert_eq!(value_of(&argvs[0], "--match-head-commit"), Some("b"));
        assert_eq!(state.status, RunStatus::Merged);
    }

    fn passing(label: &str) -> CheckInfo {
        CheckInfo {
            label: label.to_owned(),
            verdict: Verdict::Pass,
            required: Some(false),
            run: None,
        }
    }

    fn failing(label: &str, run: Option<&str>) -> (String, Option<String>) {
        (label.to_owned(), run.map(str::to_owned))
    }

    fn reran(head: &str, runs: &[(&str, i64)]) -> LandReruns {
        LandReruns {
            head: head.to_owned(),
            runs: runs.iter().map(|(r, at)| ((*r).to_owned(), *at)).collect(),
        }
    }

    #[test]
    fn a_failed_run_is_rerun_once_then_waited_on_then_left_to_the_fixer() {
        let f = [failing("test (macos)", Some("7"))];
        assert_eq!(
            rerun_step(&f, None, "h", 100),
            RerunStep::Rerun(vec!["7".to_owned()])
        );
        let rec = reran("h", &[("7", 100)]);
        let grace = crate::release_watch::RERUN_GRACE;
        assert_eq!(
            rerun_step(&f, Some(&rec), "h", 100 + grace - 1),
            RerunStep::Grace
        );
        assert_eq!(rerun_step(&f, Some(&rec), "h", 100 + grace), RerunStep::Fix);
    }

    #[test]
    fn a_failure_without_a_run_id_goes_to_the_fixer() {
        let f = [failing("a", Some("7")), failing("ci/external", None)];
        assert_eq!(rerun_step(&f, None, "h", 0), RerunStep::Fix);
        assert_eq!(rerun_step(&[], None, "h", 0), RerunStep::Fix);
    }

    #[test]
    fn a_moved_head_forgets_the_reruns() {
        let f = [failing("a", Some("7"))];
        let rec = reran("old", &[("7", 100)]);
        assert_eq!(
            rerun_step(&f, Some(&rec), "new", 101),
            RerunStep::Rerun(vec!["7".to_owned()])
        );
    }

    #[test]
    fn only_unrerun_runs_are_rerun_and_duplicates_collapse() {
        let f = [
            failing("a", Some("7")),
            failing("b", Some("7")),
            failing("c", Some("8")),
        ];
        assert_eq!(
            rerun_step(&f, None, "h", 0),
            RerunStep::Rerun(vec!["7".to_owned(), "8".to_owned()])
        );
        let rec = reran("h", &[("7", 0)]);
        assert_eq!(
            rerun_step(&f, Some(&rec), "h", 1),
            RerunStep::Rerun(vec!["8".to_owned()])
        );
    }

    #[test]
    fn only_blocking_failures_are_candidates_for_a_rerun() {
        let check = |label: &str, verdict, required, run: &str| CheckInfo {
            label: label.to_owned(),
            verdict,
            required,
            run: Some(run.to_owned()),
        };
        let got = rerunnable(&[
            check("passed", Verdict::Pass, Some(true), "1"),
            check("optional", Verdict::Fail, Some(false), "2"),
            check("required", Verdict::Fail, Some(true), "3"),
            check("unknown", Verdict::Fail, None, "4"),
        ]);
        let labels: Vec<_> = got.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["required", "unknown"]);
    }

    fn unrelated_ci_fixture() -> CiEvidence {
        let failure = CiFailure {
            path: "tests/web_render.rs".into(),
            start_line: 42,
            end_line: 42,
            title: "question_identity_disclosure_copy_and_live_updates".into(),
            message: "assertion failed".into(),
        };
        CiEvidence {
            head: "a".into(),
            base: "base-sha".into(),
            changed: vec![
                "AGENTS.md".into(),
                "src/talk.rs".into(),
                "tests/consult_investigation.rs".into(),
            ],
            checks: vec![CiCheckEvidence {
                label: "coverage".into(),
                head_check: 70,
                base_check: 60,
                app: 1,
                run: "7".into(),
                base_run: "6".into(),
                head_failures: vec![failure.clone()],
                base_failures: vec![failure],
                rerun_exhausted: true,
            }],
        }
    }

    #[test]
    fn unrelated_ci_requires_complete_structural_evidence_for_every_failure() {
        let good = unrelated_ci_fixture();
        let red = vec!["coverage".into()];
        assert!(good.unrelated("a", &red));
        assert!(!good.unrelated("another-head", &red));
        assert!(!good.unrelated("a", &["coverage".into(), "test".into()]));
        assert!(!good.unrelated("a", &[]));
        for mutation in 0..8 {
            let mut bad = good.clone();
            match mutation {
                0 => bad.checks[0].rerun_exhausted = false,
                1 => bad.checks[0].base_failures.clear(),
                2 => bad.checks[0].head_failures.clear(),
                3 => bad.changed.push("tests/web_render.rs".into()),
                4 => bad.changed.push(".github/workflows/ci.yml".into()),
                5 => bad.checks[0].base_failures[0].message = "different failure".into(),
                6 => bad.checks.push(bad.checks[0].clone()),
                _ => bad.base.clear(),
            }
            assert!(!bad.unrelated("a", &red), "mutation {mutation}");
        }
    }

    #[test]
    fn red_unknown_merge_state_waits_before_repair_but_never_implies_merge() {
        let pr = seen("a", Checks::Red, "UNKNOWN", false).pr;
        assert_eq!(decide(&pr, 0, 2, Duration::ZERO), Step::Wait);
        assert!(matches!(decide(&pr, 0, 2, CHECKS_GRACE), Step::Fix { .. }));
        assert!(matches!(
            decide(&pr, 2, 2, CHECKS_GRACE),
            Step::GiveUp { .. }
        ));
        let optional = CheckInfo {
            label: "coverage".into(),
            verdict: Verdict::Fail,
            required: Some(false),
            run: Some("7".into()),
        };
        assert!(rerunnable_with(std::slice::from_ref(&optional), false).is_empty());
        assert_eq!(
            rerunnable_with(&[optional], true),
            vec![("coverage".into(), Some("7".into()))]
        );
    }

    #[tokio::test]
    async fn unrelated_ci_after_a_comment_round_does_not_charge_a_no_commit_stop() {
        let mut state = landing_state();
        let mut red = coverage_unknown();
        red.pr = seen("a", Checks::Red, "BLOCKED", true).pr;
        red.pr.failing = vec!["coverage".into()];
        let forge = Scripted::new(vec![red], vec![]);
        *forge.evidence.lock().unwrap() = Some(unrelated_ci_fixture());
        *forge.fix.lock().unwrap() = Some(Fixed::Declined);
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert!(forge.calls().contains(&"fix"));
        assert!(state.land_unrelated.is_some());
        assert!(state.parked);
        assert!(
            !state
                .events
                .iter()
                .any(|e| e.message.contains("fixer produced no commit"))
        );
    }

    fn coverage_unknown() -> Seen {
        let mut s = red("a", Some("7"));
        s.pr.blocking = Blocking::Unsaid;
        s.merge_state = "UNKNOWN".into();
        s.pr.failing = vec!["coverage".into()];
        s.contexts[0].label = "coverage".into();
        s.contexts[0].required = Some(false);
        s
    }

    #[tokio::test]
    async fn run_196c_unknown_then_unstable_does_not_spend_a_fix_round() {
        let mut state = landing_state();
        let unknown = coverage_unknown();
        let mut unstable = unknown.clone();
        unstable.pr.blocking = Blocking::of("UNSTABLE");
        unstable.merge_state = "UNSTABLE".into();
        let forge = Scripted::new(vec![unknown, unstable], vec![(true, "")]);
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert!(!forge.calls().contains(&"fix"));
        assert!(!forge.calls().contains(&"rerun"));
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(state.pr.unwrap().round, 0);
    }

    #[tokio::test]
    async fn run_196c_persistent_unknown_reruns_optional_once_then_parks_with_evidence() {
        let mut state = landing_state();
        let forge = Scripted::new(vec![coverage_unknown()], vec![]);
        *forge.evidence.lock().unwrap() = Some(unrelated_ci_fixture());
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(*forge.reruns.lock().unwrap(), ["7"]);
        assert!(!forge.calls().contains(&"fix"));
        assert!(state.parked);
        assert_eq!(state.status, RunStatus::Landing);
        assert_eq!(state.pr.as_ref().unwrap().round, 0);
        let hold = state.land_unrelated.as_ref().unwrap();
        let q = ask::Questions::open().get(&hold.question).unwrap();
        assert!(
            q.actions
                .values()
                .any(|a| matches!(a, ask::ChoiceAction::Resume { .. }))
        );
        assert!(
            state
                .events
                .iter()
                .any(|e| e.message.contains("[ci-unrelated]") && e.message.contains("base-sha"))
        );
        let first = state.land_unsaid.clone();
        // A resume on this head neither extends UNKNOWN grace nor reruns 7.
        state.parked = false;
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(state.land_unsaid, first);
        assert_eq!(*forge.reruns.lock().unwrap(), ["7"]);
    }

    fn red(head: &str, run: Option<&str>) -> Seen {
        let mut s = seen(head, Checks::Red, "BLOCKED", false);
        s.pr.failing = vec!["test (macos)".to_owned()];
        s.contexts = vec![CheckInfo {
            label: "test (macos)".to_owned(),
            verdict: Verdict::Fail,
            required: Some(true),
            run: run.map(str::to_owned),
        }];
        s
    }

    const RERUN_PR: &str = "https://github.com/o/r/pull/42";

    #[tokio::test]
    async fn a_flaky_red_check_is_rerun_without_a_fix_round_and_then_merges() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                red("a", Some("7")),
                seen("a", Checks::Pending, "BLOCKED", false),
                seen("a", Checks::Green, "CLEAN", false),
            ],
            vec![(true, "")],
        );
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(*forge.reruns.lock().unwrap(), ["7"]);
        assert!(!forge.calls().contains(&"fix"));
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(state.pr.as_ref().unwrap().round, 0);
        let argvs = forge.argvs();
        assert_eq!(value_of(&argvs[0], "--match-head-commit"), Some("a"));
        assert!(
            state
                .events
                .iter()
                .any(|e| e.message.contains("test (macos)") && e.message.contains("run 7"))
        );
    }

    #[tokio::test]
    async fn still_red_after_the_grace_goes_to_the_fixer_and_a_run_is_not_rerun_twice() {
        let mut state = landing_state();
        let forge = Scripted::new(
            vec![
                red("a", Some("7")),
                seen("a", Checks::Green, "CLEAN", false),
            ],
            vec![(true, "")],
        );
        *forge.fix.lock().unwrap() = Some(Fixed::Declined);
        // The red view repeats for the grace, then the fixer is asked once.
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(forge.reruns.lock().unwrap().len(), 1);
        let calls = forge.calls();
        let rerun_at = calls.iter().position(|c| *c == "rerun").unwrap();
        let fix_at = calls.iter().position(|c| *c == "fix");
        assert!(fix_at.is_none_or(|f| f > rerun_at));
    }

    #[tokio::test]
    async fn a_failed_run_is_rerun_while_another_run_is_still_pending() {
        let mut state = landing_state();
        let mut v = red("a", Some("7"));
        v.pr.checks = Checks::Pending;
        v.contexts.push(CheckInfo {
            label: "slow".to_owned(),
            verdict: Verdict::Pending,
            required: Some(true),
            run: Some("8".to_owned()),
        });
        let forge = Scripted::new(
            vec![v, seen("a", Checks::Green, "CLEAN", false)],
            vec![(true, "")],
        );
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(*forge.reruns.lock().unwrap(), ["7"]);
        assert_eq!(state.status, RunStatus::Merged);
    }

    #[test]
    fn a_run_with_a_job_still_going_is_not_rerun_yet() {
        let mut v = red("a", Some("7"));
        v.contexts.push(CheckInfo {
            label: "same run, still going".to_owned(),
            verdict: Verdict::Pending,
            required: Some(true),
            run: Some("7".to_owned()),
        });
        assert!(rerunnable(&v.contexts).is_empty());
    }

    #[tokio::test]
    async fn the_rerun_is_made_even_when_the_fix_budget_is_spent() {
        let mut state = landing_state();
        state.config.graph.land_rounds = 0;
        let forge = Scripted::new(
            vec![
                red("a", Some("7")),
                seen("a", Checks::Green, "CLEAN", false),
            ],
            vec![(true, "")],
        );
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(*forge.reruns.lock().unwrap(), ["7"]);
        assert_eq!(state.status, RunStatus::Merged);
        assert!(!forge.calls().contains(&"fix"));
        assert_eq!(state.pr.as_ref().unwrap().round, 0);
    }

    #[tokio::test]
    async fn a_deferred_landing_fix_keeps_its_round_for_resume() {
        let mut state = landing_state();
        state.config.graph.land_rounds = 1;
        let forge = Scripted::new(vec![seen("a", Checks::Green, "CLEAN", true)], vec![]);
        *forge.fix.lock().unwrap() = Some(Fixed::Deferred);
        let pr = land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(pr.state, PrLifecycle::Open);
        assert_eq!(state.status, RunStatus::Blocked);
        assert_eq!(state.pr.as_ref().unwrap().round, 0);
        assert!(
            state.merge_decision.is_none(),
            "no ordinary failure handoff"
        );
        assert!(forge.argvs().is_empty(), "no merge on outage");

        let recovered = Scripted::new(
            vec![
                seen("a", Checks::Green, "CLEAN", true),
                seen("b", Checks::Green, "CLEAN", false),
            ],
            vec![(true, "")],
        );
        *recovered.fix.lock().unwrap() = Some(Fixed::Committed { head: "b".into() });
        land_with(&mut state, RERUN_PR, &recovered).await.unwrap();
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(state.pr.as_ref().unwrap().round, 1);
        assert_eq!(recovered.calls().iter().filter(|c| **c == "fix").count(), 1);
    }

    #[tokio::test]
    async fn the_last_fix_rounds_new_head_gets_its_rerun() {
        let mut state = landing_state();
        state.config.graph.land_rounds = 1;
        let forge = Scripted::new(
            vec![
                seen("a", Checks::Green, "CLEAN", true),
                red("b", Some("7")),
                seen("b", Checks::Green, "CLEAN", false),
            ],
            vec![(true, "")],
        );
        *forge.fix.lock().unwrap() = Some(Fixed::Committed {
            head: "b".to_owned(),
        });
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(*forge.reruns.lock().unwrap(), ["7"]);
        assert_eq!(forge.calls().iter().filter(|c| **c == "fix").count(), 1);
        assert_eq!(state.pr.as_ref().unwrap().round, 1);
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(state.land_reruns.as_ref().unwrap().head, "b");
        assert_eq!(
            value_of(&forge.argvs()[0], "--match-head-commit"),
            Some("b")
        );
    }

    #[tokio::test]
    async fn a_failed_rerun_call_falls_through_to_the_fix_in_the_same_lap() {
        let mut state = landing_state();
        let forge = Scripted::new(vec![red("a", Some("7"))], vec![]);
        *forge.rerun_fails.lock().unwrap() = true;
        *forge.fix.lock().unwrap() = Some(Fixed::Declined);
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert_eq!(forge.reruns.lock().unwrap().len(), 1, "never retried");
        assert_eq!(
            forge.calls().iter().filter(|c| **c == "fix").count(),
            1,
            "{:?}",
            forge.calls()
        );
    }

    #[tokio::test]
    async fn a_saved_rerun_record_stops_a_restart_from_rerunning() {
        let mut state = landing_state();
        let forge = Scripted::new(vec![red("a", Some("7"))], vec![]);
        // The record was written just before the previous pass died.
        state.land_reruns = Some(reran("a", &[("7", *forge.clock.lock().unwrap())]));
        *forge.fix.lock().unwrap() = Some(Fixed::Declined);
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert!(forge.reruns.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_switch_off_and_a_missing_run_id_go_straight_to_the_fixer() {
        let mut state = landing_state();
        state.config.graph.rerun_flaky_checks = false;
        let forge = Scripted::new(vec![red("a", Some("7"))], vec![]);
        *forge.fix.lock().unwrap() = Some(Fixed::Declined);
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert!(forge.reruns.lock().unwrap().is_empty());
        assert!(forge.calls().contains(&"fix"));

        let mut state = landing_state();
        let forge = Scripted::new(vec![red("a", None)], vec![]);
        *forge.fix.lock().unwrap() = Some(Fixed::Declined);
        land_with(&mut state, RERUN_PR, &forge).await.unwrap();
        assert!(forge.reruns.lock().unwrap().is_empty());
        assert!(forge.calls().contains(&"fix"));
    }

    fn names(xs: &[&str]) -> BTreeSet<String> {
        xs.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn a_required_check_the_rollup_never_listed_is_named() {
        let req = names(&["build"]);
        let why = waiting_on("BLOCKED", &[passing("review")], Some(&req));
        assert!(why.contains("never reported: build"), "{why}");
        assert!(!why.contains("probably waiting for a review"), "{why}");
    }

    #[test]
    fn an_unreadable_required_list_is_not_read_as_a_review_wait() {
        let why = waiting_on("BLOCKED", &[passing("review")], None);
        assert!(why.contains("could not be read"), "{why}");
        assert!(!why.contains("probably waiting for a review"), "{why}");
    }

    #[test]
    fn all_required_reported_keeps_the_review_guess() {
        let req = names(&["build"]);
        let why = waiting_on("BLOCKED", &[passing("build")], Some(&req));
        assert!(why.contains("probably waiting for a review"), "{why}");
        assert!(!why.contains("never reported"), "{why}");
    }

    #[test]
    fn required_names_match_the_rollup_ignoring_case_only() {
        let req = names(&["Build"]);
        let why = waiting_on("BLOCKED", &[passing("build")], Some(&req));
        assert!(!why.contains("never reported"), "{why}");
    }

    #[test]
    fn required_contexts_are_read_from_protection_and_rulesets() {
        let classic = r#"{"contexts":["build"],"checks":[{"context":"lint","app_id":1}]}"#;
        assert_eq!(
            parse_classic_required(classic),
            Some(names(&["build", "lint"]))
        );
        let rules = r#"[{"type":"pull_request","parameters":{}},
            {"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"test"}]}}]"#;
        assert_eq!(parse_ruleset_required(rules), Some(names(&["test"])));
        assert_eq!(parse_ruleset_required("nope"), None);
        assert_eq!(encode_path_segment("release/1.x"), "release%2F1.x");
    }

    #[test]
    fn the_direct_merge_guard_needs_the_approved_head_bound_to_its_checks() {
        let shown = BTreeSet::new();
        let ok = seen("a", Checks::Green, "CLEAN", false);
        let guard = |s: Option<&Seen>| {
            direct_merge_is_safe(
                s,
                "A",
                &shown,
                0,
                4,
                Duration::ZERO,
                CiExpectation::Expected,
            )
        };
        assert!(guard(Some(&ok)));
        assert!(!guard(None));
        assert!(!guard(Some(&seen("b", Checks::Green, "CLEAN", false))));
        let mut stale = ok.clone();
        stale.rollup_head = "old".to_owned();
        assert!(!guard(Some(&stale)));
        assert!(!guard(Some(&seen("a", Checks::Pending, "BLOCKED", false))));
        assert!(!guard(Some(&merged_view("a"))));
    }

    #[test]
    fn the_rollup_node_carries_whether_each_check_is_required() {
        let node = node_json("new", "SUCCESS", false)
            .replace(r#""name":"ci","#, r#""name":"ci","isRequired":true,"#);
        let s = seen_from(&view_json("new"), Some(&node)).unwrap();
        assert_eq!(s.contexts.len(), 1);
        assert_eq!(s.contexts[0].required, Some(true));
        let s = seen_from(&view_json("new"), Some(&node_json("new", "SUCCESS", false))).unwrap();
        assert_eq!(s.contexts[0].required, None);
    }

    #[tokio::test]
    async fn a_resume_that_cannot_disable_a_recorded_arm_stops_and_keeps_the_record() {
        let mut state = landing_state();
        state.land_armed_head = Some("a".to_owned());
        let forge = Scripted::new(
            vec![seen("a", Checks::Green, "CLEAN", true)],
            vec![(false, "disable exploded")],
        );
        land_with(&mut state, URL, &forge).await.unwrap();
        assert!(!forge.calls().contains(&"fix"));
        assert_eq!(state.status, RunStatus::Blocked);
        assert_eq!(state.land_armed_head.as_deref(), Some("a"));
        let why = state.merge.as_ref().unwrap().detail.clone();
        assert!(why.contains("disable exploded"), "{why}");
    }

    /// Create a cross-platform fake `gh` executable in `dir` backed by exact
    /// fixture files, avoiding shell quoting differences and global `PATH`
    /// mutation.
    pub(crate) fn fake_gh_script(
        dir: &Path,
        name: &str,
        stdout: &str,
        stderr: &str,
        exit_code: i32,
    ) -> PathBuf {
        let out_path = dir.join(format!("{name}.stdout"));
        let err_path = dir.join(format!("{name}.stderr"));
        std::fs::write(&out_path, stdout).unwrap();
        std::fs::write(&err_path, stderr).unwrap();
        #[cfg(windows)]
        {
            let script = dir.join(format!("{name}.cmd"));
            let mut body = String::from("@echo off\r\n");
            if !stdout.is_empty() {
                body.push_str(&format!("type \"{}\"\r\n", out_path.display()));
            }
            if !stderr.is_empty() {
                body.push_str(&format!("type \"{}\" 1>&2\r\n", err_path.display()));
            }
            body.push_str(&format!("exit /b {exit_code}\r\n"));
            std::fs::write(&script, body).unwrap();
            script
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let quote = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));
            let script = dir.join(name);
            let mut body = String::from("#!/bin/sh\n");
            if !stdout.is_empty() {
                body.push_str(&format!("cat {}\n", quote(&out_path)));
            }
            if !stderr.is_empty() {
                body.push_str(&format!("cat {} >&2\n", quote(&err_path)));
            }
            body.push_str(&format!("exit {exit_code}\n"));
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

    #[test]
    fn gh_output_combined_preserves_and_separates_both_streams() {
        let mk = |ok, stdout: &str, stderr: &str| GhOutput {
            ok,
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        assert_eq!(mk(true, "  ", "\n").combined(), "");
        assert_eq!(mk(true, "  only out \n", " \t ").combined(), "only out");
        assert_eq!(mk(false, "", "  only err\n").combined(), "only err");
        assert_eq!(
            mk(false, "{\"status\":\"404\"}", "gh: Not Found (HTTP 404)\n").combined(),
            "{\"status\":\"404\"}\ngh: Not Found (HTTP 404)"
        );
    }

    #[tokio::test]
    async fn gh_separates_json_stdout_from_stderr_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let hint = "hint: to listen to pull request events, run `gh pr view --web`\n";
        let valid_view = r#"{"url":"https://github.com/example/repo/pull/1","number":1,"state":"OPEN","title":"feat: test","reviews":[],"comments":[],"mergeStateStatus":"CLEAN","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","baseRefName":"main"}"#;
        let valid_list = r#"[{"number":1,"url":"https://github.com/example/repo/pull/1","title":"feat: test","baseRefName":"main","isCrossRepository":false}]"#;

        // Valid JSON stdout + nonempty stderr hint on exit 0: structured reads
        // parse stdout cleanly while stderr remains available via `combined()`.
        let ok_view = fake_gh_script(tmp.path(), "ok-view", &format!("{valid_view}\n"), hint, 0);
        let out = gh_with(&ok_view, tmp.path(), &["pr".into(), "view".into()])
            .await
            .unwrap();
        assert!(out.ok);
        assert_eq!(parse_pr(&out.stdout).unwrap().state, PrLifecycle::Open);
        assert!(out.stderr.contains("listen to pull request events"));
        assert!(out.combined().contains("listen to pull request events"));
        assert!(out.combined().contains("feat: test"));

        let ok_list = fake_gh_script(tmp.path(), "ok-list", &format!("{valid_list}\n"), hint, 0);
        assert_eq!(
            find_open_pr_with(&ok_list, tmp.path(), "magi/task-t", "main")
                .await
                .unwrap(),
            OpenPr::One {
                url: "https://github.com/example/repo/pull/1".into(),
                title: "feat: test".into(),
            }
        );

        // Malformed stdout with trailing characters still fails strict JSON parsing.
        let malformed = fake_gh_script(
            tmp.path(),
            "malformed",
            &format!("{valid_view}\ntrailing garbage\n"),
            "",
            0,
        );
        let out = gh_with(&malformed, tmp.path(), &["pr".into(), "view".into()])
            .await
            .unwrap();
        assert!(out.ok);
        let err = parse_pr(&out.stdout).unwrap_err();
        assert!(
            format!("{err:#}").contains("trailing characters"),
            "{err:#}"
        );

        // Empty stdout + nonempty stderr on exit 0 never substitutes stderr.
        let empty = fake_gh_script(tmp.path(), "empty", "", hint, 0);
        let out = gh_with(&empty, tmp.path(), &["pr".into(), "view".into()])
            .await
            .unwrap();
        assert!(out.ok);
        assert!(out.stdout.trim().is_empty());
        assert!(parse_pr(&out.stdout).is_err());

        // Non-zero exit with valid JSON on stdout and error on stderr reports
        // failure and preserves both streams in `combined()`.
        let failed = fake_gh_script(
            tmp.path(),
            "failed",
            &format!("{valid_view}\n"),
            "gh: HTTP 404 Not Found\n",
            1,
        );
        let out = gh_with(&failed, tmp.path(), &["pr".into(), "view".into()])
            .await
            .unwrap();
        assert!(!out.ok);
        let diag = out.combined();
        assert!(diag.contains("HTTP 404 Not Found"), "{diag}");
        assert!(diag.contains("feat: test"), "{diag}");
        let list_err = find_open_pr_with(&failed, tmp.path(), "magi/task-t", "main")
            .await
            .unwrap_err()
            .to_string();
        assert!(list_err.contains("HTTP 404 Not Found"), "{list_err}");
    }

    struct StaticPrObserver(crate::land_sync_recovery::ObservedPr);

    impl crate::land_sync_recovery::PrObserver for StaticPrObserver {
        async fn observe_pr(
            &self,
            _repo: &Path,
            _pr_url: &str,
        ) -> Result<crate::land_sync_recovery::ObservedPr> {
            Ok(self.0.clone())
        }
    }

    const FIXTURE_PR_PREFIX: &str = "https://github.com/example/landing-sync-";

    /// Tests share a process-wide home, so each recovery fixture needs a unique
    /// PR URL to prevent another test's `write_pr_state_through` from settling it.
    fn fixture_pr_url(state: &RunState) -> String {
        format!("{FIXTURE_PR_PREFIX}{}/pull/42", state.id)
    }

    /// Build a real-shaped legacy landing base-sync exhaustion fixture backed by
    /// an isolated temp Git repo, bare origin, queue task, and open PR metadata.
    async fn legacy_exhausted_landing_fixture() -> (
        tempfile::TempDir,
        PathBuf,
        crate::queue::Queue,
        crate::queue::Task,
        RunState,
        String,
    ) {
        let (tmp, mut state, old) = landing_git_fixture().await;
        crate::run::pin_test_home();
        let home = crate::run::home();
        // Move run state under this isolated home so load_under/save_under match.
        state.config.graph.land_rounds = 4;
        state.config.graph.land_approval = true;
        state.config.verify.gate = vec!["git rev-parse HEAD".into()];
        state.config.verify.e2e = vec!["git rev-parse HEAD".into()];
        state.status = RunStatus::Blocked;
        state.driver_exited = true;
        state.pr = Some(crate::run::PrRecord {
            url: fixture_pr_url(&state),
            number: 42,
            state: "open".to_owned(),
            checks: "green".to_owned(),
            round: 0,
            rounds: 4,
            red_at_merge: Vec::new(),
        });
        state.merge = Some(MergeOutcome {
            mode: MergeMode::Pr,
            ok: false,
            detail:
                "could not synchronize landing base: landing base synchronization budget exhausted"
                    .to_owned(),
            empty: false,
        });
        state.reviews = vec![serde_json::from_value(serde_json::json!({
            "round": 1,
            "head": old,
            "expected": 2,
            "answered": 2,
            "reviews": [],
            "clean": true,
            "e2e": [{"command": "git rev-parse HEAD", "code": 0, "output_tail": old, "duration_ms": 10}],
            "verified_head": old,
            "verified_at": jiff::Timestamp::now(),
            "e2e_deferred": false
        }))
        .unwrap()];
        let pass_cmd: crate::run::CommandOutcome = serde_json::from_value(serde_json::json!({
            "command": "git rev-parse HEAD",
            "code": 0,
            "output_tail": old,
            "duration_ms": 10
        }))
        .unwrap();
        state.head_e2e = Some(crate::run::GateRepairE2e::new(
            old.clone(),
            true,
            vec![pass_cmd.clone()],
        ));
        state.gate = vec![pass_cmd];
        state.gate_ran = true;
        state.gate_head = Some(old.clone());
        state.land_sync_attempts = 4;
        state.land_sync_target = None;
        state.land_sync_pending = true;
        state.event(
            "land",
            "stopped: could not synchronize landing base: landing base synchronization budget exhausted",
        );

        let queue = crate::queue::Queue::at(home.join("queue"));
        let mut task = crate::queue::Task::new(
            "landing sync".into(),
            state.instruction.clone(),
            state.repo.clone(),
            crate::queue::Source::Human,
        );
        task.link_run(&state.id);
        task.hold_machine(Some("landing base synchronization budget exhausted".into()));
        queue.put(&mut task).unwrap();
        state.origin = Some(crate::run::Origin::queue(&task.id));
        state.save_under(&home).unwrap();
        (tmp, home, queue, task, state, old)
    }

    #[tokio::test]
    async fn land_sync_recovery_isolated_from_unrelated_pr_settlement() {
        let (_tmp, _home, _queue, _task, mut state, _old) =
            legacy_exhausted_landing_fixture().await;
        let home = tempfile::tempdir().unwrap();
        state.save_under(home.path()).unwrap();
        let mut source = run_state();
        source.pr = state.pr.clone();
        source.pr.as_mut().unwrap().url = green_pr().url;
        assert_eq!(
            write_pr_state_through_in(home.path(), &source, PrLifecycle::Merged),
            0
        );
        // The unrelated record must not be locked even during selection.
        assert_eq!(
            rewrite_open_prs(home.path(), &mut |candidate| {
                assert_eq!(candidate.id, state.id);
                let _owner = crate::pr_head::owner_lock(home.path(), &candidate.id)
                    .expect("unrelated PR scan must not hold the recovery owner lock");
                names_same_pr(
                    candidate,
                    &source.pr.as_ref().unwrap().url,
                    42,
                    &source.repo,
                )
                .then_some(PrLifecycle::Merged)
            }),
            0
        );
        let saved = RunState::load_under(&state.id, home.path()).unwrap();
        assert_eq!(saved.pr.as_ref().unwrap().state, "open");
        assert!(saved.land_sync_exhausted());
    }

    #[tokio::test]
    async fn land_sync_recovery_preserves_previous_checkpoint_before_scratch_start() {
        let (_tmp, home, _queue, _task, mut state, old) = legacy_exhausted_landing_fixture().await;
        state.land_sync_attempts = 2;
        advance_landing_base(&state).await;
        assert_eq!(
            rebase_landing_worktree(&mut state, "origin/main")
                .await
                .unwrap(),
            crate::rebase::Rebased::Applied
        );
        let previous = state.land_sync_checkpoint.clone().unwrap();
        git::git(&state.repo, &["checkout", "main"]).await.unwrap();
        std::fs::write(state.repo.join("advance2"), "advance2").unwrap();
        git::commit_all(&state.repo, "advance again").await.unwrap();
        git::git(&state.repo, &["push", "origin", "main"])
            .await
            .unwrap();
        git::git(&state.repo, &["checkout", "winner"])
            .await
            .unwrap();
        let target = git::rev_parse(&state.repo, "origin/main").await.unwrap();
        let scratch = state.dir().join("rebase");
        crate::rebase::prepare(&mut state, &scratch, "winner")
            .await
            .unwrap();
        state.land_sync_attempts += 1;
        save_landing_rebase_start(&mut state, &target, &previous.head).unwrap();

        // Restart after the reservation, before executing the scratch rebase.
        state = RunState::load_under(&state.id, &home).unwrap();
        assert_eq!(state.land_sync_checkpoint.as_ref(), Some(&previous));
        assert_eq!(
            rebase_landing_worktree(&mut state, "origin/main")
                .await
                .unwrap(),
            crate::rebase::Rebased::Applied
        );
        assert_eq!(state.land_sync_attempts, 4);
        let retained = git::rev_parse(&state.repo, "HEAD").await.unwrap();
        assert_ne!(retained, previous.head);
        let checkpoint = state.land_sync_checkpoint.as_ref().unwrap();
        assert_eq!(checkpoint.previous.as_deref(), Some(&previous));
        assert_eq!(checkpoint.head, retained);

        git::git(&state.repo, &["checkout", "main"]).await.unwrap();
        std::fs::write(state.repo.join("advance3"), "advance3").unwrap();
        git::commit_all(&state.repo, "advance third time")
            .await
            .unwrap();
        git::git(&state.repo, &["push", "origin", "main"])
            .await
            .unwrap();
        git::git(&state.repo, &["checkout", "winner"])
            .await
            .unwrap();
        let error = rebase_landing_worktree(&mut state, "origin/main")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("budget exhausted"), "{error:#}");
        state = RunState::load_under(&state.id, &home).unwrap();
        crate::land_sync_recovery::validate_heads(
            &state,
            state.land_sync_recovery.stop.as_ref(),
            &retained,
            &old,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn land_sync_recovery_retains_unpublished_rebase() {
        let (_tmp, home, queue, task, mut state, old) = legacy_exhausted_landing_fixture().await;
        state.land_sync_attempts = 3;
        state.config.verify.gate = vec!["exit 1".into()];
        state.config.graph.gate_fix_rounds = 0;
        state.config.graph.land_approval = false;
        state.config.graph.hold_contested_merge = false;
        advance_landing_base(&state).await;
        assert!(resume_observed_head(&mut state, &old).await.is_err());
        let retained = git::rev_parse(&state.repo, "HEAD").await.unwrap();
        assert_ne!(retained, old);
        assert_eq!(state.land_sync_attempts, 4);
        state = RunState::load_under(&state.id, &home).unwrap();
        assert_eq!(state.land_sync_checkpoint.as_ref().unwrap().head, retained);

        git::git(&state.repo, &["checkout", "main"]).await.unwrap();
        std::fs::write(state.repo.join("advance2"), "advance2").unwrap();
        git::commit_all(&state.repo, "advance again").await.unwrap();
        git::git(&state.repo, &["push", "origin", "main"])
            .await
            .unwrap();
        git::git(&state.repo, &["checkout", "winner"])
            .await
            .unwrap();
        let error = resume_observed_head(&mut state, &old).await.unwrap_err();
        assert!(error.to_string().contains("budget exhausted"), "{error:#}");
        assert_eq!(
            git::remote_head(&state.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(old.clone())
        );
        let stop = state.land_sync_recovery.stop.clone().unwrap();
        assert_eq!(stop.head, retained);
        assert_eq!(stop.pr_head, old);
        assert_eq!(stop.checkpoint, state.land_sync_checkpoint);

        let pr_url = state.pr.as_ref().unwrap().url.clone();
        let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            url: pr_url.clone(),
            number: 42,
            open: true,
            head: old.clone(),
            base_branch: Some("main".into()),
        });
        state.config.verify.gate = vec!["git rev-parse HEAD".into()];
        state.save_under(&home).unwrap();
        let request = crate::land_sync_recovery_control::Request {
            run: state.id.clone(),
            head: retained.clone(),
            actor: "cli".into(),
            request: format!("unpublished-{}", state.id),
        };
        // Missing or altered provenance cannot authorize a divergent retained head.
        let mut invalid = RunState::load_under(&state.id, &home).unwrap();
        invalid.land_sync_checkpoint = None;
        assert!(
            crate::land_sync_recovery::validate_heads(&invalid, Some(&stop), &retained, &old,)
                .await
                .is_err()
        );
        for field in ["published", "from", "base", "head"] {
            let mut checkpoint = stop.checkpoint.clone().unwrap();
            match field {
                "published" => checkpoint.published = retained.clone(),
                "from" => checkpoint.from = retained.clone(),
                "base" => checkpoint.base = old.clone(),
                "head" => checkpoint.head = old.clone(),
                _ => unreachable!(),
            }
            invalid.land_sync_checkpoint = Some(checkpoint);
            assert!(
                crate::land_sync_recovery::validate_heads(&invalid, Some(&stop), &retained, &old,)
                    .await
                    .is_err(),
                "{field}"
            );
        }
        let mut stale = request.clone();
        stale.head = old.clone();
        let wrong_remote = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            head: retained.clone(),
            ..observer.0.clone()
        });
        for (request, observer) in [(stale, &observer), (request.clone(), &wrong_remote)] {
            let error =
                crate::land_sync_recovery_control::recover_with(&queue, &home, request, observer)
                    .await
                    .unwrap_err();
            assert!(
                error.is::<crate::land_sync_recovery_control::BeforeWrite>(),
                "{error:#}"
            );
        }
        let accepted = crate::land_sync_recovery_control::recover_with(
            &queue,
            &home,
            request.clone(),
            &observer,
        )
        .await
        .unwrap();
        assert!(!accepted.repeated);
        let repeated =
            crate::land_sync_recovery_control::recover_with(&queue, &home, request, &observer)
                .await
                .unwrap();
        assert!(repeated.repeated);
        let task = queue.get(&task.id).unwrap();
        assert!(matches!(
            crate::land_sync_recovery::dispatch_check_with(&queue, &home, &task, &observer).await,
            crate::land_sync_recovery::DispatchDecision::Proceed
        ));
        let mut run = RunState::load_under(&state.id, &home).unwrap();
        let mut forge = Scripted::for_pr(
            &pr_url,
            vec![
                seen(&old, Checks::Green, "BEHIND", false),
                seen(&old, Checks::Green, "BEHIND", false),
                seen("@published", Checks::Green, "CLEAN", false),
            ],
        );
        forge.public_repo = Some(run.repo.clone());
        land_with(&mut run, &pr_url, &forge).await.unwrap();
        let head = git::rev_parse(&run.repo, "HEAD").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(run.repo.join("change")).unwrap(),
            "change"
        );
        assert!(git::is_ancestor(&run.repo, "origin/main", &head).await);
        assert!(run.parked);
        assert_eq!(run.land_approval.as_ref().unwrap().head, head);
        assert_eq!(run.land_sync_attempts, 5);
        assert_eq!(run.land_sync_recovery.extra_attempts, 1);
        assert!(run.land_sync_checkpoint.is_none());
        assert_eq!(run.gate_head.as_deref(), Some(head.as_str()));
        assert!(
            run.head_e2e
                .as_ref()
                .is_some_and(|e| e.head == head && e.passed)
        );
        assert_eq!(
            git::remote_head(&run.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(head)
        );
    }

    #[tokio::test]
    async fn land_sync_recovery_continues_legacy_real_shaped_stop_on_existing_pr() {
        let (_tmp, home, queue, task, mut state, old) = legacy_exhausted_landing_fixture().await;
        let home = home.as_path();

        // Advance origin/main once so landing rebase has real work to replay.
        advance_landing_base(&state).await;

        state.pre_gate = vec![
            serde_json::from_value(serde_json::json!({
                "command": "prepare sources",
                "code": 0,
                "output_tail": "prepared",
                "duration_ms": 15
            }))
            .unwrap(),
        ];
        let pre_gate_commit = git::rev_parse(&state.repo, "HEAD^").await.unwrap();
        assert_ne!(pre_gate_commit, old);
        state.pre_gate_commit = Some(pre_gate_commit.clone());
        let pre_gate = serde_json::to_value(&state.pre_gate).unwrap();
        state.save_under(home).unwrap();

        // Pre-recovery: legacy shape recognized, recover-base refused, ordinary resume/release refused.
        assert!(state.land_sync_exhausted());
        assert!(!state.base_sync_blocked());
        assert!(crate::land_sync_recovery::held_task(&queue, &task));
        let base_err = crate::graph::Runner::authorize_base_recovery(home, &state.id, &task.id)
            .await
            .unwrap_err();
        assert!(
            base_err.to_string().contains("run has no base-sync stop"),
            "{base_err:#}"
        );
        assert!(crate::handover::resume_refusal_under(&state, Some(home)).is_none());
        assert!(crate::base_sync_recovery::ensure_generic_release(&queue, &task).is_err());

        // Ordinary land_with without authorization refuses without refilling budget.
        let pr_url = state.pr.as_ref().unwrap().url.clone();
        let blocked_forge =
            Scripted::for_pr(&pr_url, vec![seen(&old, Checks::Green, "BEHIND", false)]);
        let err = land_with(&mut state, &pr_url, &blocked_forge)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("budget exhausted"), "{err:#}");
        assert_eq!(state.land_sync_attempts, 4);
        assert_eq!(state.land_sync_recovery.extra_attempts, 0);

        // Attach a prior head-bound approval on `old` to prove fresh approval is required after recovery.
        let questions = ask::Questions::at(home.join("questions"));
        let mut old_q = ask::Question::new(
            state.id.clone(),
            APPROVAL_NODE.into(),
            "owner".into(),
            "old head approval".into(),
            String::new(),
            vec![APPROVE.into()],
        );
        old_q
            .answer(ask::Answer::Choice(APPROVE.to_owned()))
            .unwrap();
        questions.put(&mut old_q).unwrap();
        state.land_approval = Some(LandApproval {
            question: old_q.id.clone(),
            head: old.clone(),
        });
        state.save_under(home).unwrap();

        // Admit explicit recover-land-sync via two-phase control.
        let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            url: pr_url.clone(),
            number: 42,
            open: true,
            head: old.clone(),
            base_branch: Some("main".to_owned()),
        });
        let outcome = crate::land_sync_recovery_control::recover_with(
            &queue,
            home,
            crate::land_sync_recovery_control::Request {
                run: state.id.clone(),
                head: old.clone(),
                actor: "cli".into(),
                request: "req-legacy-1".into(),
            },
            &observer,
        )
        .await
        .unwrap();
        assert!(!outcome.repeated);
        assert_eq!(
            outcome
                .task
                .resume_override
                .as_ref()
                .and_then(|pin| pin.pinned_run.as_deref()),
            Some(state.id.as_str())
        );

        // Ordinary fast-forward of origin/main between admission and dispatch is allowed.
        git::git(&state.repo, &["checkout", "main"]).await.unwrap();
        std::fs::write(state.repo.join("advance2"), "advance2").unwrap();
        git::git(&state.repo, &["add", "."]).await.unwrap();
        git::git(&state.repo, &["commit", "-m", "advance base again"])
            .await
            .unwrap();
        git::git(&state.repo, &["push", "origin", "main"])
            .await
            .unwrap();
        git::git(&state.repo, &["checkout", "winner"])
            .await
            .unwrap();

        let reloaded_task = queue.get(&task.id).unwrap();
        assert!(matches!(
            crate::land_sync_recovery::dispatch_check_with(&queue, home, &reloaded_task, &observer)
                .await,
            crate::land_sync_recovery::DispatchDecision::Proceed
        ));

        // Execute continuation on the existing PR using real rebase + fresh gate + fresh E2E.
        let mut run = RunState::load_under(&state.id, home).unwrap();
        assert!(run.land_sync_recovery_pending());
        let mut forge = Scripted::for_pr(
            &pr_url,
            vec![
                seen(&old, Checks::Green, "BEHIND", false),
                seen(&old, Checks::Green, "BEHIND", false),
                seen("@published", Checks::Green, "CLEAN", false),
            ],
        );
        forge.public_repo = Some(run.repo.clone());
        let pr = land_with(&mut run, &pr_url, &forge).await.unwrap();
        assert_eq!(pr.state, PrLifecycle::Open);
        assert!(run.parked, "must park awaiting fresh head-bound approval");

        // Verify attempts preserved (4 -> 5), 1 grant consumed, fresh head published,
        // prior verification archived, fresh gate + E2E ran on new head, fresh approval asked.
        let new_head = git::rev_parse(&run.repo, "HEAD").await.unwrap();
        assert_ne!(new_head, old);
        assert_eq!(run.land_sync_attempts, 5);
        assert_eq!(run.land_sync_recovery.extra_attempts, 1);
        assert_eq!(run.land_sync_budget(), 5);
        assert!(!run.land_sync_pending);
        assert_eq!(run.pr_pushed_head.as_deref(), Some(new_head.as_str()));
        assert_eq!(
            git::remote_head(&run.repo, "origin", "task-head")
                .await
                .unwrap()
                .as_deref(),
            Some(new_head.as_str())
        );
        assert!(run.gate_ran);
        assert_eq!(run.gate_head.as_deref(), Some(new_head.as_str()));
        assert!(
            run.head_e2e
                .as_ref()
                .is_some_and(|e| e.head == new_head && e.passed)
        );
        assert_eq!(run.reviews.len(), 1);
        assert!(run.reviews[0].clean);
        assert_eq!(run.reviews[0].answered, 2);
        assert!(run.reviews[0].verified_head.is_none());
        assert!(!run.verification_history.is_empty());
        assert_eq!(run.land_sync_recovery.stops.len(), 1);
        assert_eq!(run.land_sync_recovery.authorizations.len(), 1);
        let auth = &run.land_sync_recovery.authorizations[0];
        assert!(auth.consumed);
        assert!(auth.invalidated.is_none());
        assert!(run.pre_gate.is_empty());
        assert!(run.pre_gate_commit.is_none());
        let saved = RunState::load_under(&run.id, home).unwrap();
        assert!(saved.pre_gate.is_empty());
        assert!(saved.pre_gate_commit.is_none());
        let archived = saved.land_sync_recovery.authorizations[0]
            .archived_verification
            .as_ref()
            .unwrap();
        assert_eq!(serde_json::to_value(&archived.pre_gate).unwrap(), pre_gate);
        assert_eq!(
            archived.pre_gate_commit.as_deref(),
            Some(pre_gate_commit.as_str())
        );

        let mut legacy = serde_json::to_value(archived).unwrap();
        let fields = legacy.as_object_mut().unwrap();
        fields.remove("pre_gate");
        fields.remove("pre_gate_commit");
        let legacy: crate::land_sync_recovery::ArchivedVerification =
            serde_json::from_value(legacy).unwrap();
        assert!(legacy.pre_gate.is_empty());
        assert!(legacy.pre_gate_commit.is_none());
        let new_approval = run.land_approval.as_ref().unwrap();
        assert_ne!(new_approval.question, old_q.id);
        assert_eq!(new_approval.head, new_head);
    }

    #[tokio::test]
    async fn land_sync_recovery_observes_external_merge_without_grant() {
        let (_tmp, home, queue, mut task, mut state, old) =
            legacy_exhausted_landing_fixture().await;
        let pr_url = state.pr.as_ref().unwrap().url.clone();
        task.resume_override = Some(crate::queue::OperatorResume {
            question_id: String::new(),
            at: jiff::Timestamp::now(),
            conductor_rehold: None,
            forced: true,
            pinned_run: Some(state.id.clone()),
        });
        let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            url: pr_url.clone(),
            number: 42,
            open: false,
            head: old.clone(),
            base_branch: Some("main".into()),
        });
        assert!(matches!(
            crate::land_sync_recovery::dispatch_check_with(&queue, &home, &task, &observer).await,
            crate::land_sync_recovery::DispatchDecision::Proceed
        ));
        let forge = Scripted::for_pr(&pr_url, vec![merged_view(&old)]);
        land_with(&mut state, &pr_url, &forge).await.unwrap();
        assert_eq!(state.status, RunStatus::Merged);
        assert_eq!(state.land_sync_attempts, 4);
        assert_eq!(state.land_sync_recovery.extra_attempts, 0);
        assert_eq!(forge.calls(), ["view"]);
    }

    #[tokio::test]
    async fn land_sync_recovery_forces_fresh_e2e_and_gate_even_when_head_unchanged() {
        let (tmp, home, queue, _task, mut state, old) = legacy_exhausted_landing_fixture().await;
        let home = home.as_path();

        // Create marker-writing commands for gate and e2e so we prove both execute freshly
        // even when HEAD does not change (origin/main is already an ancestor of winner).
        let gate_marker = tmp.path().join("fresh-gate-ran");
        let e2e_marker = tmp.path().join("fresh-e2e-ran");
        state.config.verify.gate = vec![format!(
            "git rev-parse HEAD > \"{}\"",
            gate_marker.display().to_string().replace('\\', "/")
        )];
        state.config.verify.e2e = vec![format!(
            "git rev-parse HEAD > \"{}\"",
            e2e_marker.display().to_string().replace('\\', "/")
        )];
        let questions = ask::Questions::at(home.join("questions"));
        let mut old_q = ask::Question::new(
            state.id.clone(),
            APPROVAL_NODE.into(),
            "owner".into(),
            "prior approval on same head".into(),
            String::new(),
            vec![APPROVE.into()],
        );
        old_q
            .answer(ask::Answer::Choice(APPROVE.to_owned()))
            .unwrap();
        questions.put(&mut old_q).unwrap();
        state.land_approval = Some(LandApproval {
            question: old_q.id.clone(),
            head: old.clone(),
        });
        state.save_under(home).unwrap();

        let pr_url = state.pr.as_ref().unwrap().url.clone();
        let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            url: pr_url.clone(),
            number: 42,
            open: true,
            head: old.clone(),
            base_branch: Some("main".to_owned()),
        });
        crate::land_sync_recovery_control::recover_with(
            &queue,
            home,
            crate::land_sync_recovery_control::Request {
                run: state.id.clone(),
                head: old.clone(),
                actor: "cli".into(),
                request: "req-same-head".into(),
            },
            &observer,
        )
        .await
        .unwrap();

        let mut run = RunState::load_under(&state.id, home).unwrap();
        let mut forge = Scripted::for_pr(
            &pr_url,
            vec![
                seen(&old, Checks::Green, "CLEAN", false),
                seen(&old, Checks::Green, "CLEAN", false),
                seen(&old, Checks::Green, "CLEAN", false),
            ],
        );
        forge.public_repo = Some(run.repo.clone());
        land_with(&mut run, &pr_url, &forge).await.unwrap();

        assert!(
            gate_marker.exists(),
            "fresh gate must run even on unchanged HEAD"
        );
        assert!(
            e2e_marker.exists(),
            "fresh E2E must run even on unchanged HEAD"
        );
        assert!(
            run.parked,
            "old approval before recovery must not be reused"
        );
        assert_ne!(run.land_approval.as_ref().unwrap().question, old_q.id);
    }

    #[tokio::test]
    async fn land_sync_recovery_resumes_after_gate_repair_before_push() {
        let (_tmp, home, queue, _task, mut state, old) = legacy_exhausted_landing_fixture().await;
        landing_gate_fixer(
            &mut state,
            "cat >/dev/null; printf fixed > change; printf '{\"addressed\":[],\"rejected\":[],\"notes\":\"fixed\"}'",
        );
        state.config.verify.gate =
            vec!["grep -q fixed change || { echo 'change needs repair'; exit 1; }".into()];
        state.save_under(&home).unwrap();
        let pr_url = state.pr.as_ref().unwrap().url.clone();
        let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            url: pr_url.clone(),
            number: 42,
            open: true,
            head: old.clone(),
            base_branch: Some("main".into()),
        });
        crate::land_sync_recovery_control::recover_with(
            &queue,
            &home,
            crate::land_sync_recovery_control::Request {
                run: state.id.clone(),
                head: old.clone(),
                actor: "cli".into(),
                request: "req-interrupted-gate-repair".into(),
            },
            &observer,
        )
        .await
        .unwrap();
        let mut run = RunState::load_under(&state.id, &home).unwrap();
        let forge = Scripted::for_pr(&pr_url, vec![seen(&old, Checks::Green, "CLEAN", false)]);
        assert!(matches!(
            prepare_land_sync_recovery(&mut run, &pr_url, &forge)
                .await
                .unwrap(),
            LandSyncPrep::Continue(Some(_))
        ));
        // Interrupt at the publication check, after the real gate fixer commits.
        let changed = Scripted::for_pr(
            &pr_url,
            vec![seen("different", Checks::Green, "CLEAN", false)],
        );
        let error = resume_landing_head(&mut run, &old, &pr_url, &changed, None)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("PR head changed while gating"),
            "{error}"
        );
        let repaired = git::rev_parse(&run.repo, "HEAD").await.unwrap();
        assert_ne!(repaired, old);
        assert_eq!(run.gate_fixes.len(), 1);
        assert!(run.gate_fixes[0].committed);
        assert_eq!(
            git::remote_head(&run.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(old.clone())
        );

        run.status = RunStatus::Blocked;
        run.save().unwrap();
        let mut resumed = RunState::load_under(&run.id, &home).unwrap();
        assert_eq!(resumed.land_sync_attempts, 5);
        assert!(resumed.land_sync_pending);
        assert!(!resumed.land_sync_exhausted());
        assert!(!resumed.land_sync_unstarted_grant());
        assert!(matches!(
            prepare_land_sync_recovery(&mut resumed, &pr_url, &forge)
                .await
                .unwrap(),
            LandSyncPrep::Continue(None)
        ));
        assert_eq!(
            resume_landing_head(&mut resumed, &old, &pr_url, &forge, None)
                .await
                .unwrap(),
            repaired
        );
        assert_eq!(resumed.land_sync_attempts, 5);
        assert_eq!(resumed.gate_fixes.len(), 1);
        assert!(!resumed.land_sync_pending);
        assert!(
            resumed.land_sync_recovery.authorizations[0]
                .invalidated
                .is_none()
        );
        assert_eq!(
            git::remote_head(&resumed.repo, "origin", "task-head")
                .await
                .unwrap(),
            Some(repaired)
        );
    }

    #[tokio::test]
    async fn land_sync_recovery_repeated_exhaustion_is_bounded_by_lifetime_cap() {
        let (_tmp, home, queue, task, mut state, mut head) =
            legacy_exhausted_landing_fixture().await;
        let home = home.as_path();
        state.config.graph.land_approval = false;
        state.save_under(home).unwrap();

        let pr_url = state.pr.as_ref().unwrap().url.clone();
        let mut base_step = 0usize;
        let advance_step = |repo: PathBuf, step: usize| async move {
            git::git(&repo, &["checkout", "main"]).await.unwrap();
            std::fs::write(repo.join(format!("advance-{step}")), format!("step-{step}")).unwrap();
            git::git(&repo, &["add", "."]).await.unwrap();
            git::git(&repo, &["commit", "-m", &format!("advance base {step}")])
                .await
                .unwrap();
            git::git(&repo, &["push", "origin", "main"]).await.unwrap();
            git::git(&repo, &["checkout", "winner"]).await.unwrap();
        };
        for grant_num in 1..=crate::land_sync_recovery::MAX_GRANTS {
            base_step += 1;
            advance_step(state.repo.clone(), base_step).await;
            let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
                url: pr_url.clone(),
                number: 42,
                open: true,
                head: head.clone(),
                base_branch: Some("main".to_owned()),
            });
            crate::land_sync_recovery_control::recover_with(
                &queue,
                home,
                crate::land_sync_recovery_control::Request {
                    run: state.id.clone(),
                    head: head.clone(),
                    actor: "cli".into(),
                    request: format!("req-cap-{grant_num}"),
                },
                &observer,
            )
            .await
            .unwrap();

            // Simulate execution consuming grant, spending the 1 attempt, and hitting exhaustion again.
            state = RunState::load_under(&state.id, home).unwrap();
            let mut forge = Scripted::for_pr(
                &pr_url,
                vec![
                    seen(&head, Checks::Green, "BEHIND", false),
                    seen(&head, Checks::Green, "BEHIND", false),
                    seen("@published", Checks::Green, "BEHIND", false),
                ],
            );
            forge.public_repo = Some(state.repo.clone());
            let prep = prepare_land_sync_recovery(&mut state, &pr_url, &forge)
                .await
                .unwrap();
            assert!(matches!(prep, LandSyncPrep::Continue(Some(_))));
            head = resume_landing_head(&mut state, &head, &pr_url, &forge, None)
                .await
                .unwrap();
            assert_eq!(state.land_sync_attempts, 4 + grant_num);
            assert_eq!(state.land_sync_recovery.extra_attempts, grant_num);

            // Re-exhaust on another base advance.
            base_step += 1;
            advance_step(state.repo.clone(), base_step).await;
            let err = rebase_landing_worktree(&mut state, "origin/main")
                .await
                .unwrap_err();
            assert!(err.to_string().contains("budget exhausted"), "{err:#}");
            state.status = RunStatus::Blocked;
            state.save_under(home).unwrap();
            assert!(state.land_sync_exhausted());

            // Put task back to Held so the next explicit authorization can queue it.
            let mut t = queue.get(&task.id).unwrap();
            t.hold_machine(Some("re-exhausted".into()));
            queue.put(&mut t).unwrap();
        }

        assert_eq!(
            state.land_sync_attempts,
            4 + crate::land_sync_recovery::MAX_GRANTS
        );
        assert_eq!(state.land_sync_grants_remaining(), 0);
        let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            url: pr_url,
            number: 42,
            open: true,
            head: head.clone(),
            base_branch: Some("main".to_owned()),
        });
        let err = crate::land_sync_recovery_control::recover_with(
            &queue,
            home,
            crate::land_sync_recovery_control::Request {
                run: state.id.clone(),
                head,
                actor: "cli".into(),
                request: "req-cap-overflow".into(),
            },
            &observer,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("lifetime landing base-sync recovery limit reached"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn land_sync_recovery_execution_revalidation_refuses_stale_pr_head_and_rewritten_base() {
        // Case A: PR head moves externally between admission and execution.
        {
            let (_tmp, home, queue, _task, state, old) = legacy_exhausted_landing_fixture().await;
            let pr_url = state.pr.as_ref().unwrap().url.clone();
            let home = home.as_path();
            advance_landing_base(&state).await;
            let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
                url: pr_url.clone(),
                number: 42,
                open: true,
                head: old.clone(),
                base_branch: Some("main".to_owned()),
            });
            crate::land_sync_recovery_control::recover_with(
                &queue,
                home,
                crate::land_sync_recovery_control::Request {
                    run: state.id.clone(),
                    head: old.clone(),
                    actor: "cli".into(),
                    request: "req-stale-pr".into(),
                },
                &observer,
            )
            .await
            .unwrap();

            let mut run = RunState::load_under(&state.id, home).unwrap();
            let foreign_head = "f".repeat(40);
            let forge = Scripted::for_pr(
                &pr_url,
                vec![seen(&foreign_head, Checks::Green, "BEHIND", false)],
            );
            land_with(&mut run, &pr_url, &forge).await.unwrap();
            assert_eq!(run.status, RunStatus::Blocked);
            assert_eq!(run.land_sync_recovery.extra_attempts, 0);
            assert_eq!(run.land_sync_attempts, 4);
            let auth = run.land_sync_recovery.authorizations.last().unwrap();
            assert!(auth.consumed);
            assert!(
                auth.invalidated
                    .as_deref()
                    .is_some_and(|why| why.contains("published PR head changed")),
                "{:?}",
                auth.invalidated
            );
            assert_eq!(run.pr_pushed_head.as_deref(), Some(old.as_str()));
        }

        // Case B: origin/main rewritten (non-fast-forward) between admission and execution.
        {
            let (_tmp, home, queue, _task, state, old) = legacy_exhausted_landing_fixture().await;
            let pr_url = state.pr.as_ref().unwrap().url.clone();
            let home = home.as_path();
            advance_landing_base(&state).await;
            let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
                url: pr_url.clone(),
                number: 42,
                open: true,
                head: old.clone(),
                base_branch: Some("main".to_owned()),
            });
            crate::land_sync_recovery_control::recover_with(
                &queue,
                home,
                crate::land_sync_recovery_control::Request {
                    run: state.id.clone(),
                    head: old.clone(),
                    actor: "cli".into(),
                    request: "req-rewritten-base".into(),
                },
                &observer,
            )
            .await
            .unwrap();

            // Persist consumption before the rewrite, as if the driver crashed
            // between granting the attempt and starting the rebase.
            let mut consumed = RunState::load_under(&state.id, home).unwrap();
            let forge = Scripted::for_pr(&pr_url, vec![seen(&old, Checks::Green, "BEHIND", false)]);
            assert!(matches!(
                prepare_land_sync_recovery(&mut consumed, &pr_url, &forge)
                    .await
                    .unwrap(),
                LandSyncPrep::Continue(Some(_))
            ));
            assert_eq!(consumed.land_sync_attempts, 4);

            // Rewrite origin/main by amending the latest base commit and force-pushing.
            git::git(&state.repo, &["checkout", "main"]).await.unwrap();
            std::fs::write(state.repo.join("advance"), "rewritten").unwrap();
            git::git(&state.repo, &["add", "."]).await.unwrap();
            git::git(&state.repo, &["commit", "--amend", "-m", "rewritten base"])
                .await
                .unwrap();
            git::git(&state.repo, &["push", "--force", "origin", "main"])
                .await
                .unwrap();
            git::git(&state.repo, &["checkout", "winner"])
                .await
                .unwrap();

            let mut run = RunState::load_under(&state.id, home).unwrap();
            let forge = Scripted::for_pr(&pr_url, vec![seen(&old, Checks::Green, "BEHIND", false)]);
            land_with(&mut run, &pr_url, &forge).await.unwrap();
            assert_eq!(run.status, RunStatus::Blocked);
            assert_eq!(run.land_sync_recovery.extra_attempts, 1);
            assert_eq!(run.land_sync_attempts, 4);
            assert_eq!(git::rev_parse(&state.repo, "HEAD").await.unwrap(), old);
            let auth = run.land_sync_recovery.authorizations.last().unwrap();
            assert!(auth.consumed);
            assert!(
                auth.invalidated
                    .as_deref()
                    .is_some_and(|why| why.contains("does not fast-forward")),
                "{:?}",
                auth.invalidated
            );
            assert!(run.land_sync_exhausted());
            assert_eq!(run.land_sync_budget(), 4);
            let mut held = queue
                .list()
                .into_iter()
                .find(|t| t.execution_runs().last() == Some(&run.id))
                .unwrap();
            held.hold_machine(Some("recovery scope changed".into()));
            queue.put(&mut held).unwrap();
            crate::land_sync_recovery_control::recover_with(
                &queue,
                home,
                crate::land_sync_recovery_control::Request {
                    run: run.id.clone(),
                    head: old.clone(),
                    actor: "cli".into(),
                    request: "req-rewritten-base-new-approval".into(),
                },
                &observer,
            )
            .await
            .unwrap();
            let mut resumed = RunState::load_under(&run.id, home).unwrap();
            let forge = Scripted::for_pr(&pr_url, vec![seen(&old, Checks::Green, "BEHIND", false)]);
            assert!(matches!(
                prepare_land_sync_recovery(&mut resumed, &pr_url, &forge)
                    .await
                    .unwrap(),
                LandSyncPrep::Continue(Some(_))
            ));
            assert_eq!(resumed.land_sync_recovery.extra_attempts, 2);
            assert_eq!(resumed.land_sync_budget(), 5);
            assert_eq!(resumed.land_sync_attempts, 4);
            assert!(
                resumed.land_sync_recovery.authorizations[0]
                    .invalidated
                    .is_some()
            );
        }
    }

    #[tokio::test]
    async fn land_sync_recovery_restart_after_consume_continues_without_double_grant() {
        let (_tmp, home, queue, _task, state, old) = legacy_exhausted_landing_fixture().await;
        let home = home.as_path();
        let pr_url = state.pr.as_ref().unwrap().url.clone();
        advance_landing_base(&state).await;
        let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            url: pr_url.clone(),
            number: 42,
            open: true,
            head: old.clone(),
            base_branch: Some("main".to_owned()),
        });
        crate::land_sync_recovery_control::recover_with(
            &queue,
            home,
            crate::land_sync_recovery_control::Request {
                run: state.id.clone(),
                head: old.clone(),
                actor: "cli".into(),
                request: "req-crash-after-consume".into(),
            },
            &observer,
        )
        .await
        .unwrap();

        // Simulate consuming the authorization and crashing right before rebase starts.
        let mut crashed = RunState::load_under(&state.id, home).unwrap();
        let initial_forge =
            Scripted::for_pr(&pr_url, vec![seen(&old, Checks::Green, "BEHIND", false)]);
        let prep = prepare_land_sync_recovery(&mut crashed, &pr_url, &initial_forge)
            .await
            .unwrap();
        assert!(matches!(prep, LandSyncPrep::Continue(Some(_))));
        assert_eq!(crashed.land_sync_recovery.extra_attempts, 1);
        assert_eq!(crashed.land_sync_attempts, 4);
        assert!(crashed.land_sync_recovery.authorizations[0].consumed);

        // An unreadable base is not proof that the authorized lineage changed.
        let remote = git::git(&state.repo, &["remote", "get-url", "origin"])
            .await
            .unwrap();
        git::git(
            &state.repo,
            &["remote", "set-url", "origin", "missing-local-origin"],
        )
        .await
        .unwrap();
        let mut interrupted = RunState::load_under(&state.id, home).unwrap();
        let forge = Scripted::for_pr(&pr_url, vec![seen(&old, Checks::Green, "BEHIND", false)]);
        assert!(matches!(
            prepare_land_sync_recovery(&mut interrupted, &pr_url, &forge)
                .await
                .unwrap(),
            LandSyncPrep::Stop(_)
        ));
        assert!(
            interrupted.land_sync_recovery.authorizations[0]
                .invalidated
                .is_none()
        );
        assert_eq!(interrupted.land_sync_attempts, 4);
        git::git(&state.repo, &["remote", "set-url", "origin", remote.trim()])
            .await
            .unwrap();
        let mut held = queue
            .list()
            .into_iter()
            .find(|t| t.execution_runs().last() == Some(&state.id))
            .unwrap();
        held.hold_machine(Some("base observation failed".into()));
        queue.put(&mut held).unwrap();
        assert!(crate::resume::pin_queued(&queue, &state.id, None, None).unwrap());
        let queued = queue.get(&held.id).unwrap();
        if let crate::land_sync_recovery::DispatchDecision::Hold { reason, .. } =
            crate::land_sync_recovery::dispatch_check_with(&queue, home, &queued, &observer).await
        {
            panic!("dispatch refused recovery: {reason}");
        }

        // Reload after restart and run land_with: uses the 1 already-granted attempt, never double-grants.
        let mut restarted = RunState::load_under(&state.id, home).unwrap();
        let mut forge = Scripted::for_pr(
            &pr_url,
            vec![
                seen(&old, Checks::Green, "BEHIND", false),
                seen(&old, Checks::Green, "BEHIND", false),
                seen("@published", Checks::Green, "CLEAN", false),
            ],
        );
        forge.public_repo = Some(restarted.repo.clone());
        land_with(&mut restarted, &pr_url, &forge).await.unwrap();
        assert_eq!(restarted.land_sync_recovery.extra_attempts, 1);
        assert_eq!(restarted.land_sync_attempts, 5);
        assert_eq!(restarted.land_sync_recovery.authorizations.len(), 1);
        assert!(!restarted.land_sync_pending);
    }

    #[tokio::test]
    async fn land_sync_recovery_dispatch_revalidation_refuses_stale_and_superseded_state() {
        // 1. Without authorization, dispatch holds without spending budget.
        let (_tmp, home, queue, task, state, old) = legacy_exhausted_landing_fixture().await;
        let home = home.as_path();
        let pr_url = state.pr.as_ref().unwrap().url.clone();
        let observer = StaticPrObserver(crate::land_sync_recovery::ObservedPr {
            url: pr_url,
            number: 42,
            open: true,
            head: old.clone(),
            base_branch: Some("main".to_owned()),
        });
        assert!(matches!(
            crate::land_sync_recovery::dispatch_check_with(&queue, home, &task, &observer).await,
            crate::land_sync_recovery::DispatchDecision::Hold { .. }
        ));

        // 2. Admit authorization, then supersede with a newer owner decision before dispatch.
        crate::land_sync_recovery_control::recover_with(
            &queue,
            home,
            crate::land_sync_recovery_control::Request {
                run: state.id.clone(),
                head: old.clone(),
                actor: "cli".into(),
                request: "req-dispatch-superseded".into(),
            },
            &observer,
        )
        .await
        .unwrap();
        let mut t = queue.get(&task.id).unwrap();
        t.operator_decided_at = Some(
            t.operator_decided_at.unwrap_or_else(jiff::Timestamp::now)
                + jiff::SignedDuration::from_secs(10),
        );
        queue.put(&mut t).unwrap();
        let decision =
            crate::land_sync_recovery::dispatch_check_with(&queue, home, &t, &observer).await;
        match decision {
            crate::land_sync_recovery::DispatchDecision::Hold {
                reason,
                state: updated,
            } => {
                assert!(
                    reason.contains("newer owner decision superseded"),
                    "{reason}"
                );
                let auth = updated.land_sync_recovery.authorizations.last().unwrap();
                assert!(auth.consumed);
                assert!(auth.invalidated.is_some());
                assert_eq!(updated.land_sync_recovery.extra_attempts, 0);
            }
            crate::land_sync_recovery::DispatchDecision::Proceed => {
                panic!("superseded authorization must be refused at dispatch");
            }
        }
    }
}
