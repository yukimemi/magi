//! A structured view of the run report, for the web UI.
//!
//! [`crate::report::run`] renders a run as ANSI text, and that stays the one
//! text implementation (the TUI and `magi show` read it). This module is the
//! second reader of the same [`RunState`]: it decides *which sections exist
//! and in what order* the way `report::run` does, and leaves every judgement
//! to the accessors the text report already uses (`e2e_status`,
//! `gate_status`, `Severity::blocks`, `ReviewRound::incomplete`,
//! `final_votes`, `handed_off_with_open_findings`). Nothing here re-derives a
//! verdict; when a section is added to the text report, add it here too.
//!
//! The one rule a reader of this file must keep: a tally below quorum is
//! never *decided*. `Tally::decided` is `met_quorum`, and the winner it names
//! is `provisional` otherwise, so a stalled run cannot render as a settled one.
use std::collections::BTreeMap;

use serde::Serialize;

use crate::config::{MergeMode, MergeStyle};
use crate::run::{
    CommandOutcome, ContinuationOutcome, E2eStatus, GateStatus, JobStatus, Liveness,
    OperatorFixOutcome, ReviewRound, RunState, tail,
};
use crate::verdict::{Finding, ReviewVote, Severity};

/// Bumped when a field changes meaning; the client falls back to the raw text
/// for a schema it does not know rather than render a guess.
pub const SCHEMA: u32 = 1;

/// How many bytes of a command's output the view carries, the same bound the
/// text report applies.
const OUTPUT_TAIL: usize = 2_000;

/// How a section should read at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    /// Good, finished.
    Ok,
    /// Needs a look, nothing is broken.
    Warn,
    /// Broken or untrustworthy.
    Fail,
    /// Information only.
    Neutral,
}

/// The whole report.
#[derive(Debug, Serialize)]
pub struct RunReportView {
    /// [`SCHEMA`].
    pub schema: u32,
    /// What `report::run` prints before the first section.
    pub header: Header,
    /// In `report::run` order.
    pub sections: Vec<Section>,
    /// `report::active_seats`, which is already text and has no structure to
    /// add. Empty when no seat is mid-answer.
    pub active_seats: String,
}

/// The top block.
#[derive(Debug, Serialize)]
pub struct Header {
    /// Run id.
    pub id: String,
    /// `RunStatus::display_label`.
    pub status: String,
    /// Status as a tone; a stalled run is never `ok`.
    pub tone: Tone,
    /// Landed nothing, and that was the configuration.
    pub unmerged_by_design: bool,
    /// A release step needs a person.
    pub needs_attention: bool,
    /// Repository path.
    pub repo: String,
    /// Base branch.
    pub base_branch: String,
    /// Base commit, abbreviated.
    pub base_commit: String,
    /// Creation time, local.
    pub created: String,
    /// First line of the task.
    pub task: String,
    /// Where the task came from.
    pub origin: String,
    /// Startup kind, branch and durable boundary, when recorded.
    pub startup: Option<String>,
    /// Original startup failure, verbatim.
    pub startup_failure: Option<String>,
    /// The run's state directory.
    pub state_dir: String,
}

/// Fields every section shares.
#[derive(Debug, Serialize)]
pub struct Head {
    /// Heading, as the text report words it.
    pub title: String,
    /// At-a-glance state.
    pub tone: Tone,
    /// Whether the card starts expanded.
    pub default_open: bool,
}

fn head(title: &str, tone: Tone, default_open: bool) -> Head {
    Head {
        title: title.to_owned(),
        tone,
        default_open,
    }
}

/// One card.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Section {
    /// Implementations.
    Candidates {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// Rows.
        items: Vec<CandidateRow>,
    },
    /// Blind judging, deliberation and final votes.
    Judging {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// One row per judge.
        judges: Vec<JudgeRow>,
        /// One line per deliberation turn.
        deliberation: Vec<String>,
        /// Full deliberation arguments grouped by round.
        rounds: Vec<DeliberationRoundView>,
        /// Final votes.
        votes: Vec<VoteRow>,
    },
    /// The mechanical count.
    Tally {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// The count.
        tally: TallyView,
    },
    /// Operational facts and warnings, with multiline prose preserved.
    Notes {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// Which kind of note.
        key: &'static str,
        /// Entries, which may contain multiline prose.
        lines: Vec<String>,
    },
    /// The graft round: runner-up strengths ported onto the winner.
    Graft {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// The round.
        graft: GraftView,
    },
    /// Review + verification, grouped by round.
    Review {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// One entry per round, oldest first.
        rounds: Vec<RoundView>,
        /// Set when the loop handed off with findings still open.
        handed_off: Option<String>,
    },
    /// Fixes the operator asked for.
    OperatorFixes {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// One entry per request.
        requests: Vec<OperatorFixView>,
    },
    /// The winner against the base's tip.
    BaseSync {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// The state.
        base_sync: BaseSyncView,
    },
    /// Mechanical pre-gate commands.
    PreGate {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// Per-command results.
        commands: Vec<CommandView>,
        /// Mechanical fixes commit, abbreviated.
        committed: Option<String>,
    },
    /// Head-bound e2e verification (`head_e2e` or `gate_repair_e2e`).
    Verification {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// Section key (`head_e2e` or `gate_repair_e2e`).
        key: &'static str,
        /// Commit SHA verified, abbreviated.
        commit: String,
        /// Whether all commands passed on that commit.
        passed: bool,
        /// Per-command results.
        commands: Vec<CommandView>,
    },
    /// The final gate.
    Gate {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// `passed`, `not_configured` or `failed`.
        status: &'static str,
        /// Per-command results.
        commands: Vec<CommandView>,
    },
    /// What happened to the branch.
    Merge {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// The outcome.
        merge: MergeView,
    },
    /// Tasks filed from open findings.
    Followups {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// Rows.
        items: Vec<FollowupRow>,
    },
    /// Release bump after the merge.
    ReleaseBump {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// The bump.
        bump: ReleaseBumpView,
    },
    /// Where the winner lives.
    WinnerWorktree {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// Worktree path.
        worktree: String,
        /// Branch.
        branch: String,
        /// The tally behind it did not reach quorum.
        provisional: bool,
    },
    /// Commands the seats' own CLIs reported.
    Jobs {
        /// Title, tone and default state.
        #[serde(flatten)]
        head: Head,
        /// Per seat.
        groups: Vec<JobGroup>,
        /// Why absence is not evidence.
        coverage: &'static str,
        /// No evidence yet, though the roster can report it.
        empty_note: Option<&'static str>,
    },
}

/// One implementation.
#[derive(Debug, Serialize)]
pub struct CandidateRow {
    /// Blind label.
    pub label: String,
    /// Agent that wrote it.
    pub agent: String,
    /// `failed`, `verified_noop`, `no_change` or `changed`.
    pub state: &'static str,
    /// The failure, the no-op evidence or the candidate's summary.
    pub detail: Option<String>,
    /// Files touched.
    pub files: usize,
    /// Commits ahead of base.
    pub commits: usize,
    /// Wall-clock seconds.
    pub duration_secs: u64,
    /// The tally's winner, and the tally met quorum.
    pub winner: bool,
    /// The tally's winner, but the tally did not meet quorum.
    pub provisional_winner: bool,
}

/// One judge's ranking.
#[derive(Debug, Serialize)]
pub struct JudgeRow {
    /// Seat number.
    pub judge: usize,
    /// Agent.
    pub agent: String,
    /// Ranking, best first; empty when none.
    pub ranking: String,
    /// Confidence, when given.
    pub confidence: Option<u8>,
    /// Why no ranking, when none.
    pub failed: Option<String>,
    /// Per-candidate justifications, verbatim.
    pub reasons: BTreeMap<String, String>,
    /// Parsed markdown for each candidate's justification.
    pub reasons_md: BTreeMap<String, Vec<crate::md::Node>>,
}

/// One judge's final vote.
#[derive(Debug, Serialize)]
pub struct VoteRow {
    /// Seat number.
    pub judge: usize,
    /// Agent.
    pub agent: String,
    /// The label voted for, `?` when unreadable.
    pub vote: String,
    /// Moved after deliberation.
    pub changed: bool,
}

/// One turn in a deliberation round.
#[derive(Debug, Serialize)]
pub struct DeliberationTurnView {
    /// Judge seat number.
    pub judge: usize,
    /// Agent.
    pub agent: String,
    /// Candidate the judge tentatively backed at the end of the turn.
    pub tentative: Option<String>,
    /// Raw argument body.
    pub body: String,
    /// Parsed markdown tree of the argument.
    pub body_md: Vec<crate::md::Node>,
}

/// One round of deliberation.
#[derive(Debug, Serialize)]
pub struct DeliberationRoundView {
    /// 1-based round number.
    pub round: usize,
    /// Turns in this round.
    pub turns: Vec<DeliberationTurnView>,
}

/// The count.
#[derive(Debug, Serialize)]
pub struct TallyView {
    /// `present >= quorum`, or none was required.
    pub met_quorum: bool,
    /// Always `met_quorum`; named so the client has one field to gate on.
    pub decided: bool,
    /// The winner is only provisional.
    pub provisional: bool,
    /// Winning label.
    pub winner: String,
    /// Configured panel size.
    pub judges: usize,
    /// Judges who contributed.
    pub present: usize,
    /// Judges required.
    pub quorum: usize,
    /// Why no panel sat.
    pub uncontested: Option<String>,
    /// First choices per label.
    pub first_choice: BTreeMap<String, usize>,
    /// `none`, `one`, `unanimous` or `split`.
    pub initial: &'static str,
    /// Final votes agreed.
    pub unanimous_final: bool,
    /// Judges who moved.
    pub changed_votes: usize,
    /// How a tie was broken.
    pub tie_break: Option<String>,
    /// Seats lost to a rate limit.
    pub rate_limited: Vec<String>,
}

/// One review round.
#[derive(Debug, Serialize)]
pub struct RoundView {
    /// 1-based.
    pub round: usize,
    /// `clean`, `open` or `incomplete`.
    pub status: &'static str,
    /// Tone of the round.
    pub tone: Tone,
    /// Reviewed commit, abbreviated.
    pub head: String,
    /// Commit e2e ran against, when recorded.
    pub verified_head: Option<String>,
    /// When verification actually ran; unknown on older records.
    pub verified_at: Option<String>,
    /// Findings raised across reviewers.
    pub raised: usize,
    /// Blocking findings the round recorded.
    pub blocking: usize,
    /// Reviewers that answered.
    pub answered: usize,
    /// Reviewers expected.
    pub expected: usize,
    /// Seats that never answered, `review-N: why`.
    pub missing: Vec<String>,
    /// The e2e leg.
    pub e2e: E2eView,
    /// The panel's verdict.
    pub verdict: Option<VerdictView>,
    /// The fixer's report.
    pub fix: Option<FixView>,
    /// Per-command e2e results.
    pub commands: Vec<CommandView>,
    /// Per-reviewer votes.
    pub reviewers: Vec<ReviewerRow>,
    /// Every finding, plus declined ones the fixer named.
    pub findings: Vec<FindingView>,
    /// Revotes after a split.
    pub reconsideration: Vec<RevoteRow>,
    /// Starts expanded: the last round, or any round not clean.
    pub default_open: bool,
}

/// The e2e leg of a round.
#[derive(Debug, Serialize)]
pub struct E2eView {
    /// `pass`, `fail`, `blocked`, `deferred` or `not_configured`.
    pub state: &'static str,
    /// The failure was a build or link failure, not a verdict on the patch.
    pub build_failed: bool,
    /// Why it was deferred.
    pub defer_reason: Option<String>,
    /// Retried once.
    pub retried: bool,
    /// The leg passed only because a failed command passed when run again on
    /// the same commit; it must not read as a plain pass.
    pub flaked: bool,
}

/// A verdict vote.
#[derive(Debug, Serialize)]
pub struct VerdictView {
    /// `approve`, `approve_with_findings` or `reject`.
    pub vote: &'static str,
    /// Operator wording.
    pub label: &'static str,
    /// The panel split on the way here.
    pub split: bool,
}

/// What the fixer reported.
#[derive(Debug, Serialize)]
pub struct FixView {
    /// Agent.
    pub agent: String,
    /// Finding ids the fixer reported acting on.
    pub addressed: usize,
    /// Finding ids it declined.
    pub rejected: usize,
    /// The fix produced a commit.
    pub committed: bool,
    /// The tree changed this round.
    pub tree_changed: bool,
    /// Why the adoption report is missing; addressed/rejected are unknown then.
    pub report_lost: Option<String>,
    /// How the report was recovered, when it needed to be.
    pub continuation: Option<String>,
}

/// A reviewer's own line.
#[derive(Debug, Serialize)]
pub struct ReviewerRow {
    /// Seat number.
    pub reviewer: usize,
    /// Agent.
    pub agent: String,
    /// Initial vote.
    pub vote: Option<&'static str>,
    /// Revote when usable, initial vote otherwise, from `final_votes`.
    pub final_vote: Option<&'static str>,
    /// The reviewer's original prose, verbatim.
    pub reason: String,
    /// Parsed markdown for the original prose.
    pub reason_md: Vec<crate::md::Node>,
    /// Why it produced nothing.
    pub failed: Option<String>,
}

/// A revote.
#[derive(Debug, Serialize)]
pub struct RevoteRow {
    /// Seat number.
    pub reviewer: usize,
    /// The vote, `None` when it was lost.
    pub vote: Option<&'static str>,
    /// Reason, or the failure.
    pub reason: String,
    /// Parsed markdown for the reason or failure.
    pub reason_md: Vec<crate::md::Node>,
}

/// One finding.
#[derive(Debug, Serialize)]
pub struct FindingView {
    /// magi-assigned id.
    pub id: String,
    /// Reviewer seat that raised it; `None` for a declined id with no record.
    pub reviewer: Option<usize>,
    /// The real severity: `nit`, `minor`, `major` or `blocker`.
    pub severity: Option<&'static str>,
    /// One-line summary.
    pub title: String,
    /// File.
    pub file: Option<String>,
    /// Line.
    pub line: Option<u32>,
    /// Holds the merge (`Severity::blocks`).
    pub blocking: bool,
    /// `open`, `fixed` (the fixer *reported* acting on it) or `declined`.
    pub state: &'static str,
    /// Why the fixer declined.
    pub declined_why: Option<String>,
}

/// A shell command's outcome.
#[derive(Debug, Serialize)]
pub struct CommandView {
    /// The command.
    pub command: String,
    /// `pass`, `fail` or `blocked`.
    pub state: &'static str,
    /// Exit code.
    pub code: Option<i32>,
    /// Wall-clock milliseconds.
    pub duration_ms: u64,
    /// The last of the output; only for a command that did not pass.
    pub output_tail: Option<String>,
    /// Saved artifact reference, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// Concise summary of a rerun comparison or terminal failure extraction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison_summary: Option<String>,
    /// Structured two-attempt comparison when the command failed twice on one commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerun_comparison: Option<crate::verify_evidence::RerunComparison>,
}

/// An operator-requested fix.
#[derive(Debug, Serialize)]
pub struct OperatorFixView {
    /// When asked.
    pub requested_at: String,
    /// The head was stale.
    pub stale: bool,
    /// Why.
    pub reason: String,
    /// Findings and what happened to each.
    pub findings: Vec<OperatorFindingRow>,
    /// The follow-up review's run.
    pub follow_up_review_run: Option<String>,
    /// Committed, but nothing re-verifies it.
    pub unverified_commit: bool,
}

/// One operator-fix finding.
#[derive(Debug, Serialize)]
pub struct OperatorFindingRow {
    /// Id.
    pub id: String,
    /// Severity.
    pub severity: &'static str,
    /// Title.
    pub title: String,
    /// `pending`, `addressed`, `rejected` or `unreported`.
    pub outcome: &'static str,
    /// Why, for a rejection.
    pub why: Option<String>,
}

/// The base-sync state.
#[derive(Debug, Serialize)]
pub struct BaseSyncView {
    /// Base branch.
    pub base_branch: String,
    /// Tip checked against.
    pub tip: String,
    /// `already_in`, `conflict`, `in_sync` or `behind`.
    pub state: &'static str,
    /// Commits behind.
    pub behind: usize,
    /// Rebase attempts.
    pub attempts: usize,
    /// Active interval consumption, distinct from lifetime attempts.
    pub episode_used: usize,
    /// Synchronization reservations allowed in this interval.
    pub episode_limit: usize,
    /// Actual next operation for this checkpoint.
    pub next_action: String,
    /// The conflict, verbatim.
    pub conflict: Option<String>,
    /// `a as b (proof match)`, when already in the base.
    pub already_in: Option<String>,
}

/// What happened to the branch.
#[derive(Debug, Serialize)]
pub struct MergeView {
    /// Merge mode, lowercase.
    pub mode: String,
    /// `not_landed_by_design`, `published`, `ok`, `empty` or `not_merged`.
    pub state: &'static str,
    /// Magi's own detail, verbatim.
    pub detail: String,
    /// The branch left unmerged, for the by-design case.
    pub branch: Option<String>,
    /// A squash merge inherits the placeholder subject.
    pub squash_caveat: bool,
    /// Checks that were red at merge.
    pub red_at_merge: Vec<String>,
}

/// A filed follow-up.
#[derive(Debug, Serialize)]
pub struct FollowupRow {
    /// Task id, abbreviated.
    pub task: String,
    /// Finding ids it carries.
    pub findings: Vec<String>,
}

/// The release bump.
#[derive(Debug, Serialize)]
pub struct ReleaseBumpView {
    /// Version.
    pub version: Option<String>,
    /// Pull request.
    pub pr_url: Option<String>,
    /// `enabled`, `merged_directly`, `local`, `failed`, `skipped` or `not_enabled`.
    pub automerge: &'static str,
    /// Why no bump was made; a skipped bump is not a release.
    pub skipped: Option<String>,
    /// The problem, verbatim.
    pub problem: Option<String>,
    /// What a person must do.
    pub action_required: Option<String>,
}

/// Jobs of one seat.
#[derive(Debug, Serialize)]
pub struct JobGroup {
    /// Graph node.
    pub node: String,
    /// Seat.
    pub seat: String,
    /// Commands.
    pub jobs: Vec<JobRow>,
}

/// One reported command.
#[derive(Debug, Serialize)]
pub struct JobRow {
    /// The CLI's id.
    pub id: String,
    /// `completed`, `failed` or `unknown`.
    pub status: &'static str,
    /// Exit code.
    pub exit_code: Option<i32>,
    /// Review round.
    pub round: Option<usize>,
    /// When the evidence was read.
    pub checked_at: String,
    /// The command.
    pub description: String,
    /// Tail of its output.
    pub result_summary: String,
}

fn short(commit: &str) -> String {
    commit.chars().take(7).collect()
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn severity_name(s: Severity) -> &'static str {
    match s {
        Severity::Nit => "nit",
        Severity::Minor => "minor",
        Severity::Major => "major",
        Severity::Blocker => "blocker",
    }
}

fn vote_name(v: ReviewVote) -> &'static str {
    match v {
        ReviewVote::Approve => "approve",
        ReviewVote::ApproveWithFindings => "approve_with_findings",
        ReviewVote::Reject => "reject",
    }
}

fn command(o: &CommandOutcome, warn_instead_of_fail: bool) -> CommandView {
    let state = if o.resource_blocked {
        "blocked"
    } else if o.ok() {
        "pass"
    } else if warn_instead_of_fail {
        "warn"
    } else {
        "fail"
    };
    CommandView {
        command: o.command.clone(),
        state,
        code: o.code,
        duration_ms: o.duration_ms,
        output_tail: (!o.ok()).then(|| crate::run::summarize_verify(&o.output_tail, OUTPUT_TAIL)),
        artifact: o.artifact.clone(),
        comparison_summary: (!o.ok())
            .then(|| crate::verify_evidence::outcome_comparison_summary(o))
            .flatten(),
        rerun_comparison: (!o.ok()).then(|| o.rerun_comparison.clone()).flatten(),
    }
}

fn status_tone(state: &RunState) -> Tone {
    use crate::run::RunStatus as S;
    if state.needs_attention() {
        return Tone::Warn;
    }
    match state.status {
        S::Merged | S::Ready => Tone::Ok,
        S::Failed => Tone::Fail,
        S::Stalled | S::Blocked => Tone::Warn,
        _ => Tone::Neutral,
    }
}

fn round_view(r: &ReviewRound, last: bool, flaked: bool) -> RoundView {
    let raised = r.reviews.iter().map(|x| x.findings.len()).sum();
    let status = if r.incomplete() {
        "incomplete"
    } else if r.clean {
        "clean"
    } else {
        "open"
    };
    let e2e_state = match r.e2e_status() {
        E2eStatus::NotConfigured => "not_configured",
        E2eStatus::Deferred => "deferred",
        E2eStatus::Passed => "pass",
        E2eStatus::Failed => "fail",
        E2eStatus::ResourceBlocked => "blocked",
    };
    let e2e = E2eView {
        state: e2e_state,
        build_failed: r.e2e_status() == E2eStatus::Failed
            && r.e2e.iter().any(CommandOutcome::build_failed),
        defer_reason: r
            .e2e_defer_reason
            .clone()
            .filter(|_| e2e_state == "deferred"),
        retried: r.verify_retried,
        flaked: flaked && e2e_state == "pass",
    };
    let tone = if e2e_state == "fail" && !e2e.build_failed {
        Tone::Fail
    } else if status == "clean" && !e2e.flaked {
        Tone::Ok
    } else {
        Tone::Warn
    };
    let missing = if r.incomplete() {
        r.reviews
            .iter()
            .filter_map(|x| {
                x.failed
                    .as_ref()
                    .map(|why| format!("review-{}: {why}", x.reviewer))
            })
            .collect()
    } else {
        Vec::new()
    };
    let fix = r.fix.as_ref().map(|f| FixView {
        agent: f.agent.clone(),
        addressed: f.addressed.len(),
        rejected: f.rejected.len(),
        committed: f.committed,
        tree_changed: r.progressed,
        report_lost: f.failed.clone(),
        continuation: f.continuation.as_ref().and_then(|c| match c.outcome {
            ContinuationOutcome::NotNeeded => None,
            ContinuationOutcome::Resumed => Some(format!("resumed x{}", c.attempts)),
            ContinuationOutcome::Exhausted => Some(format!("exhausted x{}", c.attempts)),
            ContinuationOutcome::QuotaLost => Some("quota".to_owned()),
            ContinuationOutcome::NoSession => Some("no session to resume".to_owned()),
        }),
    });

    let mut findings: Vec<FindingView> = Vec::new();
    for rec in &r.reviews {
        for f in &rec.findings {
            findings.push(finding_view(r, rec.reviewer, f));
        }
    }
    // A declined id is shown once, on its own finding. One that matches no
    // finding (a fixer naming an id the record does not hold) still has to be
    // visible, never dropped.
    if let Some(fix) = &r.fix {
        for rej in &fix.rejected {
            if !findings.iter().any(|f| f.id == rej.id) {
                findings.push(FindingView {
                    id: rej.id.clone(),
                    reviewer: None,
                    severity: None,
                    title: String::new(),
                    file: None,
                    line: None,
                    blocking: false,
                    state: "declined",
                    declined_why: Some(rej.why.clone()),
                });
            }
        }
    }

    let final_votes = r.final_votes();

    RoundView {
        round: r.round,
        status,
        tone,
        head: short(&r.head),
        verified_head: r.verified_head.as_deref().map(short),
        verified_at: r.verified_at.map(|at| at.to_string()),
        raised,
        blocking: r.blocking,
        answered: r.answered,
        expected: r.expected,
        missing,
        e2e,
        verdict: r.verdict.map(|v| VerdictView {
            vote: vote_name(v),
            label: v.label(),
            split: r.vote_split,
        }),
        fix,
        commands: r.e2e.iter().map(|o| command(o, false)).collect(),
        reviewers: r
            .reviews
            .iter()
            .map(|x| ReviewerRow {
                reviewer: x.reviewer,
                agent: x.agent.clone(),
                vote: x.vote.map(vote_name),
                final_vote: final_votes
                    .iter()
                    .find(|(reviewer, _, _)| *reviewer == x.reviewer)
                    .map(|(_, _, vote)| vote_name(*vote)),
                reason: x.summary.clone(),
                reason_md: crate::md::to_nodes(&x.summary, &crate::md::ImageBase::None),
                failed: x.failed.clone(),
            })
            .collect(),
        findings,
        reconsideration: r
            .reconsideration
            .iter()
            .map(|rv| {
                let reason = match rv.vote {
                    Some(_) => rv.reason.clone(),
                    None => format!("no revote ({})", rv.failed.as_deref().unwrap_or("unknown")),
                };
                RevoteRow {
                    reviewer: rv.reviewer,
                    vote: rv.vote.map(vote_name),
                    reason_md: crate::md::to_nodes(&reason, &crate::md::ImageBase::None),
                    reason,
                }
            })
            .collect(),
        default_open: last || status != "clean",
    }
}

fn finding_view(r: &ReviewRound, reviewer: usize, f: &Finding) -> FindingView {
    let fixed = r
        .fix
        .as_ref()
        .is_some_and(|fix| fix.addressed.contains(&f.id));
    let declined = r
        .fix
        .as_ref()
        .and_then(|fix| fix.rejected.iter().find(|x| x.id == f.id));
    let (state, declined_why) = match (fixed, declined) {
        (true, _) => ("fixed", None),
        (false, Some(rej)) => ("declined", Some(rej.why.clone())),
        (false, None) => ("open", None),
    };
    FindingView {
        id: f.id.clone(),
        reviewer: Some(reviewer),
        severity: Some(severity_name(f.severity)),
        title: f.title.clone(),
        file: f.file.clone(),
        line: f.line,
        blocking: f.severity.blocks(),
        state,
        declined_why,
    }
}

fn jobs_section(state: &RunState) -> Option<Section> {
    let codex = state
        .config
        .agents
        .iter()
        .any(|a| a.kind == crate::config::AgentKind::Codex);
    if state.jobs.is_empty() && !codex {
        return None;
    }
    let mut by_seat: BTreeMap<(&str, &str), Vec<&crate::run::JobRecord>> = BTreeMap::new();
    for j in &state.jobs {
        by_seat
            .entry((j.node.as_str(), j.seat.as_str()))
            .or_default()
            .push(j);
    }
    let groups = by_seat
        .into_iter()
        .map(|((node, seat), records)| JobGroup {
            node: node.to_owned(),
            seat: seat.to_owned(),
            jobs: records
                .into_iter()
                .map(|j| JobRow {
                    id: j.id.clone(),
                    status: match j.status {
                        JobStatus::Completed => "completed",
                        JobStatus::Failed => "failed",
                        JobStatus::Unknown => "unknown",
                    },
                    exit_code: j.exit_code,
                    round: j.round,
                    checked_at: j.checked_at.to_string(),
                    description: first_line(&j.description),
                    result_summary: tail(&j.result_summary, OUTPUT_TAIL),
                })
                .collect(),
        })
        .collect();
    Some(Section::Jobs {
        head: head("background jobs", Tone::Neutral, false),
        groups,
        coverage: "adapter coverage: codex only today; other backends, and a command a CLI \
                   never reported finishing, leave no entry here - that is unknown, never \
                   \"nothing ran\"",
        empty_note: state.jobs.is_empty().then_some(
            "no completed command evidence yet for this run (see active seats for what is \
             still mid-turn)",
        ),
    })
}

/// One strength the judges asked to port and where it stands.
#[derive(Debug, Serialize)]
pub struct GraftStrengthView {
    /// Id the prompt gave it.
    pub id: String,
    /// Candidate it came from.
    pub source: String,
    /// The strength.
    pub text: String,
    /// `adopted` (the fixer's report names it), `rejected`, `unreported` (a
    /// report exists and omits it) or `unknown` (no report to check against).
    pub state: &'static str,
    /// The fixer's reason, for a rejection.
    pub why: Option<String>,
}

/// One seat change during the graft.
#[derive(Debug, Serialize)]
pub struct GraftHandoverView {
    /// Agent that failed.
    pub from: String,
    /// Agent that took over.
    pub to: String,
    /// Why.
    pub reason: String,
}

/// The graft card.
#[derive(Debug, Serialize)]
pub struct GraftView {
    /// `applied`, `rolled_back` or `unfinished`.
    pub outcome: &'static str,
    /// The rollback reason.
    pub reason: Option<String>,
    /// The agent that actually answered the round.
    pub agent: Option<String>,
    /// Seat changes, oldest first.
    pub handovers: Vec<GraftHandoverView>,
    /// The winning candidate.
    pub winner: Option<String>,
    /// Candidates the strengths came from.
    pub sources: Vec<String>,
    /// Changed lines the graft introduced (supporting information).
    pub lines: Option<usize>,
    /// What the judges asked for, with what the fixer's report confirms.
    pub requested: Vec<GraftStrengthView>,
    /// Counts of confirmed, rejected and unconfirmed requests.
    pub adopted_count: usize,
    /// Rejected by the fixer.
    pub rejected_count: usize,
    /// Neither adopted nor rejected in the report, or no report.
    pub unconfirmed_count: usize,
    /// The fixer's own summary of what it ported, as markdown nodes.
    pub notes_md: Vec<crate::md::Node>,
    /// The fixer's reasoning before its report, as markdown nodes.
    pub reasoning_md: Vec<crate::md::Node>,
    /// Details came from `artifacts/` rather than the run record.
    pub recovered: bool,
    /// Details that could not be shown.
    pub unavailable: Vec<crate::graft_report::Unavailable>,
    /// Both commits are known, so `GET .../graft.diff` can answer.
    pub diff_available: bool,
    /// Abbreviated pre-graft commit.
    pub pre: String,
    /// Abbreviated post-graft commit.
    pub post: Option<String>,
}

fn graft_view(
    state: &RunState,
    g: &crate::run::GraftRecord,
    rec: Option<&crate::graft_report::Recovered>,
) -> GraftView {
    use crate::graft_report::{Standing, Unavailable, standing};
    use crate::run::GraftOutcome;
    let mut unavailable: Vec<Unavailable> = Vec::new();
    let mut recovered = false;
    let requested_src: Vec<_> = if g.requested.is_empty() {
        match rec {
            Some(r) => {
                recovered |= !r.requested.is_empty();
                r.requested.clone()
            }
            None => Vec::new(),
        }
    } else {
        g.requested.clone()
    };
    let adoption = match (&g.adoption, rec) {
        (Some(a), _) => Some(a.clone()),
        (None, Some(r)) if g.adoption_error.is_none() => {
            recovered |= r.adoption.is_some();
            r.adoption.clone()
        }
        _ => None,
    };
    if let Some(r) = rec {
        unavailable.extend(r.unavailable.iter().cloned());
    }
    if let Some(e) = &g.adoption_error {
        unavailable.push(Unavailable {
            what: "adoption",
            reason: e.clone(),
        });
    }
    if g.requested.is_empty() && requested_src.is_empty() && rec.is_none() {
        unavailable.push(Unavailable {
            what: "requested",
            reason: "legacy_record".to_owned(),
        });
    }
    if adoption.is_none() && g.adoption_error.is_none() && rec.is_none() {
        unavailable.push(Unavailable {
            what: "adoption",
            reason: "legacy_record".to_owned(),
        });
    }
    let requested: Vec<GraftStrengthView> = requested_src
        .iter()
        .map(|s| {
            let (st, why) = match adoption.as_ref().map(|a| standing(s, a)) {
                None => ("unknown", None),
                Some(Standing::Adopted) => ("adopted", None),
                Some(Standing::Rejected(w)) => ("rejected", Some(w).filter(|w| !w.is_empty())),
                Some(Standing::Unreported) => ("unreported", None),
            };
            GraftStrengthView {
                id: s.id.clone(),
                source: s.source.to_string(),
                text: s.text.clone(),
                state: st,
                why,
            }
        })
        .collect();
    let count = |st: &str| requested.iter().filter(|r| r.state == st).count();
    let (adopted_count, rejected_count) = (count("adopted"), count("rejected"));
    let mut sources: Vec<String> = requested.iter().map(|r| r.source.clone()).collect();
    sources.dedup();
    let (outcome, reason) = match &g.outcome {
        GraftOutcome::Applied => ("applied", None),
        GraftOutcome::WaitingForRestore => ("waiting_for_restore", None),
        GraftOutcome::Running => ("unfinished", None),
        GraftOutcome::RolledBack(w) => ("rolled_back", Some(w.clone())),
    };
    let md = |t: &str| {
        if t.trim().is_empty() {
            Vec::new()
        } else {
            crate::md::to_nodes(t, &crate::md::ImageBase::None)
        }
    };
    let short = |c: &str| c.chars().take(12).collect::<String>();
    if outcome == "applied" && g.post.is_none() {
        unavailable.push(Unavailable {
            what: "diff",
            reason: "no_post_commit".to_owned(),
        });
    }
    GraftView {
        outcome,
        reason,
        agent: g.agent.clone(),
        handovers: state
            .handovers
            .iter()
            .filter(|h| h.node == "graft")
            .map(|h| GraftHandoverView {
                from: h.from.clone(),
                to: h.to.clone(),
                reason: h.reason.clone(),
            })
            .collect(),
        winner: state.tally.as_ref().map(|t| t.winner.to_string()),
        sources,
        lines: g.lines,
        unconfirmed_count: requested.len() - adopted_count - rejected_count,
        adopted_count,
        rejected_count,
        requested,
        notes_md: adoption.as_ref().map(|a| md(&a.notes)).unwrap_or_default(),
        reasoning_md: adoption
            .as_ref()
            .map(|a| md(&a.reasoning))
            .unwrap_or_default(),
        recovered,
        unavailable,
        diff_available: g.post.is_some(),
        pre: short(&g.pre),
        post: g.post.as_deref().map(short),
    }
}

/// Build the view. `live` is [`RunState::liveness`], exactly what the text
/// route passes to `report::active_seats`.
pub fn build(state: &RunState, live: Liveness) -> RunReportView {
    build_with(state, live, None)
}

/// [`build`] with the graft details recovered from `artifacts/` (see
/// [`crate::graft_report::recover`]); `None` shows only what the record holds.
pub fn build_with(
    state: &RunState,
    live: Liveness,
    graft: Option<&crate::graft_report::Recovered>,
) -> RunReportView {
    let mut sections: Vec<Section> = Vec::new();
    let met_quorum = state.tally.as_ref().is_none_or(|t| t.met_quorum);

    sections.push(Section::Candidates {
        head: head(
            "candidates",
            if state.candidates.iter().any(|c| c.failed.is_some()) {
                Tone::Warn
            } else {
                Tone::Neutral
            },
            true,
        ),
        items: state
            .candidates
            .iter()
            .map(|c| {
                let is_winner = state.tally.as_ref().is_some_and(|t| t.winner == c.label);
                let (st, detail) = match (&c.failed, c.empty, &c.verified_noop) {
                    (Some(e), _, _) => ("failed", Some(e.clone())),
                    (None, true, Some(_)) => ("verified_noop", c.verified_noop_display()),
                    (None, true, None) => (
                        "no_change",
                        Some(c.summary.clone()).filter(|s| !s.trim().is_empty()),
                    ),
                    _ => (
                        "changed",
                        Some(c.summary.clone()).filter(|s| !s.trim().is_empty()),
                    ),
                };
                CandidateRow {
                    label: c.label.to_string(),
                    agent: c.agent.clone(),
                    state: st,
                    detail,
                    files: c.files,
                    commits: c.commits,
                    duration_secs: c.duration_ms / 1000,
                    winner: is_winner && met_quorum,
                    provisional_winner: is_winner && !met_quorum,
                }
            })
            .collect(),
    });

    if !state.judgements.is_empty() {
        sections.push(Section::Judging {
            head: head("blind judging", Tone::Neutral, false),
            judges: state
                .judgements
                .iter()
                .map(|j| JudgeRow {
                    judge: j.judge,
                    agent: j.agent.clone(),
                    ranking: j.ranking.iter().collect(),
                    confidence: j.confidence,
                    failed: j.failed.clone(),
                    reasons: j.reasons.clone(),
                    reasons_md: j
                        .reasons
                        .iter()
                        .map(|(candidate, reason)| {
                            (
                                candidate.clone(),
                                crate::md::to_nodes(reason, &crate::md::ImageBase::None),
                            )
                        })
                        .collect(),
                })
                .collect(),
            deliberation: state
                .tally
                .as_ref()
                .filter(|t| t.deliberated)
                .map(|_| {
                    state
                        .deliberation
                        .iter()
                        .flat_map(|round| {
                            round.turns.iter().map(move |turn| {
                                format!(
                                    "r{} judge {} -> {}",
                                    round.round,
                                    turn.judge,
                                    turn.tentative.map_or("-".to_owned(), |c| c.to_string())
                                )
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            rounds: state
                .deliberation
                .iter()
                .map(|r| DeliberationRoundView {
                    round: r.round,
                    turns: r
                        .turns
                        .iter()
                        .map(|t| DeliberationTurnView {
                            judge: t.judge,
                            agent: t.agent.clone(),
                            tentative: t.tentative.map(|c| c.to_string()),
                            body: t.body.clone(),
                            body_md: crate::md::to_nodes(&t.body, &crate::md::ImageBase::None),
                        })
                        .collect(),
                })
                .collect(),
            votes: state
                .votes
                .iter()
                .map(|v| VoteRow {
                    judge: v.judge,
                    agent: v.agent.clone(),
                    vote: v.vote.unwrap_or('?').to_string(),
                    changed: v.changed,
                })
                .collect(),
        });
    }

    if let Some(t) = &state.tally {
        let initial = match (t.rankings, t.unanimous_initial) {
            (0, _) => "none",
            (1, _) => "one",
            (_, true) => "unanimous",
            (_, false) => "split",
        };
        sections.push(Section::Tally {
            head: head(
                "tally",
                if t.met_quorum { Tone::Ok } else { Tone::Fail },
                true,
            ),
            tally: TallyView {
                met_quorum: t.met_quorum,
                decided: t.met_quorum,
                provisional: !t.met_quorum,
                winner: t.winner.to_string(),
                judges: t.judges,
                present: t.present,
                quorum: t.quorum,
                uncontested: t.uncontested.clone(),
                first_choice: t
                    .first_choice
                    .iter()
                    .map(|(k, v)| (k.to_string(), *v))
                    .collect(),
                initial,
                unanimous_final: t.unanimous_final,
                changed_votes: t.changed_votes,
                tie_break: t.tie_break.clone(),
                rate_limited: state.quota.iter().map(|q| q.seat.clone()).collect(),
            },
        });
    }

    let notes = |key: &'static str, title: &str, tone: Tone, lines: Vec<String>| {
        (!lines.is_empty()).then(|| Section::Notes {
            head: head(title, tone, true),
            key,
            lines,
        })
    };
    if state.tally.is_some() {
        sections.extend(notes(
            "quota_details",
            "unavailable seats",
            Tone::Warn,
            state
                .quota
                .iter()
                .map(|loss| {
                    if loss.cause == crate::agent::QuotaCause::Authentication {
                        format!("{} ({}: re-authenticate)", loss.seat, loss.agent)
                    } else {
                        format!("{} (usage limit)", loss.seat)
                    }
                })
                .collect(),
        ));
    }
    sections.extend(notes(
        "handovers",
        "seats handed over",
        Tone::Warn,
        state
            .handovers
            .iter()
            .map(|h| {
                format!(
                    "{}  {} -> {}  ({}: {})",
                    h.seat, h.from, h.to, h.node, h.reason
                )
            })
            .collect(),
    ));
    sections.extend(notes(
        "withheld",
        "withheld from commit",
        Tone::Warn,
        state
            .withheld
            .iter()
            .map(|w| {
                format!(
                    "{}  ({} lockfile; the directory uses {})",
                    w.path, w.manager, w.kept_by
                )
            })
            .collect(),
    ));

    if let Some(recovery) = &state.recovery {
        use crate::recovery::Repair;
        let mut lines = vec![recovery.summary()];
        if recovery.criteria_inherited {
            lines.push("the task's own completion criteria were kept".to_owned());
        }
        let tone = match &recovery.repair {
            Repair::NotStarted => Tone::Neutral,
            Repair::WaitingForRestore { .. } => {
                lines.push("repair: waiting to restore and retry".to_owned());
                Tone::Warn
            }
            Repair::Started { .. } => {
                lines.push("repair: unfinished".to_owned());
                Tone::Warn
            }
            Repair::Done {
                failed: Some(why), ..
            } => {
                lines.push(format!("repair: nothing kept: {why}"));
                Tone::Warn
            }
            Repair::Done {
                committed: true, ..
            } => {
                lines.push("repair: committed".to_owned());
                Tone::Ok
            }
            Repair::Done { .. } => {
                lines.push("repair: no commit".to_owned());
                Tone::Neutral
            }
        };
        sections.extend(notes("recovery", "recovery", tone, lines));
    }

    if let Some(g) = &state.graft {
        let view = graft_view(state, g, graft);
        let tone = match view.outcome {
            "applied" if view.unconfirmed_count == 0 && !view.requested.is_empty() => Tone::Ok,
            "applied" => Tone::Neutral,
            _ => Tone::Warn,
        };
        sections.push(Section::Graft {
            head: head("graft", tone, true),
            graft: view,
        });
    }

    if !state.reviews.is_empty() {
        let n = state.reviews.len();
        let rounds: Vec<RoundView> = state
            .reviews
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let flaked = state.verify_flakes.iter().any(|f| f.round == Some(r.round));
                round_view(r, i + 1 == n, flaked)
            })
            .collect();
        let handed_off = state.handed_off_with_open_findings().then(|| {
            format!(
                "handed off with {} finding(s) still open - gate and e2e were green; see above \
                 for what a person should still look at",
                state.open_findings().len()
            )
        });
        let tone = if handed_off.is_some() {
            Tone::Warn
        } else {
            rounds.last().map_or(Tone::Neutral, |r| r.tone)
        };
        sections.push(Section::Review {
            head: head("review + verification", tone, true),
            rounds,
            handed_off,
        });
    }

    sections.extend(notes(
        "sync_only",
        "base synchronization only",
        Tone::Neutral,
        state
            .sync_only_passes
            .iter()
            .map(crate::base_sync_only::Pass::report_line)
            .collect(),
    ));

    if !state.verify_flakes.is_empty() {
        let lines: Vec<String> = state
            .verify_flakes
            .iter()
            .map(|f| {
                let tracked = match (&f.task, &f.filing_error) {
                    (Some(task), _) if f.filed => format!("filed task {task}"),
                    (Some(task), _) => format!("already tracked by task {task}"),
                    (None, Some(why)) => format!("no task filed: {why}"),
                    (None, None) => "no task filed".to_owned(),
                };
                format!(
                    "`{}` failed, then passed on the same commit {} ({}); {tracked}",
                    f.command,
                    short(&f.head),
                    f.context
                )
            })
            .collect();
        sections.extend(notes(
            "verify_flakes",
            "flaky verification",
            Tone::Warn,
            lines,
        ));
    }

    if !state.merge_repairs.is_empty() {
        let mut lines = Vec::new();
        for repair in &state.merge_repairs {
            lines.push(format!(
                "question {}  head {}  {:?}\n{}",
                repair.question,
                crate::run::short_of(&repair.head),
                repair.phase,
                repair.pr
            ));
            if let Some(why) = &repair.failure {
                lines.push(format!("held: {why}"));
            }
            if let Some(round) = repair.reviews.last() {
                for finding in round.reviews.iter().flat_map(|review| &review.findings) {
                    lines.push(format!(
                        "original [{}] {:?}: {}",
                        finding.id, finding.severity, finding.title
                    ));
                }
                for (seat, _, vote) in round.final_votes() {
                    lines.push(format!("original reviewer #{seat}: {vote:?}"));
                }
            }
        }
        lines.push(
            "Repair never approves a merge; updated results require a fresh owner decision."
                .to_owned(),
        );
        sections.extend(notes(
            "merge_repairs",
            "merge-gate repairs",
            Tone::Warn,
            lines,
        ));
    }

    if !state.operator_fixes.is_empty() {
        sections.push(Section::OperatorFixes {
            head: head("operator fix(es)", Tone::Neutral, true),
            requests: state
                .operator_fixes
                .iter()
                .map(|req| OperatorFixView {
                    requested_at: req.requested_at.to_string(),
                    stale: req.stale,
                    reason: req.reason.clone(),
                    findings: req
                        .findings
                        .iter()
                        .map(|f| {
                            let (outcome, why) = match &f.outcome {
                                OperatorFixOutcome::Pending => ("pending", None),
                                OperatorFixOutcome::Addressed => ("addressed", None),
                                OperatorFixOutcome::Rejected { why } => {
                                    ("rejected", Some(why.clone()))
                                }
                                OperatorFixOutcome::Unreported => ("unreported", None),
                            };
                            OperatorFindingRow {
                                id: f.id.clone(),
                                severity: severity_name(f.severity),
                                title: f.title.clone(),
                                outcome,
                                why,
                            }
                        })
                        .collect(),
                    follow_up_review_run: req.follow_up_review_run.clone(),
                    unverified_commit: req.follow_up_review_run.is_none()
                        && req.fix.as_ref().is_some_and(|fx| fx.committed),
                })
                .collect(),
        });
    }

    if let Some(bs) = &state.base_sync {
        let (st, tone) = if bs.already_in.is_some() {
            ("already_in", Tone::Neutral)
        } else if state.resource_block.is_some() {
            ("resource_wait", Tone::Warn)
        } else if crate::repair_budget::legacy::legacy_sequencer_head(state).is_some() {
            ("sequencer-infrastructure", Tone::Warn)
        } else if bs.conflict.is_some() {
            (
                match state.base_sync_recovery.stop.as_ref().map(|s| &s.kind) {
                    Some(crate::base_sync_recovery::StopKind::Exhausted) => "exhausted",
                    Some(crate::base_sync_recovery::StopKind::Publication) => "publication",
                    Some(crate::base_sync_recovery::StopKind::Divergence) => "divergence",
                    Some(crate::base_sync_recovery::StopKind::Conflict) => "conflict",
                    _ => "stopped",
                },
                Tone::Fail,
            )
        } else if state.stale_pr().is_some() {
            ("stale", Tone::Warn)
        } else if bs.behind == 0 {
            ("in_sync", Tone::Ok)
        } else {
            ("behind", Tone::Warn)
        };
        sections.push(Section::BaseSync {
            head: head("base sync", tone, true),
            base_sync: BaseSyncView {
                base_branch: state.base_branch.clone(),
                tip: short(&bs.tip),
                state: st,
                behind: bs.behind,
                attempts: bs.attempts,
                episode_used: state.base_episode_used(),
                episode_limit: crate::graph::BASE_SYNC_ROUNDS,
                next_action: state
                    .stale_pr_cause()
                    .unwrap_or_else(|| state.base_sync_next_action()),
                conflict: bs.conflict.clone(),
                already_in: bs
                    .already_in
                    .as_ref()
                    .map(|a| format!("{} ({} match)", a.names(), a.proof.as_str())),
            },
        });
    }

    if !state.pre_gate.is_empty() {
        let all_ok = state.pre_gate.iter().all(CommandOutcome::ok);
        sections.push(Section::PreGate {
            head: head(
                "pre_gate",
                if all_ok { Tone::Ok } else { Tone::Warn },
                !all_ok,
            ),
            commands: state.pre_gate.iter().map(|o| command(o, true)).collect(),
            committed: state.pre_gate_commit.as_deref().map(short),
        });
    }

    if let Some(e) = &state.head_e2e
        && !e.outcomes.is_empty()
    {
        sections.push(Section::Verification {
            head: head(
                "current head e2e",
                if e.passed { Tone::Ok } else { Tone::Fail },
                !e.passed,
            ),
            key: "head_e2e",
            commit: short(&e.head),
            passed: e.passed,
            commands: e.outcomes.iter().map(|o| command(o, false)).collect(),
        });
    }

    if let Some(e) = &state.gate_repair_e2e
        && !e.outcomes.is_empty()
    {
        sections.push(Section::Verification {
            head: head(
                "gate repair e2e",
                if e.passed { Tone::Ok } else { Tone::Fail },
                !e.passed,
            ),
            key: "gate_repair_e2e",
            commit: short(&e.head),
            passed: e.passed,
            commands: e.outcomes.iter().map(|o| command(o, false)).collect(),
        });
    }

    match state.gate_status() {
        GateStatus::NotRun => {}
        gs => {
            let st = match gs {
                GateStatus::NotConfigured => "not_configured",
                GateStatus::Passed => "passed",
                _ => "failed",
            };
            sections.push(Section::Gate {
                head: head(
                    "gate",
                    if gs == GateStatus::NotConfigured {
                        Tone::Neutral
                    } else if gs.ok() {
                        Tone::Ok
                    } else {
                        Tone::Fail
                    },
                    true,
                ),
                status: st,
                commands: state.gate.iter().map(|o| command(o, false)).collect(),
            });
        }
    }

    if let Some(m) = &state.merge {
        let by_design = m.mode == MergeMode::None;
        let (st, tone) = if by_design {
            ("not_landed_by_design", Tone::Neutral)
        } else if m.empty {
            ("empty", Tone::Warn)
        } else if m.ok && state.status == crate::run::RunStatus::Merged {
            ("ok", Tone::Ok)
        } else if m.ok && m.mode == MergeMode::Pr {
            ("published", Tone::Neutral)
        } else {
            ("not_merged", Tone::Warn)
        };
        sections.push(Section::Merge {
            head: head("merge", tone, true),
            merge: MergeView {
                mode: format!("{:?}", m.mode).to_lowercase(),
                state: st,
                detail: m.detail.clone(),
                branch: by_design
                    .then(|| state.winner().map(|w| w.branch.clone()))
                    .flatten(),
                squash_caveat: by_design && state.config.merge.style == MergeStyle::Squash,
                red_at_merge: state
                    .pr
                    .as_ref()
                    .map(|pr| pr.red_at_merge.clone())
                    .unwrap_or_default(),
            },
        });
    }

    if !state.followups.is_empty() {
        sections.push(Section::Followups {
            head: head("follow-ups", Tone::Neutral, true),
            items: state
                .followups
                .iter()
                .map(|f| FollowupRow {
                    task: crate::queue::short(&f.task).to_owned(),
                    findings: f.findings.clone(),
                })
                .collect(),
        });
    }

    sections.extend(notes(
        "release_decision_attempts",
        "release decision attempts",
        Tone::Neutral,
        state
            .bump_decision_attempts
            .iter()
            .enumerate()
            .map(|(n, attempt)| format!("{}. {}: {}", n + 1, attempt.agent, attempt.outcome))
            .collect(),
    ));

    if let Some(b) = &state.release_bump {
        let automerge = if b.skipped.is_some() && b.pr_url.is_none() {
            "skipped"
        } else if b.automerge_enabled {
            "enabled"
        } else if b.merged_directly {
            "merged_directly"
        } else if b.local {
            "local"
        } else if b.problem.is_some() {
            "failed"
        } else {
            "not_enabled"
        };
        sections.push(Section::ReleaseBump {
            head: head(
                "release bump",
                if automerge == "failed"
                    || automerge == "skipped"
                    || b.action_required.is_some()
                    || b.release.as_ref().is_some_and(|release| !release.finished)
                {
                    Tone::Warn
                } else {
                    Tone::Neutral
                },
                true,
            ),
            bump: ReleaseBumpView {
                version: b.version.clone(),
                pr_url: b.pr_url.clone(),
                automerge,
                problem: b.problem.clone(),
                action_required: b.action_required.clone(),
                skipped: b.skipped.clone(),
            },
        });
        if let Some(release) = &b.release {
            let status = if release.abandoned.is_some() {
                "intentionally abandoned"
            } else if release.finished {
                "finished"
            } else {
                release.failed.as_deref().unwrap_or("unfinished")
            };
            let mut lines = vec![format!(
                "release {} at {}: {status}",
                release.tag(),
                release.commit
            )];
            if let Some(id) = &release.abandoned {
                lines.push(format!("owner decision: {id}"));
                if let Some(failure) = &release.failed {
                    lines.push(format!("release failure: {failure}"));
                }
            }
            lines.push(format!(
                "tag on remote: {}; {} command(s) completed",
                release.tag_done, release.done
            ));
            if let Some(running) = &release.running {
                lines.push(format!("started step: {running}"));
            }
            for step in &release.log {
                let code = step.code.map_or("none".to_owned(), |code| code.to_string());
                let mut line = format!("{} (exit {code})", step.name);
                if let Some(output) = &step.output {
                    line.push_str(" output ");
                    line.push_str(output);
                }
                if !step.tail.is_empty() {
                    line.push('\n');
                    line.push_str(&step.tail);
                }
                lines.push(line);
            }
            sections.extend(notes(
                "release_execution",
                "release execution",
                if release.finished {
                    Tone::Ok
                } else {
                    Tone::Warn
                },
                lines,
            ));
        }
    }

    sections.extend(notes(
        "leaks",
        "blindness warnings",
        Tone::Warn,
        state
            .leaks
            .iter()
            .map(|l| format!("{} x{} in {}", l.token, l.count, l.site))
            .collect(),
    ));

    if let Some(w) = state.winner()
        && !w.folded
    {
        sections.push(Section::WinnerWorktree {
            head: head("winner worktree", Tone::Neutral, true),
            worktree: w.worktree.display().to_string(),
            branch: w.branch.clone(),
            provisional: !met_quorum,
        });
    }

    sections.extend(jobs_section(state));

    RunReportView {
        schema: SCHEMA,
        header: Header {
            id: state.id.clone(),
            status: state.status.display_label().to_owned(),
            tone: status_tone(state),
            unmerged_by_design: state.unmerged_by_design(),
            needs_attention: state.needs_attention(),
            repo: state.repo.display().to_string(),
            base_branch: state.base_branch.clone(),
            base_commit: short(&state.base_commit),
            created: state.created_local(),
            task: first_line(&state.instruction),
            origin: crate::run::origin_label(state.origin.as_ref()),
            startup: state.startup.as_ref().map(|startup| {
                format!(
                    "{} branch={} stage={} complete={}",
                    startup.kind,
                    startup.branch.as_deref().unwrap_or("-"),
                    startup.stage,
                    startup.complete
                )
            }),
            startup_failure: state
                .startup
                .as_ref()
                .and_then(|startup| startup.failure.clone()),
            state_dir: state.dir().display().to_string(),
        },
        sections,
        active_seats: crate::report::active_seats(state, live),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::run::{CommandOutcome, FixRecord, ReviewRecord, Tally};
    use crate::verdict::Rejection;
    use std::path::PathBuf;

    fn state() -> RunState {
        // `build` names `state.dir()`, which reads the process-global home.
        crate::run::pin_test_home();
        RunState::new(
            PathBuf::from("/repo/magi"),
            "main".to_owned(),
            "0123456789abcdef".to_owned(),
            "Add a thing\n\nlong".to_owned(),
            Config::default(),
        )
    }

    fn finding(id: &str, severity: Severity) -> Finding {
        Finding {
            id: id.to_owned(),
            severity,
            file: Some("src/a.rs".to_owned()),
            line: Some(7),
            title: format!("title {id}"),
            detail: String::new(),
        }
    }

    fn cmd(code: Option<i32>, blocked: bool) -> CommandOutcome {
        CommandOutcome {
            command: "cargo test".to_owned(),
            code,
            output_tail: "boom\n".repeat(1_000),
            duration_ms: 5,
            resource_blocked: blocked,
            ..Default::default()
        }
    }

    fn round(n: usize) -> ReviewRound {
        let mut r: ReviewRound = serde_json::from_value(serde_json::json!({
            "round": n, "head": "abcdef0123", "reviews": []
        }))
        .expect("round");
        r.answered = 1;
        r.expected = 1;
        r.reviews.push(
            serde_json::from_value::<ReviewRecord>(serde_json::json!({
                "reviewer": 1, "agent": "a"
            }))
            .expect("record"),
        );
        r
    }

    fn tally(met: bool) -> Tally {
        serde_json::from_value(serde_json::json!({
            "first_choice": {"A": 1}, "borda": {"A": 2}, "winner": "A",
            "unanimous_initial": true, "deliberated": false, "changed_votes": 0,
            "unanimous_final": true, "judges": 3, "present": if met { 3 } else { 1 },
            "quorum": 2, "met_quorum": met, "rankings": 1
        }))
        .expect("tally")
    }

    fn kinds(v: &RunReportView) -> Vec<String> {
        serde_json::to_value(&v.sections)
            .expect("json")
            .as_array()
            .expect("array")
            .iter()
            .map(|s| s["kind"].as_str().expect("kind").to_owned())
            .collect()
    }

    #[test]
    fn sections_follow_the_text_report_order() {
        let mut s = state();
        s.tally = Some(tally(true));
        s.reviews.push(round(1));
        s.base_sync = Some(
            serde_json::from_value(serde_json::json!({"tip": "abc", "behind": 0, "attempts": 0}))
                .expect("sync"),
        );
        s.pre_gate.push(cmd(Some(0), false));
        s.jobs.push(
            serde_json::from_value(serde_json::json!({
                "node": "fix", "seat": "fix", "id": "j1", "description": "ls",
                "checked_at": "2026-01-01T00:00:00Z", "status": "Completed",
                "exit_code": 0, "source": "codex"
            }))
            .expect("job"),
        );
        let v = build(&s, Liveness::Unknown);
        assert_eq!(
            kinds(&v),
            [
                "candidates",
                "tally",
                "review",
                "base_sync",
                "pre_gate",
                "jobs"
            ]
        );
        let json = serde_json::to_value(&v).expect("json");
        assert_eq!(json["schema"], SCHEMA);
        let jobs = json["sections"].as_array().expect("a").last().expect("l");
        assert_eq!(jobs["default_open"], false, "jobs start collapsed");
        assert_eq!(jobs["groups"][0]["jobs"][0]["status"], "completed");
    }

    fn note<'a>(json: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
        json["sections"]
            .as_array()
            .expect("sections")
            .iter()
            .find(|section| section["kind"] == "notes" && section["key"] == key)
            .expect("note")
    }

    #[test]
    fn recovery_notes_preserve_the_recorded_repair_state_and_tone() {
        for (repair, expected, tone) in [
            (serde_json::json!("not-started"), None, "neutral"),
            (
                serde_json::json!({"waiting-for-restore": {"before": "abc"}}),
                Some("repair: waiting to restore and retry"),
                "warn",
            ),
            (
                serde_json::json!({"started": {"before": "abc"}}),
                Some("repair: unfinished"),
                "warn",
            ),
            (
                serde_json::json!({"done": {
                    "before": "abc", "after": "def", "committed": true, "failed": null
                }}),
                Some("repair: committed"),
                "ok",
            ),
            (
                serde_json::json!({"done": {
                    "before": "abc", "after": "abc", "committed": false, "failed": null
                }}),
                Some("repair: no commit"),
                "neutral",
            ),
            (
                serde_json::json!({"done": {
                    "before": "abc", "after": "abc", "committed": false,
                    "failed": "restore failed\ninspect the checkout"
                }}),
                Some("repair: nothing kept: restore failed\ninspect the checkout"),
                "warn",
            ),
        ] {
            let mut s = state();
            s.recovery = Some(
                serde_json::from_value(serde_json::json!({
                    "from_run": "20260902-140501-1234", "generation": 1,
                    "mode": "full-review", "reasons": ["head moved\nreview it again"],
                    "criteria_inherited": true, "repair": repair
                }))
                .expect("recovery"),
            );
            let json = serde_json::to_value(build(&s, Liveness::Unknown)).expect("view");
            let recovery = note(&json, "recovery");
            assert_eq!(recovery["title"], "recovery");
            assert_eq!(recovery["tone"], tone);
            assert_eq!(recovery["default_open"], true);
            assert_eq!(
                recovery["lines"][0],
                s.recovery.as_ref().expect("record").summary()
            );
            assert!(
                recovery["lines"][0]
                    .as_str()
                    .unwrap()
                    .contains("head moved\nreview it again")
            );
            assert_eq!(
                recovery["lines"][1],
                "the task's own completion criteria were kept"
            );
            if let Some(expected) = expected {
                assert_eq!(recovery["lines"][2], expected);
            } else {
                assert_eq!(recovery["lines"].as_array().unwrap().len(), 2);
            }
        }
    }

    #[test]
    fn reviewer_final_votes_and_verification_times_keep_initial_evidence() {
        let mut s = state();
        let mut r = round(1);
        r.verified_head = Some("fedcba9876543210".to_owned());
        r.verified_at = Some("2026-09-02T14:05:01Z".parse().expect("timestamp"));
        r.reviews = serde_json::from_value(serde_json::json!([
            {"reviewer": 1, "agent": "one", "vote": "reject",
             "summary": "Initial **concern**.\n\nNeeds inspection."},
            {"reviewer": 2, "agent": "two", "vote": "approve"},
            {"reviewer": 3, "agent": "legacy"}
        ]))
        .expect("reviewers");
        r.reconsideration = serde_json::from_value(serde_json::json!([
            {"reviewer": 1, "agent": "one", "vote": "approve_with_findings",
             "reason": "Resolved the blocker.\nStill one minor issue."},
            {"reviewer": 2, "agent": "two", "vote": null, "failed": "lost\nconnection"}
        ]))
        .expect("revotes");
        s.reviews = vec![r, round(2)];
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).expect("view");
        let rounds = &json["sections"][1]["rounds"];
        let first = &rounds[0];
        assert_eq!(first["verified_head"], "fedcba9");
        assert_eq!(first["verified_at"], "2026-09-02T14:05:01Z");
        assert!(rounds[1]["verified_head"].is_null());
        assert!(
            rounds[1]["verified_at"].is_null(),
            "old records stay unknown"
        );
        assert_eq!(first["reviewers"][0]["vote"], "reject");
        assert_eq!(first["reviewers"][0]["final_vote"], "approve_with_findings");
        assert_eq!(
            first["reviewers"][1]["final_vote"], "approve",
            "lost revote retains initial vote"
        );
        assert!(first["reviewers"][2]["final_vote"].is_null());
        assert_eq!(
            first["reviewers"][0]["reason"],
            "Initial **concern**.\n\nNeeds inspection."
        );
        assert!(
            !first["reviewers"][0]["reason_md"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            first["reconsideration"][0]["reason"],
            "Resolved the blocker.\nStill one minor issue."
        );
        assert_eq!(
            first["reconsideration"][1]["reason"],
            "no revote (lost\nconnection)"
        );
        assert!(
            !first["reconsideration"][0]["reason_md"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            !first["reconsideration"][1]["reason_md"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn merge_repairs_and_release_execution_keep_facts_order_and_multiline_text() {
        let mut s = state();
        s.startup = Some(crate::run::Startup {
            kind: "review".into(),
            branch: Some("topic".into()),
            stage: "fetch".into(),
            complete: false,
            failure: Some("fetch refused\ncredentials expired".into()),
        });
        let mut original = round(1);
        original.reviews[0].vote = Some(ReviewVote::Reject);
        original.reviews[0].findings = vec![finding("R1-1-1", Severity::Major)];
        original.reconsideration = serde_json::from_value(serde_json::json!([{
            "reviewer": 1, "agent": "a", "vote": "approve_with_findings",
            "reason": "nonblocking after reconsideration"
        }]))
        .unwrap();
        s.merge_repairs.push(crate::run::MergeRepair {
            question: "question-42".into(),
            head: "abcdef012345".into(),
            pr: "https://example.test/pull/42".into(),
            reviews: vec![original],
            gate: vec![],
            gate_head: None,
            gate_fixes: vec![],
            pre_gate: vec![],
            phase: crate::run::MergeRepairPhase::Failed,
            failure: Some("owner decision required\ninspect new results".into()),
        });
        s.bump_decision_attempts = vec![
            crate::bump::DecisionAttempt {
                agent: "first".into(),
                outcome: "unavailable".into(),
            },
            crate::bump::DecisionAttempt {
                agent: "second".into(),
                outcome: "patch\naccepted".into(),
            },
        ];
        s.release_bump = Some(crate::run::ReleaseBump {
            version: Some("1.2.3".into()),
            local: true,
            problem: Some("publish failed\nregistry refused".into()),
            release: Some(crate::release_local::Job {
                version: "1.2.3".into(),
                commit: "fedcba9876543210".into(),
                tag_done: true,
                done: 1,
                failed: Some("registry refused\ntry after approval".into()),
                log: vec![crate::release_local::StepLog {
                    name: "cargo publish".into(),
                    code: Some(1),
                    tail: "first output line\nsecond output line".into(),
                    output: Some("/logs/publish.log".into()),
                }],
                ..Default::default()
            }),
            ..Default::default()
        });
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).expect("view");
        assert_eq!(json["schema"], 1);
        assert_eq!(
            json["header"]["startup"],
            "review branch=topic stage=fetch complete=false"
        );
        assert_eq!(
            json["header"]["startup_failure"],
            "fetch refused\ncredentials expired"
        );
        let repairs = note(&json, "merge_repairs");
        assert_eq!(repairs["tone"], "warn");
        assert_eq!(
            repairs["lines"][0],
            "question question-42  head abcdef012345  Failed\nhttps://example.test/pull/42"
        );
        assert_eq!(
            repairs["lines"][1],
            "held: owner decision required\ninspect new results"
        );
        assert_eq!(repairs["lines"][2], "original [R1-1-1] Major: title R1-1-1");
        assert_eq!(
            repairs["lines"][3],
            "original reviewer #1: ApproveWithFindings"
        );
        assert_eq!(
            repairs["lines"][4],
            "Repair never approves a merge; updated results require a fresh owner decision."
        );
        let attempts = note(&json, "release_decision_attempts");
        assert_eq!(attempts["tone"], "neutral");
        assert_eq!(
            attempts["lines"],
            serde_json::json!(["1. first: unavailable", "2. second: patch\naccepted"])
        );
        assert_eq!(
            json["sections"][3]["bump"]["problem"],
            "publish failed\nregistry refused"
        );
        let execution = note(&json, "release_execution");
        assert_eq!(execution["tone"], "warn");
        assert_eq!(
            execution["lines"][0],
            "release v1.2.3 at fedcba9876543210: registry refused\ntry after approval"
        );
        assert_eq!(
            execution["lines"][1],
            "tag on remote: true; 1 command(s) completed"
        );
        assert_eq!(
            execution["lines"][2],
            "cargo publish (exit 1) output /logs/publish.log\nfirst output line\nsecond output line"
        );
        let labels: Vec<_> = json["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|section| {
                section["key"]
                    .as_str()
                    .or_else(|| section["kind"].as_str())
                    .unwrap()
            })
            .collect();
        assert_eq!(
            labels,
            [
                "candidates",
                "merge_repairs",
                "release_decision_attempts",
                "release_bump",
                "release_execution"
            ]
        );

        let release = s.release_bump.as_mut().unwrap().release.as_mut().unwrap();
        release.abandoned = Some("decision-1".into());
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).unwrap();
        let execution = note(&json, "release_execution");
        assert_eq!(execution["tone"], "warn");
        assert_eq!(
            execution["lines"][0],
            "release v1.2.3 at fedcba9876543210: intentionally abandoned"
        );
        assert_eq!(execution["lines"][1], "owner decision: decision-1");
        assert_eq!(
            execution["lines"][2],
            "release failure: registry refused\ntry after approval"
        );
        s.release_bump
            .as_mut()
            .unwrap()
            .release
            .as_mut()
            .unwrap()
            .abandoned = None;

        let release = s.release_bump.as_mut().unwrap().release.as_mut().unwrap();
        release.failed = None;
        release.running = Some("cargo publish".into());
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).unwrap();
        let execution = note(&json, "release_execution");
        assert_eq!(execution["tone"], "warn");
        assert_eq!(
            execution["lines"][0],
            "release v1.2.3 at fedcba9876543210: unfinished"
        );
        assert_eq!(execution["lines"][2], "started step: cargo publish");

        let release = s.release_bump.as_mut().unwrap().release.as_mut().unwrap();
        release.finished = true;
        release.running = None;
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).unwrap();
        assert_eq!(note(&json, "release_execution")["tone"], "ok");
        assert_eq!(
            note(&json, "release_execution")["lines"][0],
            "release v1.2.3 at fedcba9876543210: finished"
        );
    }

    #[test]
    fn judge_reasons_preserve_candidate_keys_and_markdown_bodies() {
        let mut s = state();
        s.judgements = serde_json::from_value(serde_json::json!([{
            "judge": 1, "seat": "judge-1", "agent": "judge", "ranking": ["A", "B"],
            "reasons": {"A": "**Better** tests.\n\nKeeps the API.", "B": "Drops validation."}
        }]))
        .unwrap();
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).unwrap();
        let judge = &json["sections"][1]["judges"][0];
        assert_eq!(judge["reasons"]["A"], "**Better** tests.\n\nKeeps the API.");
        assert_eq!(judge["reasons"]["B"], "Drops validation.");
        assert!(!judge["reasons_md"]["A"].as_array().unwrap().is_empty());
        assert!(!judge["reasons_md"]["B"].as_array().unwrap().is_empty());
    }

    #[test]
    fn no_change_summaries_and_quota_recovery_guidance_are_not_lost() {
        let mut s = state();
        s.candidates = serde_json::from_value(serde_json::json!([
            {
                "index": 0, "label": "A", "agent": "a", "branch": "a", "worktree": "/a",
                "empty": true, "folded": true, "summary": "Already covered.\nNo patch needed."
            },
            {
                "index": 1, "label": "B", "agent": "b", "branch": "b", "worktree": "/b",
                "empty": true, "folded": true, "summary": " \n "
            }
        ]))
        .unwrap();
        s.tally = Some(tally(false));
        s.quota = serde_json::from_value(serde_json::json!([
            {
                "seat": "judge-1", "node": "judge", "at": "2026-09-02T14:05:01Z",
                "agent": "signed-out", "cause": "authentication"
            },
            {"seat": "judge-2", "node": "judge", "at": "2026-09-02T14:05:01Z"}
        ]))
        .unwrap();
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).unwrap();
        let candidates = &json["sections"][0]["items"];
        assert_eq!(candidates[0]["state"], "no_change");
        assert_eq!(
            candidates[0]["detail"],
            "Already covered.\nNo patch needed."
        );
        assert_eq!(candidates[1]["state"], "no_change");
        assert!(candidates[1]["detail"].is_null());
        assert_eq!(
            json["sections"][1]["tally"]["rate_limited"],
            serde_json::json!(["judge-1", "judge-2"]),
            "the existing seat list remains compatible"
        );
        let unavailable = note(&json, "quota_details");
        assert_eq!(unavailable["tone"], "warn");
        assert_eq!(
            unavailable["lines"],
            serde_json::json!([
                "judge-1 (signed-out: re-authenticate)",
                "judge-2 (usage limit)"
            ])
        );
    }

    #[test]
    fn a_stalled_tally_is_never_decided() {
        let mut s = state();
        s.tally = Some(tally(false));
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).expect("json");
        let t = json["sections"]
            .as_array()
            .expect("a")
            .iter()
            .find(|x| x["kind"] == "tally")
            .expect("tally");
        assert_eq!(t["tally"]["met_quorum"], false);
        assert_eq!(t["tally"]["decided"], false);
        assert_eq!(t["tally"]["provisional"], true);
        assert_eq!(t["tone"], "fail");
    }

    #[test]
    fn findings_keep_severity_blocking_and_what_the_fixer_said() {
        let mut s = state();
        let mut r = round(1);
        r.reviews[0].findings = vec![
            finding("R1-1-1", Severity::Blocker),
            finding("R1-1-2", Severity::Major),
            finding("R1-1-3", Severity::Minor),
            finding("R1-1-4", Severity::Nit),
        ];
        r.fix = Some(
            serde_json::from_value::<FixRecord>(serde_json::json!({"agent": "f"})).expect("fix"),
        );
        let fix = r.fix.as_mut().expect("fix");
        fix.addressed = vec!["R1-1-1".to_owned()];
        fix.rejected = vec![
            Rejection {
                id: "R1-1-2".to_owned(),
                why: "not a bug".to_owned(),
            },
            Rejection {
                id: "R9-9-9".to_owned(),
                why: "unknown id".to_owned(),
            },
        ];
        s.reviews.push(r);
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).expect("json");
        let review = json["sections"]
            .as_array()
            .expect("a")
            .iter()
            .find(|x| x["kind"] == "review")
            .expect("review");
        let f = &review["rounds"][0]["findings"];
        let at = |i: usize| {
            (
                f[i]["severity"].clone(),
                f[i]["blocking"].clone(),
                f[i]["state"].clone(),
            )
        };
        assert_eq!(at(0), ("blocker".into(), true.into(), "fixed".into()));
        assert_eq!(at(1), ("major".into(), true.into(), "declined".into()));
        assert_eq!(f[1]["declined_why"], "not a bug");
        assert_eq!(at(2), ("minor".into(), false.into(), "open".into()));
        assert_eq!(at(3), ("nit".into(), false.into(), "open".into()));
        assert_eq!(
            f[4]["id"], "R9-9-9",
            "an unmatched declined id is not dropped"
        );
        assert_eq!(f[4]["state"], "declined");
    }

    #[test]
    fn a_deferred_e2e_is_not_a_failed_one() {
        let mut s = state();
        let mut deferred = round(1);
        deferred.e2e_deferred = true;
        deferred.e2e_defer_reason = Some("blocking findings".to_owned());
        let mut failed = round(2);
        failed.e2e = vec![cmd(Some(1), false)];
        let mut blocked = round(3);
        blocked.e2e = vec![cmd(None, true)];
        let none = round(4);
        s.reviews = vec![deferred, failed, blocked, none];
        let json = serde_json::to_value(build(&s, Liveness::Unknown)).expect("json");
        let rounds = &json["sections"]
            .as_array()
            .expect("a")
            .iter()
            .find(|x| x["kind"] == "review")
            .expect("review")["rounds"];
        let st = |i: usize| {
            rounds[i]["e2e"]["state"]
                .as_str()
                .expect("state")
                .to_owned()
        };
        assert_eq!(
            [st(0), st(1), st(2), st(3)],
            ["deferred", "fail", "blocked", "not_configured"]
        );
        assert_eq!(rounds[0]["e2e"]["defer_reason"], "blocking findings");
        let tail = rounds[1]["commands"][0]["output_tail"]
            .as_str()
            .expect("tail");
        assert!(tail.len() < 2_100, "output is bounded: {}", tail.len());
    }
    fn graft_json(s: &RunState, rec: Option<&crate::graft_report::Recovered>) -> serde_json::Value {
        let json = serde_json::to_value(build_with(s, Liveness::Unknown, rec)).expect("json");
        json["sections"]
            .as_array()
            .expect("a")
            .iter()
            .find(|x| x["kind"] == "graft")
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    }

    fn graft_record(outcome: crate::run::GraftOutcome) -> crate::run::GraftRecord {
        use crate::run::{GraftAdoption, GraftRejection, GraftStrength};
        crate::run::GraftRecord {
            pre: "aaaaaaaaaaaaaaaa".to_owned(),
            post: Some("bbbbbbbbbbbbbbbb".to_owned()),
            lines: Some(25),
            limit: Some(227),
            agent: Some("astra".to_owned()),
            outcome,
            requested: vec![
                GraftStrength {
                    id: "A1".into(),
                    source: 'A',
                    text: "Build Persona directly in the test".into(),
                },
                GraftStrength {
                    id: "A2".into(),
                    source: 'A',
                    text: "Cache the lookup".into(),
                },
                GraftStrength {
                    id: "A3".into(),
                    source: 'A',
                    text: "Rename the helper".into(),
                },
            ],
            adoption: Some(GraftAdoption {
                addressed: vec!["A1".into()],
                rejected: vec![GraftRejection {
                    id: "A2".into(),
                    why: "too large".into(),
                }],
                notes: "ported <script>alert(1)</script>".into(),
                reasoning: "thinking".into(),
            }),
            adoption_error: None,
        }
    }

    #[test]
    fn an_applied_graft_separates_requested_from_confirmed() {
        let mut s = state();
        s.graft = Some(graft_record(crate::run::GraftOutcome::Applied));
        s.handovers.push(crate::run::Handover {
            at: jiff::Timestamp::now(),
            node: "graft".into(),
            seat: "graft".into(),
            from: "sonnet".into(),
            to: "astra".into(),
            reason: "timed out".into(),
        });
        let g = &graft_json(&s, None)["graft"];
        assert_eq!(g["outcome"], "applied");
        assert_eq!(g["agent"], "astra");
        assert_eq!(g["handovers"][0]["from"], "sonnet");
        assert_eq!(g["lines"], 25);
        assert!(g.get("limit").is_none());
        let st: Vec<_> = g["requested"]
            .as_array()
            .expect("a")
            .iter()
            .map(|r| r["state"].as_str().expect("s").to_owned())
            .collect();
        assert_eq!(st, ["adopted", "rejected", "unreported"]);
        assert_eq!(g["requested"][1]["why"], "too large");
        assert_eq!(g["adopted_count"], 1);
        assert_eq!(g["unconfirmed_count"], 1);
        assert_eq!(g["diff_available"], true);
    }

    #[test]
    fn historical_graft_limits_are_readable_but_not_displayed() {
        let mut s = state();
        let old = serde_json::to_value(graft_record(crate::run::GraftOutcome::Applied)).unwrap();
        assert_eq!(old["limit"], 227);
        let mut record: crate::run::GraftRecord = serde_json::from_value(old).unwrap();
        assert_eq!(record.limit, Some(227));
        record.lines = None;
        s.graft = Some(record);
        let view = graft_json(&s, None);
        assert!(view["graft"]["lines"].is_null());
        assert!(view["graft"].get("limit").is_none());
        let text = crate::report::run(&s);
        assert!(text.contains("changed lines unavailable"));
        assert!(!text.contains("limit 227"));
        assert!(!text.contains("0 changed lines"));

        s.graft.as_mut().unwrap().lines = Some(25);
        let text = crate::report::run(&s);
        assert!(text.contains("25 changed lines"));
        assert!(!text.contains("limit 227"));
    }

    #[test]
    fn a_rolled_back_graft_carries_its_reason_and_no_diff() {
        let mut s = state();
        let mut g = graft_record(crate::run::GraftOutcome::RolledBack("too big".into()));
        g.post = None;
        s.graft = Some(g);
        let v = graft_json(&s, None);
        assert_eq!(v["graft"]["outcome"], "rolled_back");
        assert_eq!(v["graft"]["reason"], "too big");
        assert_eq!(v["graft"]["diff_available"], false);
        assert_eq!(v["tone"], "warn");
    }

    #[test]
    fn a_legacy_record_says_unavailable_and_claims_nothing() {
        let mut s = state();
        let mut g = graft_record(crate::run::GraftOutcome::Applied);
        g.requested.clear();
        g.adoption = None;
        s.graft = Some(g);
        let v = graft_json(&s, None);
        let reasons: Vec<_> = v["graft"]["unavailable"]
            .as_array()
            .expect("a")
            .iter()
            .map(|u| u["reason"].as_str().expect("s"))
            .collect();
        assert_eq!(reasons, ["legacy_record", "legacy_record"]);
        assert_eq!(v["graft"]["requested"].as_array().expect("a").len(), 0);
        assert_eq!(v["graft"]["adopted_count"], 0);
    }

    #[test]
    fn recovered_details_fill_a_legacy_record_and_are_marked() {
        let mut s = state();
        let mut g = graft_record(crate::run::GraftOutcome::Applied);
        let requested = std::mem::take(&mut g.requested);
        let adoption = g.adoption.take();
        s.graft = Some(g);
        let rec = crate::graft_report::Recovered {
            requested,
            adoption,
            unavailable: Vec::new(),
        };
        let g = &graft_json(&s, Some(&rec))["graft"];
        assert_eq!(g["recovered"], true);
        assert_eq!(g["requested"][0]["state"], "adopted");
    }

    #[test]
    fn agent_text_stays_text_in_the_view() {
        let mut s = state();
        let mut g = graft_record(crate::run::GraftOutcome::Applied);
        g.requested[0].text = "<img src=x onerror=alert(1)>".into();
        s.graft = Some(g);
        let v = graft_json(&s, None);
        assert_eq!(
            v["graft"]["requested"][0]["text"],
            "<img src=x onerror=alert(1)>"
        );
        // Prose goes through the markdown tree, which has no raw-HTML node.
        let notes = v["graft"]["notes_md"].to_string();
        assert!(!notes.contains("\"html\""), "{notes}");
    }
}
