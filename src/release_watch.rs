//! Watches every open release-bump pull request until it lands.
//!
//! [`crate::bump`] opens a `chore/release-vX.Y.Z` pull request; this watcher
//! reruns failed checks, waits for green and lands the approved head through
//! the ordinary repository/target landing lane, without arming auto-merge.
//!
//! It runs inside `magi serve` as its own task, like [`crate::waiter`], and is
//! tied to no run: a pending bump is coalesced across runs and outlives the
//! one that opened it. The forge is the source of truth (every open pull
//! request whose head branch starts with `chore/release-v`, in every checkout
//! magi knows); the pending marker is not consulted, so a missing one changes
//! nothing.
//!
//! - **The decision is pure.** [`decide`] maps a checks snapshot and the
//!   recorded [`WatchState`] to one [`Step`]. A forge answer that cannot be
//!   read is `Unknown`: nothing moves, not even the stall clock.
//! - **A failed run is rerun once, durably.** The run id is written to the
//!   state file *before* `gh run rerun <id> --failed` is called, so a restart
//!   never reruns twice; if the call then fails, the cost is one escalation to
//!   a human, never a rerun loop.
//! - **Escalation is a notice plus a question** ([`crate::bump::NOTICE_NODE`],
//!   no `cwd`, no run). When CI is expected, red or unknown checks never
//!   authorize a merge.
//!   Silence is a hold. The owner's choice is applied by the
//!   watcher itself on its next lap, recorded in `WatchState::applied` so an
//!   answer is applied once.
//! - **`[release] mode = "local"` replaces all of the above for that
//!   repository's release pull requests.** No check is awaited, reran or
//!   stalled on. The watcher asks the owner (`merge` / `hold`, bound to the
//!   head it observed) unless `graph.land_approval` is off, in which case it
//!   merges that head without asking. It merges with `--match-head-commit`, and after the merge
//!   drives [`crate::release_local`] - tag, then the configured commands - with
//!   its progress in the watch record. A failure is a notice and a question
//!   (`retry` / `leave it`), never a blind retry. See [`decide_local`].
//! - **Notice wording is fixed per stage** and carries only the pull request,
//!   so a repeated poll never relights it; everything that varies (job names,
//!   links) rides in the question.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::ask::{Answer, Question, Questions};
use crate::land::{self, PrLifecycle, RollupView, Verdict};
use crate::notices::{self, Link, Notice, Notices};
use crate::release_local::{self, Job};
use crate::run::RunState;

/// Pause between laps.
pub(crate) const LAP: Duration = Duration::from_secs(300);

/// How long after a rerun the forge may still report the old failure before
/// that is read as "still red". `gh run rerun` returns before the checks flip
/// to pending.
pub(crate) const RERUN_GRACE: i64 = 180;

/// Choice: rerun the failed jobs once more. The three choices are matched
/// verbatim when applied.
pub const RERUN_AGAIN: &str = "rerun again";
/// Choice: stay quiet until a check or the head changes.
pub const HOLD: &str = "hold";
/// Choice: stop watching this pull request.
pub const LEAVE_IT: &str = "leave it";
/// Choice (local mode): run the failed release again from where it stopped.
pub const RETRY: &str = "retry";

/// What one look at one pull request concludes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// Merged or closed: stop watching.
    Done,
    /// Nothing to do yet.
    Wait,
    /// The forge answer could not be read; change nothing.
    Unknown,
    /// Rerun the failed jobs of these workflow runs, once each.
    Rerun(Vec<String>),
    /// A human is needed.
    Escalate(Why),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// Still red after the one rerun, or red with nothing to rerun.
    StillRed,
    /// No progress for longer than `[daemon] release_stall_minutes`.
    Stalled,
}

/// Everything remembered about one watched pull request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WatchState {
    /// Checkout the pull request belongs to.
    pub repo: String,
    pub url: String,
    /// Head commit the rest of this record is about.
    pub head: String,
    /// Workflow runs already rerun for this head, with when (unix seconds).
    pub reruns: BTreeMap<String, i64>,
    /// Digest of the head and every check's verdict, and when it last changed.
    pub fingerprint: String,
    pub progress_at: i64,
    /// The open question asked about this pull request.
    pub question: Option<String>,
    /// Fingerprint the owner chose to hold: no new question until it changes.
    pub held: Option<String>,
    /// The owner said to leave it.
    pub ignored: bool,
    /// Question ids whose answer was already applied.
    pub applied: Vec<String>,
    /// The head the open (or last) approval question was about.
    pub asked_head: Option<String>,
    /// The head the owner held or whose merge was definitively refused.
    /// No new approval question until the head moves.
    pub held_head: Option<String>,
    /// Local mode: the run that opened this release PR, so a failed release can
    /// hold the task that run finished (the daemon marks it Done at the merge).
    pub run: Option<String>,
    /// Local mode: the task this watcher put on hold for a failed release, so a
    /// successful retry can give it back (and a restart does not hold it twice).
    pub held_task: Option<String>,
    /// Local mode: the release after the merge.
    pub job: Option<Job>,
    /// Set when this pull request was last seen as a local-mode release, so a
    /// lap that cannot read the config does not fall back to Actions rules.
    pub local: bool,
    /// An Actions-mode approval uses the same head fields as local mode.
    pub actions_approval: bool,
    /// Target branch of a possibly submitted merge. Saved before the lane
    /// receipt, so even a restart after retargeting can find that receipt.
    pub merge_base: Option<String>,
    /// Asynchronous update request (old head and submission time). Kept
    /// through final CI; a restart observes it rather than replaying it.
    pub base_update: Option<(String, i64)>,
}

impl WatchState {
    /// Whether this record belongs to a local-mode release. Records written
    /// before `local` existed lack the flag, but only local mode ever sets
    /// `run`, `asked_head`, `held_head` or `job`.
    fn is_local(&self) -> bool {
        self.local
            || self.run.is_some()
            || self.job.is_some()
            || (!self.actions_approval && (self.asked_head.is_some() || self.held_head.is_some()))
    }
}

pub(crate) fn is_failed(v: Verdict) -> bool {
    v == Verdict::Fail
}

/// Digest of what "progress" means: the head and every check's verdict.
pub(crate) fn fingerprint(snap: &RollupView) -> String {
    let mut parts: Vec<String> = snap
        .checks
        .iter()
        .map(|c| format!("{}={:?}", c.name, c.verdict))
        .collect();
    parts.sort();
    format!("{}|{}", snap.head, parts.join(","))
}

/// Fold a fresh snapshot into the record: a new head forgets the old head's
/// reruns, and a changed fingerprint restarts the stall clock.
pub(crate) fn observe(st: &mut WatchState, snap: &RollupView, now: i64) {
    if st.head != snap.head {
        st.reruns.clear();
        st.head = snap.head.clone();
    }
    let fp = fingerprint(snap);
    if st.fingerprint != fp {
        st.fingerprint = fp;
        st.progress_at = now;
    }
}

/// Decide what to do about a pull request. `snap` is `None` when the forge
/// could not be read. `stall_secs == 0` disables the stall rule.
pub(crate) fn decide(
    snap: Option<&RollupView>,
    st: &WatchState,
    now: i64,
    stall_secs: i64,
) -> Step {
    let Some(snap) = snap else {
        return Step::Unknown;
    };
    if snap.state != PrLifecycle::Open {
        return Step::Done;
    }
    if st.ignored || st.held.as_deref() == Some(fingerprint(snap).as_str()) {
        return Step::Wait;
    }

    let any_pending = snap.checks.iter().any(|c| c.verdict == Verdict::Pending);
    // A run is complete once none of its own checks is still pending; another
    // run's pending job says nothing about it.
    let complete = |run: &str| {
        !snap
            .checks
            .iter()
            .any(|c| c.verdict == Verdict::Pending && c.run.as_deref() == Some(run))
    };
    let mut fresh = Vec::new();
    let mut spent_recently = false;
    let mut spent = false;
    let mut external = false;
    for c in snap.checks.iter().filter(|c| is_failed(c.verdict)) {
        match c.run.as_deref() {
            None => external = true,
            Some(run) if !complete(run) => {}
            Some(run) => match st.reruns.get(run) {
                None => {
                    if !fresh.iter().any(|r: &String| r == run) {
                        fresh.push(run.to_owned());
                    }
                }
                Some(&at) if now - at < RERUN_GRACE => spent_recently = true,
                Some(_) => spent = true,
            },
        }
    }
    if !fresh.is_empty() {
        return Step::Rerun(fresh);
    }
    if spent_recently {
        return Step::Wait;
    }
    if spent || (external && !any_pending) {
        return Step::Escalate(Why::StillRed);
    }
    if stall_secs > 0 && now - st.progress_at >= stall_secs {
        return Step::Escalate(Why::Stalled);
    }
    Step::Wait
}

/// `owner/repo#N` out of a pull request url, the stable name for notices.
pub(crate) fn pr_key(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let mut it = rest.split('/');
    let _host = it.next()?;
    let owner = it.next()?;
    let repo = it.next()?;
    if it.next()? != "pull" {
        return None;
    }
    let n: String = it
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (!n.is_empty()).then(|| format!("{owner}/{repo}#{n}"))
}

fn notice_key(pr: &str) -> String {
    format!("release-pr:{pr}")
}

/// Fixed per stage: no counts, times or job names.
fn rerun_message(pr: &str) -> String {
    format!("Release PR {pr}: failed checks were rerun once")
}

fn human_message(pr: &str) -> String {
    format!("Release PR {pr} is stuck and needs a human")
}

fn failed_workflows(snap: &RollupView) -> Vec<String> {
    snap.checks
        .iter()
        .filter(|c| is_failed(c.verdict))
        .filter_map(|c| c.run.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn maintenance_choices(snap: &RollupView) -> Vec<String> {
    let mut choices = vec![HOLD.to_owned(), LEAVE_IT.to_owned()];
    if !failed_workflows(snap).is_empty() {
        choices.insert(0, RERUN_AGAIN.to_owned());
    }
    choices
}

fn question_detail(snap: &RollupView, why: Why, st: &WatchState) -> String {
    let mut s = String::new();
    s.push_str(&format!("Pull request: {}\n\n", snap.url));
    s.push_str(match why {
        Why::StillRed => "Checks are still red after the failed jobs were rerun once.\n\n",
        Why::Stalled => "The pull request has made no progress for too long.\n\n",
    });
    let failed: Vec<_> = snap
        .checks
        .iter()
        .filter(|c| is_failed(c.verdict))
        .collect();
    if failed.is_empty() {
        s.push_str("No check is failing.\n");
    } else {
        s.push_str("Failed jobs:\n");
        for c in failed {
            match &c.url {
                Some(u) => s.push_str(&format!("- {} ({u})\n", c.name)),
                None => s.push_str(&format!("- {}\n", c.name)),
            }
        }
    }
    s.push_str(&format!(
        "\nWorkflow runs rerun so far: {}.\n\n\
         - `{RERUN_AGAIN}`: rerun the failed jobs once more.\n\
         - `{HOLD}`: stay quiet until a check or the head changes.\n\
         - `{LEAVE_IT}`: stop watching this pull request.\n\n\
         Red checks never authorize a merge; silence is a hold.\n",
        st.reruns.len()
    ));
    if failed_workflows(snap).is_empty() {
        s = s.replace(
            &format!("- `{RERUN_AGAIN}`: rerun the failed jobs once more.\n"),
            "",
        );
    }
    s
}

/// Where the owner's approval stands, as far as [`decide_local`] cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Approved {
    /// No question was filed (or it is gone).
    NoQuestion,
    /// Filed, not answered.
    Open,
    /// The owner said `merge`.
    Merge,
    /// The owner said anything else, or it was abandoned: silence is a hold.
    Hold,
}

/// What one look at an open local-mode release pull request concludes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalStep {
    /// Nothing to do now.
    Wait,
    /// Ask the owner whether to merge this head.
    Ask,
    /// Merge, pinned to this head.
    Merge(String),
    /// Remember the owner's no for this head and stay quiet until it moves.
    Hold(String),
}

/// Decide an *open* local-mode pull request. No I/O, and no CI: nothing is
/// awaited, rerun or stalled on, because nothing will ever report. The head is
/// what the owner approved: an answer about an older head asks again.
///
/// `ask_first` is `graph.land_approval`. When it is off, a head nobody has been
/// asked about is merged straight away, pinned to that head; an approval
/// question that is already open is still respected.
pub(crate) fn decide_local(
    head: &str,
    st: &WatchState,
    approved: Approved,
    ask_first: bool,
) -> LocalStep {
    if st.ignored || st.held_head.as_deref() == Some(head) {
        return LocalStep::Wait;
    }
    let about_this_head = st.asked_head.as_deref() == Some(head);
    match approved {
        Approved::Open => LocalStep::Wait,
        Approved::NoQuestion if !ask_first => LocalStep::Merge(head.to_owned()),
        Approved::NoQuestion => LocalStep::Ask,
        Approved::Merge if about_this_head => LocalStep::Merge(head.to_owned()),
        Approved::Hold if about_this_head => LocalStep::Hold(head.to_owned()),
        // The head moved after the question was filed.
        Approved::Merge | Approved::Hold if !ask_first => LocalStep::Merge(head.to_owned()),
        Approved::Merge | Approved::Hold => LocalStep::Ask,
    }
}

/// Start watching a release pull request before the first lap sees it, so one
/// merged within a lap of being opened still gets released. Never overwrites.
pub(crate) fn register(home: &Path, repo: &Path, url: &str, run: &str, local: bool) {
    let Some(pr) = pr_key(url) else {
        return;
    };
    let w = Watcher::new(Box::new(GhForge), home.to_path_buf());
    let Ok(Some(_claim)) = w.claim(&pr) else {
        return;
    };
    if w.state_path(&pr).exists() {
        return;
    }
    let st = WatchState {
        repo: repo.to_string_lossy().into_owned(),
        url: url.to_owned(),
        run: local.then(|| run.to_owned()),
        local,
        ..WatchState::default()
    };
    w.save(&pr, &st);
}

/// Saved explicit ownership links, loaded only for batches with watch questions.
pub(crate) fn states_for_questions(home: &Path, questions: &[Question]) -> Vec<WatchState> {
    if !questions
        .iter()
        .any(|q| q.node == crate::bump::NOTICE_NODE && q.seat == "release-watch")
    {
        return Vec::new();
    }
    Watcher::new(Box::new(GhForge), home.to_path_buf()).stored()
}

/// The watch record whose open question is `question_id`, read from the magi
/// `home`. `None` when no record names it (never guessed from the text).
pub(crate) fn state_for_question(home: &Path, question_id: &str) -> Option<WatchState> {
    Watcher::new(Box::new(GhForge), home.to_path_buf())
        .stored()
        .into_iter()
        .find(|s| s.question.as_deref() == Some(question_id))
}

/// Quiet watcher effects retain receipts even after the PR watch is retired.
pub(crate) fn quiet_effect_applied(home: &Path, q: &Question) -> Result<bool> {
    if q.node != crate::bump::NOTICE_NODE
        || q.seat != "release-watch"
        || !matches!(q.resolution().as_deref(), Some(HOLD | LEAVE_IT))
    {
        return Ok(false);
    }
    let watcher = Watcher::new(Box::new(GhForge), home.to_path_buf());
    if watcher.stored().iter().any(|st| st.applied.contains(&q.id)) {
        return Ok(true);
    }
    let bytes = match std::fs::read(
        home.join("release-watch-receipts")
            .join(format!("{}.json", q.id)),
    ) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let st: WatchState = serde_json::from_slice(&bytes)?;
    Ok(st.applied.contains(&q.id))
}

/// Resolve a release notification through its saved watch record, never its prose.
pub(crate) fn question_for_notice(home: &Path, key: &str) -> Option<String> {
    let pr = key.strip_prefix("release-pr:")?;
    let state = Watcher::new(Box::new(GhForge), home.to_path_buf()).load(pr);
    (pr_key(&state.url).as_deref() == Some(pr))
        .then_some(state.question)
        .flatten()
}

/// The task a release-watch question's answer could touch: the one that
/// finished the run which opened the release pull request (`WatchState::run`).
/// `None` when the record or the run is not known - then there is nothing to
/// check, and the settle goes on (an answer here never releases a task).
pub fn task_of_question(
    home: &Path,
    q: &Question,
    queue: &crate::queue::Queue,
) -> Option<crate::queue::Task> {
    let run = state_for_question(home, &q.id)?.run?;
    queue.list().into_iter().find(|t| t.runs.contains(&run))
}

/// Recover only a matching watch record's displayed local approval target.
/// Never parse the question's prose or use the PR's current head as consent.
pub(crate) fn approval_target(home: &Path, q: &Question) -> Option<crate::merge_decision::Target> {
    if q.node != crate::bump::NOTICE_NODE
        || q.seat != "release-watch"
        || !q.choices.iter().any(|c| c == land::APPROVE)
    {
        return None;
    }
    let state = state_for_question(home, &q.id)?;
    Some(crate::merge_decision::Target {
        pr: state.url,
        head: state.asked_head?,
        language: "en".into(),
    })
}

/// Explain the watcher-owned effects and immutable approval target to a deputy.
pub(crate) fn deputy_brief(q: &Question, home: &Path) -> String {
    let mut s = String::from(
        "This question was filed by magi's release watcher about a release pull \
         request. Whatever the owner picks, only the watcher acts on it, on its \
         next lap; you apply nothing and never close, merge, rerun or push \
         anything yourself. When the owner's words pick an option, settle it. \
         Silence is a hold.",
    );
    match state_for_question(home, &q.id) {
        Some(st) => {
            s.push_str(&format!(
                "\n\nPull request: {}\nCheckout: {}",
                st.url, st.repo
            ));
        }
        None => s.push_str(
            "\n\nThe watcher's record for this question could not be found, so the \
             pull request is known to you only through the question's own text. \
             Say so to the owner rather than guessing.",
        ),
    }
    if let Some(target) = &q.merge_target {
        s.push_str(&format!("\n\nThis approval is bound to PR {} at head `{}`: a settled `{}` merges exactly that head, and a newer head is never merged on this answer.", target.pr, target.head, land::APPROVE));
    }
    s.push_str("\n\nWhat each option does:");
    for c in &q.choices {
        let what = match c.as_str() {
            RERUN_AGAIN => {
                "the daemon reruns the recorded failed workflows once if the PR head still matches"
            }
            HOLD if q.choices.iter().any(|c| c == land::APPROVE) => {
                "leave the pull request open and unmerged; ask again only when the head moves"
            }
            HOLD => "stay quiet until a check or the head changes",
            LEAVE_IT => {
                "stop watching this pull request and dismiss its notice. It does NOT \
                 close the pull request"
            }
            RETRY => "run the failed release again from where it stopped",
            land::APPROVE => {
                "squash-merge exactly the head the question names - irreversible - \
                 then tag and release"
            }
            _ => "recorded as the answer",
        };
        s.push_str(&format!("\n- `{c}`: {what}"));
    }
    s.push_str(
        "\n\nNo option closes the pull request itself. If the owner asks for it to \
         be closed, tell them so in the thread; `leave it` only stops watching.",
    );
    s
}

/// Starts the hold reason of a task held for a failed release, so only that
/// hold is undone when the release later succeeds.
const HOLD_PREFIX: &str = "[release] ";

fn approval_message(pr: &str) -> String {
    format!("Release PR {pr} is waiting for your approval to merge")
}

fn failed_message(pr: &str) -> String {
    format!("Release PR {pr} merged but the release is on hold")
}

fn released_key(pr: &str) -> String {
    format!("release-done:{pr}")
}

type Fut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Every forge access, so tests inject a fake instead of `gh`.
pub(crate) trait ReleaseForge: Send + Sync {
    /// `(branch, url)` of every open release-bump pull request in `repo`.
    fn list<'a>(&'a self, repo: &'a Path) -> Fut<'a, Result<Vec<(String, String)>>>;
    fn snapshot<'a>(&'a self, repo: &'a Path, url: &'a str) -> Fut<'a, Result<RollupView>>;
    fn rerun<'a>(&'a self, repo: &'a Path, run: &'a str) -> Fut<'a, Result<()>>;
    /// The repository's config, to read `[release]` and `[merge] remote`.
    fn config<'a>(&'a self, _repo: &'a Path) -> Fut<'a, Result<crate::config::Config>> {
        Box::pin(async { Ok(crate::config::Config::default()) })
    }
    /// `graph.land_approval` of the repository. An error means "unknown", and
    /// the caller then asks.
    fn land_approval<'a>(&'a self, _repo: &'a Path) -> Fut<'a, Result<bool>> {
        Box::pin(async { Ok(true) })
    }
    /// Head branch and merge commit of a pull request (local mode).
    fn info<'a>(&'a self, _repo: &'a Path, url: &'a str) -> Fut<'a, Result<PrInfo>> {
        Box::pin(async move { bail!("no pull request info for {url}") })
    }
    fn base<'a>(&'a self, repo: &'a Path, url: &'a str) -> Fut<'a, Result<String>>;
    /// An existing forge-side auto-merge reservation (from older magi).
    fn armed_base<'a>(&'a self, _repo: &'a Path, _url: &'a str) -> Fut<'a, Result<Option<String>>> {
        Box::pin(async { Ok(None) })
    }
    fn disarm<'a>(&'a self, _repo: &'a Path, url: &'a str) -> Fut<'a, Result<()>> {
        Box::pin(async move { bail!("cannot disable auto-merge of {url}") })
    }
    fn merge_ready<'a>(
        &'a self,
        _repo: &'a Path,
        _url: &'a str,
        _base: &'a str,
        _head: &'a str,
        _local: bool,
    ) -> Fut<'a, Result<ReleaseReadiness>> {
        Box::pin(async { Ok(ReleaseReadiness::Ready) })
    }
    /// Ask the forge to merge the current base into exactly `head`.
    /// `Ok(false)` is an explicit HTTP refusal, not a lost response.
    fn update_branch<'a>(
        &'a self,
        _repo: &'a Path,
        url: &'a str,
        _head: &'a str,
    ) -> Fut<'a, Result<bool>> {
        Box::pin(async move { bail!("cannot update release branch of {url}") })
    }
    /// Wait between reads during the coordinated base update and CI.
    fn poll_update(&self) -> Fut<'_, ()> {
        Box::pin(tokio::time::sleep(land::POLL))
    }
    /// Submit a merge pinned to `head`. `Ok(true)` means accepted, not
    /// necessarily merged; `Ok(false)` is reserved for definitive refusal.
    fn merge<'a>(&'a self, _repo: &'a Path, url: &'a str, _head: &'a str) -> Fut<'a, Result<bool>> {
        Box::pin(async move { bail!("cannot merge {url}") })
    }
}

/// What the forge says about a pull request's branch and merge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PrInfo {
    /// Head branch name, e.g. `chore/release-v1.2.3`.
    pub branch: String,
    /// The commit the pull request merged as, once merged.
    pub merge_commit: Option<String>,
    /// Pull request title.
    pub title: String,
}

/// Parse `gh pr view --json headRefName,mergeCommit,title`. No I/O.
pub(crate) fn parse_info(json: &str) -> Result<PrInfo> {
    let v: serde_json::Value = serde_json::from_str(json)?;
    let text = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    Ok(PrInfo {
        branch: text("headRefName"),
        title: text("title"),
        merge_commit: v
            .get("mergeCommit")
            .and_then(|m| m.get("oid"))
            .and_then(|o| o.as_str())
            .filter(|o| !o.is_empty())
            .map(str::to_owned),
    })
}

/// The real forge: `gh`.
pub(crate) struct GhForge;

impl ReleaseForge for GhForge {
    fn list<'a>(&'a self, repo: &'a Path) -> Fut<'a, Result<Vec<(String, String)>>> {
        Box::pin(crate::bump::list_open_release_prs(repo))
    }

    fn snapshot<'a>(&'a self, repo: &'a Path, url: &'a str) -> Fut<'a, Result<RollupView>> {
        Box::pin(async move {
            let args = [
                "pr".to_owned(),
                "view".to_owned(),
                url.to_owned(),
                "--json".to_owned(),
                "url,number,state,headRefOid,statusCheckRollup".to_owned(),
            ];
            let out = land::gh(repo, &args).await?;
            if !out.ok {
                bail!("gh pr view {url}: {}", out.combined());
            }
            land::parse_rollup(&out.stdout)
        })
    }

    fn rerun<'a>(&'a self, repo: &'a Path, run: &'a str) -> Fut<'a, Result<()>> {
        Box::pin(async move {
            let args = [
                "run".to_owned(),
                "rerun".to_owned(),
                run.to_owned(),
                "--failed".to_owned(),
            ];
            let out = land::gh(repo, &args).await?;
            if !out.ok {
                bail!("gh run rerun {run}: {}", out.combined());
            }
            Ok(())
        })
    }

    fn config<'a>(&'a self, repo: &'a Path) -> Fut<'a, Result<crate::config::Config>> {
        Box::pin(async move { Ok(crate::config::Config::discover(repo, None)?.0) })
    }

    fn land_approval<'a>(&'a self, repo: &'a Path) -> Fut<'a, Result<bool>> {
        // A second `discover` may read a newer generation of the config than
        // the one `config` returned; only this one value rides on it, and an
        // unreadable config makes the caller ask.
        Box::pin(async move {
            Ok(crate::config::Config::discover(repo, None)?
                .0
                .graph
                .land_approval)
        })
    }

    fn info<'a>(&'a self, repo: &'a Path, url: &'a str) -> Fut<'a, Result<PrInfo>> {
        Box::pin(async move {
            let args = [
                "pr".to_owned(),
                "view".to_owned(),
                url.to_owned(),
                "--json".to_owned(),
                "headRefName,mergeCommit,title".to_owned(),
            ];
            let out = land::gh(repo, &args).await?;
            if !out.ok {
                bail!("gh pr view {url}: {}", out.combined());
            }
            parse_info(&out.stdout)
        })
    }

    fn base<'a>(&'a self, repo: &'a Path, url: &'a str) -> Fut<'a, Result<String>> {
        Box::pin(land::pr_base(repo, url))
    }

    fn armed_base<'a>(&'a self, repo: &'a Path, url: &'a str) -> Fut<'a, Result<Option<String>>> {
        Box::pin(async move {
            let view = release_merge_view(repo, url).await?;
            if view["state"] != "OPEN" {
                return Ok(None);
            }
            if view
                .get("autoMergeRequest")
                .ok_or_else(|| anyhow::anyhow!("missing auto-merge state"))?
                .is_null()
            {
                return Ok(None);
            }
            let base = view["baseRefName"]
                .as_str()
                .filter(|b| !b.is_empty())
                .ok_or_else(|| anyhow::anyhow!("missing release PR target branch"))?;
            Ok(Some(base.to_owned()))
        })
    }

    fn disarm<'a>(&'a self, repo: &'a Path, url: &'a str) -> Fut<'a, Result<()>> {
        Box::pin(async move {
            let args = ["pr", "merge", url, "--disable-auto"].map(str::to_owned);
            let out = land::gh(repo, &args).await?;
            anyhow::ensure!(
                out.ok,
                "cannot disable release auto-merge: {}",
                out.combined()
            );
            Ok(())
        })
    }

    fn merge_ready<'a>(
        &'a self,
        repo: &'a Path,
        url: &'a str,
        base: &'a str,
        head: &'a str,
        local: bool,
    ) -> Fut<'a, Result<ReleaseReadiness>> {
        Box::pin(async move {
            let view = release_merge_view(repo, url).await?;
            Ok(release_readiness(&view, base, head, local))
        })
    }

    fn update_branch<'a>(
        &'a self,
        repo: &'a Path,
        url: &'a str,
        head: &'a str,
    ) -> Fut<'a, Result<bool>> {
        Box::pin(async move {
            let key = pr_key(url).ok_or_else(|| anyhow::anyhow!("invalid release PR URL"))?;
            let (name, number) = key.rsplit_once('#').expect("PR key includes number");
            let host = url
                .split("://")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .ok_or_else(|| anyhow::anyhow!("missing release forge host"))?;
            let args = [
                "api".to_owned(),
                "--include".to_owned(),
                "--hostname".to_owned(),
                host.to_owned(),
                "--method".to_owned(),
                "PUT".to_owned(),
                format!("repos/{name}/pulls/{number}/update-branch"),
                "-f".to_owned(),
                format!("expected_head_sha={head}"),
            ];
            let out = land::gh(repo, &args).await?;
            if out.ok {
                Ok(true)
            } else if update_refused(&out.stdout) {
                Ok(false)
            } else {
                bail!("cannot update release branch: {}", out.combined())
            }
        })
    }

    fn merge<'a>(&'a self, repo: &'a Path, url: &'a str, head: &'a str) -> Fut<'a, Result<bool>> {
        Box::pin(async move {
            let title = self
                .info(repo, url)
                .await
                .map(|i| i.title)
                .unwrap_or_default();
            let title = if title.trim().is_empty() {
                "chore: release".to_owned()
            } else {
                title
            };
            // Pin the exact head the owner approved: a push in between is
            // refused by the forge.
            let mut argv = crate::bump::bump_merge_argv(url, &title);
            argv.push("--match-head-commit".to_owned());
            argv.push(head.to_owned());
            let out = land::gh(repo, &argv).await?;
            if out.ok {
                return Ok(true);
            }
            let diag = out.combined();
            if let Some(number) = pr_key(url).and_then(|key| {
                key.rsplit_once('#')
                    .and_then(|(_, n)| n.parse::<u64>().ok())
            }) && land::definitive_merge_refusal(number, &diag)
            {
                return Ok(false);
            }
            // A command failure may follow a successful server-side merge.
            // The lane receipt is reconciled by a separate lifecycle read.
            bail!("gh pr merge {url}: {diag}")
        })
    }
}

async fn release_merge_view(repo: &Path, url: &str) -> Result<serde_json::Value> {
    let args = [
        "pr",
        "view",
        url,
        "--json",
        "state,baseRefName,headRefOid,autoMergeRequest,mergeStateStatus",
    ]
    .map(str::to_owned);
    let out = land::gh(repo, &args).await?;
    anyhow::ensure!(
        out.ok,
        "cannot read release merge state: {}",
        out.combined()
    );
    Ok(serde_json::from_str(&out.stdout)?)
}

fn update_refused(response: &str) -> bool {
    // `gh api --include` prints the HTTP status line. A local command failure,
    // server error or lost response is not evidence of a rejected request.
    let mut fields = response
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    fields
        .next()
        .is_some_and(|protocol| protocol.starts_with("HTTP/"))
        && matches!(fields.next(), Some("403" | "404" | "422"))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ReleaseReadiness {
    #[default]
    Ready,
    Behind,
    Wait,
}

fn release_readiness(
    view: &serde_json::Value,
    base: &str,
    head: &str,
    local: bool,
) -> ReleaseReadiness {
    use ReleaseReadiness::*;
    if view["state"] != "OPEN"
        || view["headRefOid"] != head
        || view["baseRefName"] != base
        || !view
            .get("autoMergeRequest")
            .is_some_and(serde_json::Value::is_null)
    {
        return Wait;
    }
    match view["mergeStateStatus"].as_str() {
        Some("CLEAN" | "UNSTABLE") => Ready,
        Some("BEHIND") => Behind,
        // Preserve local-mode submission: the forge itself enforces its
        // protections. Explicit no-CI Actions mode still requires readiness.
        Some("BLOCKED") if local => Ready,
        _ => Wait,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeStatus {
    Wait,
    Merged,
    Closed,
    Refused,
}

fn checks_green(snap: &RollupView, ci: crate::config::MergeCi) -> bool {
    ci == crate::config::MergeCi::None
        || (!snap.checks.is_empty() && snap.checks.iter().all(|c| c.verdict == Verdict::Pass))
}

fn release_op(url: &str) -> String {
    let repo = crate::landing_lane::canonical_repo(url).unwrap_or_else(|| url.to_owned());
    let number = pr_key(url).and_then(|pr| pr.rsplit_once('#').map(|(_, n)| n.to_owned()));
    format!(
        "release-{repo}#{}",
        number.unwrap_or_else(|| url.to_owned())
    )
}

/// The watcher: a forge, a magi home, and nothing else.
pub(crate) struct Watcher {
    forge: Box<dyn ReleaseForge>,
    home: PathBuf,
}

/// Drive releases when no queue scheduler is running. A finite lap can be
/// invoked by cron; the default repeats until interrupted.
pub async fn standalone(repo: &Path, once: bool) -> Result<()> {
    let home = crate::run::home();
    let watcher = Watcher::new(Box::new(GhForge), home.clone());
    loop {
        let (cfg, _) = crate::config::Config::discover(repo, None)?;
        let (repos, minutes) = crate::daemon::release_watch_settings_from_config(&home, repo, &cfg);
        let stall_secs = i64::try_from(minutes)
            .unwrap_or(i64::MAX)
            .saturating_mul(60);
        tokio::select! {
            result = tokio::signal::ctrl_c() => { result?; return Ok(()); }
            () = watcher.lap(&repos, stall_secs, jiff::Timestamp::now().as_second(), &|| false) => {}
        }
        if once {
            return Ok(());
        }
        tokio::select! {
            result = tokio::signal::ctrl_c() => { result?; return Ok(()); }
            () = tokio::time::sleep(LAP) => {}
        }
    }
}

impl Watcher {
    pub(crate) fn new(forge: Box<dyn ReleaseForge>, home: PathBuf) -> Self {
        Self { forge, home }
    }

    fn dir(&self) -> PathBuf {
        self.home.join("release-watch")
    }

    fn state_path(&self, pr: &str) -> PathBuf {
        self.dir().join(format!("{}.json", notices::id_of(pr)))
    }

    /// One watcher per PR, including the service worker and standalone CLI.
    /// Keep the OS lock file stable across watch retirement; unlinking a lock
    /// while another process has it open would split ownership.
    fn claim(&self, pr: &str) -> Result<Option<crate::pr_head::OwnerLock>> {
        std::fs::create_dir_all(self.dir())?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.state_path(pr).with_extension("lock"))?;
        match crate::pr_head::OwnerLock::acquire(file) {
            Ok(claim) => Ok(Some(claim)),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock || e.raw_os_error() == Some(33) =>
            {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn load(&self, pr: &str) -> WatchState {
        std::fs::read_to_string(self.state_path(pr))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, pr: &str, st: &WatchState) -> bool {
        let write = || -> Result<()> {
            std::fs::create_dir_all(self.dir())?;
            let path = self.state_path(pr);
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_string_pretty(st)?)?;
            std::fs::rename(&tmp, &path)?;
            // Preserve per-inquiry evidence beyond the bounded applied list and
            // watch retirement. These are local effects, never rerun receipts.
            let receipts = self.home.join("release-watch-receipts");
            if !st.applied.is_empty() {
                std::fs::create_dir_all(&receipts)?;
                for id in &st.applied {
                    let path = receipts.join(format!("{id}.json"));
                    if path.exists() {
                        continue;
                    }
                    let tmp = path.with_extension("json.tmp");
                    std::fs::write(&tmp, serde_json::to_vec(st)?)?;
                    std::fs::rename(tmp, path)?;
                }
            }
            Ok(())
        };
        match write() {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("could not save the release watch for {pr}: {e:#}");
                false
            }
        }
    }

    /// Stored records, for pull requests that left the open list.
    fn stored(&self) -> Vec<WatchState> {
        let Ok(rd) = std::fs::read_dir(self.dir()) else {
            return Vec::new();
        };
        rd.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter_map(|s| serde_json::from_str(&s).ok())
            .collect()
    }

    fn questions(&self) -> Questions {
        Questions::at(self.home.join("questions"))
    }

    fn notice_subjects(&self, pr: &str) -> Vec<String> {
        let state = self.load(pr);
        state.held_task.into_iter().chain(state.run).collect()
    }

    fn raise(&self, pr: &str, url: &str, cause: String, message: String) {
        notices::raise_in(
            &self.home,
            Notice::warn(&notice_key(pr), message)
                .cause(cause)
                .link(Link::Url {
                    url: url.to_owned(),
                })
                .about(self.notice_subjects(pr))
                .for_run(self.load(pr).run),
        );
    }

    /// One pass over every repo. `stall_secs` is `[daemon] release_stall_minutes`
    /// in seconds. Best-effort throughout.
    pub(crate) async fn lap(
        &self,
        repos: &[PathBuf],
        stall_secs: i64,
        now: i64,
        halt: &(dyn Fn() -> bool + Sync),
    ) {
        let stored = self.stored();
        // A repo with a watch record is covered even when nothing else names it.
        let mut repos = repos.to_vec();
        for s in &stored {
            let p = PathBuf::from(&s.repo);
            if !s.repo.is_empty() && !repos.contains(&p) {
                repos.push(p);
            }
        }
        for repo in &repos {
            if halt() {
                return;
            }
            let mut urls: Vec<String> = match self.forge.list(repo).await {
                Ok(v) => v.into_iter().map(|(_, u)| u).collect(),
                Err(e) => {
                    tracing::warn!(
                        "could not list release pull requests in {}: {e:#}",
                        repo.display()
                    );
                    Vec::new()
                }
            };
            // A pull request that left the open list is kept until its end is
            // confirmed, never assumed.
            let here = repo.to_string_lossy();
            for s in stored.iter().filter(|s| s.repo == here.as_ref()) {
                if !urls.contains(&s.url) {
                    urls.push(s.url.clone());
                }
            }
            for url in urls {
                if halt() {
                    return;
                }
                self.watch(repo, &url, stall_secs, now, halt).await;
            }
        }
    }

    /// Look at one pull request and act once.
    pub(crate) async fn watch(
        &self,
        repo: &Path,
        url: &str,
        stall_secs: i64,
        now: i64,
        halt: &(dyn Fn() -> bool + Sync),
    ) {
        let Some(pr) = pr_key(url) else {
            tracing::warn!("not a pull request url: {url}");
            return;
        };
        let _watch_claim = match self.claim(&pr) {
            Ok(Some(claim)) => claim,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!("cannot claim release watch {pr}: {e:#}");
                return;
            }
        };
        let mut st = self.load(&pr);
        let _execution = if let Some(id) = &st.question {
            match crate::task_inquiry::Outbox::at(&self.home).execution_claim(id) {
                Ok(claim) => Some(claim),
                Err(error) => {
                    tracing::debug!("release decision is busy: {error:#}");
                    return;
                }
            }
        } else {
            None
        };
        st.repo = repo.to_string_lossy().into_owned();
        st.url = url.to_owned();

        // Reconcile before config, approval, head checks or watch retirement.
        // Even a moved head or an unreadable forge must not replay a receipt.
        if st.merge_base.is_some() {
            match self.recover_merge(repo, pr.as_str(), &mut st).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => {
                    tracing::warn!("cannot reconcile release merge {url}: {e:#}");
                    return;
                }
            }
        }

        if st.base_update.is_some() {
            let result = async {
                let base = self.forge.base(repo, url).await?;
                let grant = self.release_lane(&st, &base).await?;
                self.wait_base_update(repo, &pr, &mut st, &base, &grant, halt)
                    .await
            }
            .await;
            if let Err(e) = result {
                tracing::warn!("cannot observe release base update {url}: {e:#}");
            }
            return;
        }

        let snap = match self.forge.snapshot(repo, url).await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!("could not read {url}: {e:#}");
                None
            }
        };
        if snap.as_ref().is_some_and(|s| s.state == PrLifecycle::Open)
            && let Err(e) = self.disarm_existing(repo, &st).await
        {
            tracing::warn!("cannot disarm release auto-merge {url}: {e:#}");
            return;
        }
        let mut ci_expected = true;
        match self.forge.config(repo).await {
            Ok(cfg) if cfg.release.is_local() => {
                st.local = true;
                self.watch_local(repo, &pr, st, snap, Some(&cfg), halt)
                    .await;
                return;
            }
            Ok(cfg) => {
                st.local = false;
                ci_expected = cfg.merge.ci == crate::config::MergeCi::Expected;
                if st.actions_approval && st.asked_head.is_some() && st.question.is_some() {
                    // An approval already requested still belongs to its
                    // head, even if the checks have since changed.
                    if snap.as_ref().is_some_and(|s| {
                        s.state == PrLifecycle::Open && checks_green(s, cfg.merge.ci)
                    }) {
                        self.watch_local(repo, &pr, st, snap, Some(&cfg), halt)
                            .await;
                    } else if snap.as_ref().is_some_and(|s| s.state != PrLifecycle::Open) {
                        self.finish(&pr, &st);
                    }
                    return;
                }
                if st.question.is_none()
                    && !st.ignored
                    && snap.as_ref().is_some_and(|s| {
                        s.state == PrLifecycle::Open
                            && checks_green(s, cfg.merge.ci)
                            && st.held.as_deref() != Some(fingerprint(s).as_str())
                    })
                {
                    st.actions_approval = true;
                    self.watch_local(repo, &pr, st, snap, Some(&cfg), halt)
                        .await;
                    return;
                }
            }
            Err(e) if st.is_local() => {
                tracing::warn!(
                    "could not read the config of {}: {e:#}; watching {url} as a local release without it",
                    repo.display()
                );
                st.local = true;
                self.watch_local(repo, &pr, st, snap, None, halt).await;
                return;
            }
            Err(e) if st.actions_approval && st.asked_head.is_some() && st.question.is_some() => {
                tracing::warn!("cannot read release config for approval of {url}: {e:#}");
                return;
            }
            Err(e) => tracing::warn!(
                "could not read the config of {}: {e:#}; watching {url} as an Actions release",
                repo.display()
            ),
        }
        if decide(snap.as_ref(), &st, now, stall_secs) == Step::Done {
            self.finish(&pr, &st);
            return;
        }
        let Some(snap) = snap else {
            return;
        };

        // The owner's word comes first.
        if let Some(id) = st.question.clone() {
            match self.questions().get_for_effects(&id) {
                Ok(q) if q.status.open() => return,
                Ok(q) => self.apply_answer(&pr, &mut st, &snap, &q, now),
                Err(_) => st.question = None,
            }
            // Whatever was decided, the record is saved before anything else.
            observe(&mut st, &snap, now);
            self.save(&pr, &st);
        } else {
            observe(&mut st, &snap, now);
        }
        if !ci_expected {
            self.save(&pr, &st);
            return;
        }

        match decide(Some(&snap), &st, now, stall_secs) {
            Step::Done | Step::Unknown | Step::Wait => {}
            Step::Rerun(runs) => {
                // Durable before the call: at most once per failing run.
                for r in &runs {
                    st.reruns.insert(r.clone(), now);
                }
                // Without a durable record the call must not happen: a restart
                // would rerun the same run again.
                if !self.save(&pr, &st) || halt() {
                    return;
                }
                let mut ok = false;
                for r in &runs {
                    match self.forge.rerun(repo, r).await {
                        Ok(()) => ok = true,
                        Err(e) => tracing::warn!("could not rerun run {r} of {url}: {e:#}"),
                    }
                }
                if ok {
                    self.raise(
                        &pr,
                        url,
                        format!("rerun:{}:{}", snap.head, st.fingerprint),
                        rerun_message(&pr),
                    );
                }
            }
            Step::Escalate(why) => {
                self.raise(
                    &pr,
                    url,
                    format!("checks-held:{}:{}", snap.head, st.fingerprint),
                    human_message(&pr),
                );
                let mut q = Question::new(
                    String::new(),
                    crate::bump::NOTICE_NODE.to_owned(),
                    "release-watch".to_owned(),
                    format!("Release PR {pr} is stuck: what now?"),
                    question_detail(&snap, why, &st),
                    maintenance_choices(&snap),
                );
                if q.choices.iter().any(|c| c == RERUN_AGAIN) {
                    q.actions.insert(
                        RERUN_AGAIN.into(),
                        crate::ask::ChoiceAction::RerunChecks {
                            repo: repo.to_path_buf(),
                            pr: snap.url.clone(),
                            head: snap.head.clone(),
                            runs: failed_workflows(&snap).into_iter().take(20).collect(),
                        },
                    );
                }
                match self.questions().put_executable(&mut q) {
                    Ok(()) => {
                        st.asked_head = None;
                        st.question = Some(q.id.clone());
                    }
                    Err(e) => tracing::warn!("could not file the question for {pr}: {e:#}"),
                }
            }
        }
        self.save(&pr, &st);
    }

    /// The local-mode path of [`Watcher::watch`]: approval, merge, release.
    async fn watch_local(
        &self,
        repo: &Path,
        pr: &str,
        mut st: WatchState,
        snap: Option<RollupView>,
        cfg: Option<&crate::config::Config>,
        halt: &(dyn Fn() -> bool + Sync),
    ) {
        let Some(snap) = snap else {
            return;
        };
        match snap.state {
            PrLifecycle::Closed => self.finish(pr, &st),
            PrLifecycle::Merged if !st.local => self.finish(pr, &st),
            PrLifecycle::Merged => match cfg {
                Some(cfg) => self.release_merged(repo, pr, st, cfg).await,
                // The release commands live in the config: wait, keep the record.
                None => {
                    tracing::warn!("{pr} is merged but its config is unreadable; not released yet")
                }
            },
            PrLifecycle::Open => {
                let consumed = st.question.clone();
                let approved = match st.question.clone() {
                    None => Approved::NoQuestion,
                    Some(id) => match self.questions().get_for_effects(&id) {
                        Ok(q) if q.status.open() => Approved::Open,
                        Ok(q) => match &q.answer {
                            Some(Answer::Choice(c))
                                if land::approval(Some(c)) == land::Approval::Merge =>
                            {
                                Approved::Merge
                            }
                            _ => Approved::Hold,
                        },
                        Err(_) => Approved::NoQuestion,
                    },
                };
                let ask_first = if cfg.is_none() {
                    true
                } else {
                    match self.forge.land_approval(repo).await {
                        Ok(v) => v,
                        Err(e) => {
                            tracing::warn!("could not read graph.land_approval for {pr}: {e:#}");
                            true
                        }
                    }
                };
                let step = decide_local(&snap.head, &st, approved, ask_first);
                if cfg.is_none() && matches!(step, LocalStep::Merge(_)) {
                    // Nothing to release with: keep the answer for a lap that can read the config.
                    tracing::warn!("not merging {pr} while its config is unreadable");
                    return;
                }
                if matches!(
                    step,
                    LocalStep::Merge(_) | LocalStep::Hold(_) | LocalStep::Ask
                ) {
                    // A settled (or stale) question is consumed exactly once.
                    st.question = None;
                }
                match step {
                    LocalStep::Wait => {}
                    LocalStep::Hold(head) => {
                        st.held_head = Some(head);
                        if let Some(id) = consumed
                            && self
                                .questions()
                                .get_for_effects(&id)
                                .is_ok_and(|q| q.resolution().as_deref() == Some(HOLD))
                            && !st.applied.contains(&id)
                        {
                            st.applied.push(id);
                        }
                    }
                    LocalStep::Ask => {
                        st.held_head = None;
                        st.asked_head = Some(snap.head.clone());
                        self.raise(
                            pr,
                            &snap.url,
                            format!("approval:{}", snap.head),
                            approval_message(pr),
                        );
                        let mut q = Question::new(
                            String::new(),
                            crate::bump::NOTICE_NODE.to_owned(),
                            "release-watch".to_owned(),
                            format!("Release PR {pr}: merge it?"),
                            format!(
                                "Pull request: {}\nHead: {}\n\n\
                                 {} `{}` merges exactly this head. `{}` leaves the pull request \
                                 open. Silence is a hold.\n",
                                snap.url,
                                snap.head,
                                if st.local {
                                    "Local release: no CI is awaited; magi tags and releases after the merge."
                                } else if cfg
                                    .is_some_and(|cfg| cfg.merge.ci == crate::config::MergeCi::None)
                                {
                                    "CI is not expected; the watcher rechecks forge readiness before merging."
                                } else {
                                    "Release checks are green; the watcher rechecks them before merging."
                                },
                                land::APPROVE,
                                land::HOLD
                            ),
                            vec![land::APPROVE.to_owned(), land::HOLD.to_owned()],
                        );
                        q.merge_target = Some(crate::merge_decision::Target {
                            pr: snap.url.clone(),
                            head: snap.head.clone(),
                            language: "en".into(),
                        });
                        match self.questions().put_executable(&mut q) {
                            Ok(()) => st.question = Some(q.id.clone()),
                            Err(e) => tracing::warn!("could not file the question for {pr}: {e:#}"),
                        }
                    }
                    LocalStep::Merge(head) => {
                        // Keep the exact approval until a terminal or
                        // definitely refused outcome, including lane waits.
                        st.question = consumed;
                        let approved_exact = approved == Approved::Merge
                            && st.asked_head.as_deref() == Some(head.as_str());
                        match self
                            .merge_once(repo, pr, &mut st, &head, approved_exact, halt)
                            .await
                        {
                            Ok(MergeStatus::Merged) => {
                                st.question = None;
                                self.save(pr, &st);
                                if st.local {
                                    if let Some(cfg) = cfg {
                                        self.release_merged(repo, pr, st, cfg).await;
                                    }
                                } else {
                                    self.finish(pr, &st);
                                }
                                return;
                            }
                            Ok(MergeStatus::Closed) => return self.finish(pr, &st),
                            Ok(MergeStatus::Wait) => return,
                            Err(e) => {
                                tracing::warn!(
                                    "could not submit release merge {}: {e:#}",
                                    snap.url
                                );
                                return;
                            }
                            Ok(MergeStatus::Refused) => {
                                st.question = None;
                                st.held_head = Some(head);
                                self.raise(
                                    pr,
                                    &snap.url,
                                    format!("merge-failed:{}", snap.head),
                                    format!(
                                        "Release PR {pr} could not be merged; merge it by hand"
                                    ),
                                );
                            }
                        }
                    }
                }
                self.save(pr, &st);
            }
        }
    }

    async fn release_lane(
        &self,
        st: &WatchState,
        base: &str,
    ) -> Result<crate::landing_lane::LaneGrant> {
        let key = crate::landing_lane::LaneKey::forge(&st.url, base)
            .ok_or_else(|| anyhow::anyhow!("cannot identify release landing lane"))?;
        crate::landing_lane::acquire(
            &self.home,
            &key,
            &release_op(&st.url),
            &crate::landing_lane::Wait::bounded(Duration::from_secs(5)),
        )
        .await
    }

    async fn disarm_existing(&self, repo: &Path, st: &WatchState) -> Result<()> {
        let Some(base) = self.forge.armed_base(repo, &st.url).await? else {
            return Ok(());
        };
        let grant = self.release_lane(st, &base).await?;
        match self.forge.armed_base(repo, &st.url).await? {
            None => return Ok(()),
            Some(current) if current != base => bail!("release PR was retargeted while waiting"),
            Some(_) => {}
        }
        grant.assert_current()?;
        self.forge.disarm(repo, &st.url).await?;
        anyhow::ensure!(
            self.forge.armed_base(repo, &st.url).await?.is_none(),
            "release auto-merge is still armed"
        );
        Ok(())
    }

    async fn observe_merge(
        &self,
        repo: &Path,
        pr: &str,
        st: &mut WatchState,
        grant: &crate::landing_lane::LaneGrant,
        receipt: &mut crate::landing_lane::Receipt,
    ) -> Result<MergeStatus> {
        match self.forge.snapshot(repo, &st.url).await.map(|s| s.state) {
            Ok(state @ (PrLifecycle::Merged | PrLifecycle::Closed)) => {
                // Record the settled head before deleting the receipt. A crash
                // between these writes must never turn into another submission
                // on a temporarily stale OPEN read.
                st.held_head = Some(receipt.head.clone());
                anyhow::ensure!(self.save(pr, st), "could not record settled release merge");
                grant.settle(receipt);
                Ok(if state == PrLifecycle::Merged {
                    MergeStatus::Merged
                } else {
                    MergeStatus::Closed
                })
            }
            _ => {
                if !grant.note_check(receipt)? {
                    self.raise(
                        pr,
                        &st.url,
                        format!("merge-uncertain:{}", receipt.head),
                        format!("Release PR {pr}: the merge could not be confirmed; landing lane quarantined"),
                    );
                }
                Ok(MergeStatus::Wait)
            }
        }
    }

    async fn recover_merge(&self, repo: &Path, pr: &str, st: &mut WatchState) -> Result<bool> {
        let base = st.merge_base.as_deref().expect("recorded merge target");
        let grant = self.release_lane(st, base).await?;
        if let Some(mut receipt) = grant.receipt(&release_op(&st.url))? {
            if self
                .observe_merge(repo, pr, st, &grant, &mut receipt)
                .await?
                == MergeStatus::Wait
            {
                return Ok(false);
            }
        }
        st.merge_base = None;
        Ok(self.save(pr, st))
    }

    /// The merge-base update is part of final integration: hold the lane
    /// through observation of the new head and its CI. On cancellation or a
    /// bounded park, the saved request lets the next lap reacquire and resume
    /// observation, never submit the same update again.
    async fn wait_base_update(
        &self,
        repo: &Path,
        pr: &str,
        st: &mut WatchState,
        base: &str,
        grant: &crate::landing_lane::LaneGrant,
        halt: &(dyn Fn() -> bool + Sync),
    ) -> Result<()> {
        let (old_head, requested) = st.base_update.clone().expect("recorded base update");
        loop {
            if halt() {
                return Ok(());
            }
            grant.assert_current()?;
            if self.forge.base(repo, &st.url).await? != base {
                // Retargeted during the wait: the next lap takes that lane.
                return Ok(());
            }
            if let Ok(current) = self.forge.snapshot(repo, &st.url).await {
                if current.state != PrLifecycle::Open {
                    st.base_update = None;
                    anyhow::ensure!(self.save(pr, st), "could not record terminal release state");
                    return Ok(());
                }
                if !current.head.is_empty() && current.head != old_head {
                    // Consent to the obsolete head must not suppress repair
                    // of a new head's failing checks or authorize its merge.
                    if st.asked_head.as_deref() == Some(old_head.as_str()) {
                        st.asked_head = None;
                        st.question = None;
                        anyhow::ensure!(self.save(pr, st), "could not discard stale approval");
                    }
                    if let Ok(cfg) = self.forge.config(repo).await
                        && (cfg.release.is_local()
                            || checks_green(&current, cfg.merge.ci)
                            || current.checks.iter().any(|c| c.verdict == Verdict::Fail))
                    {
                        // Ready for the new head's approval, or for the
                        // ordinary rerun/escalation path on red. Release the
                        // lane at this boundary; merge_once rechecks all gates.
                        st.base_update = None;
                        anyhow::ensure!(self.save(pr, st), "could not record observed base update");
                        return Ok(());
                    }
                }
            }
            let elapsed = Duration::from_secs(
                jiff::Timestamp::now()
                    .as_second()
                    .saturating_sub(requested)
                    .max(0) as u64,
            );
            let remaining = land::WAIT_CEILING.saturating_sub(elapsed);
            if remaining.is_zero() {
                self.raise(
                    pr,
                    &st.url,
                    format!("base-update:{old_head}"),
                    format!("Release PR {pr}: base update or its checks not confirmed; check the branch on the forge"),
                );
                return Ok(());
            }
            if tokio::time::timeout(remaining, self.forge.poll_update())
                .await
                .is_err()
            {
                // The next lap observes once before deciding whether the
                // persisted deadline has passed.
                continue;
            }
        }
    }

    async fn merge_once(
        &self,
        repo: &Path,
        pr: &str,
        st: &mut WatchState,
        head: &str,
        approved_exact: bool,
        halt: &(dyn Fn() -> bool + Sync),
    ) -> Result<MergeStatus> {
        use crate::landing_lane::ReceiptState;
        let base = self.forge.base(repo, &st.url).await?;
        let grant = self.release_lane(st, &base).await?;
        let op = release_op(&st.url);
        if let Some(mut receipt) = grant.receipt(&op)? {
            st.merge_base = Some(base);
            anyhow::ensure!(self.save(pr, st), "could not save release receipt target");
            return self.observe_merge(repo, pr, st, &grant, &mut receipt).await;
        }
        // All evidence is read again after the wait. Never rely on the
        // pre-queue rollup, target branch or head.
        let current = self.forge.snapshot(repo, &st.url).await?;
        match current.state {
            PrLifecycle::Merged => return Ok(MergeStatus::Merged),
            PrLifecycle::Closed => return Ok(MergeStatus::Closed),
            PrLifecycle::Open => {}
        }
        if head.is_empty() || current.head != head || self.forge.base(repo, &st.url).await? != base
        {
            return Ok(MergeStatus::Wait);
        }
        // Config may have changed while waiting: don't discard an expected
        // CI gate or an approval requirement on an out-of-date reading.
        let cfg = self.forge.config(repo).await?;
        if cfg.release.is_local() != st.local
            || (!st.local && !checks_green(&current, cfg.merge.ci))
            || (!approved_exact && self.forge.land_approval(repo).await.unwrap_or(true))
        {
            return Ok(MergeStatus::Wait);
        }
        match self
            .forge
            .merge_ready(repo, &st.url, &base, head, st.local)
            .await?
        {
            ReleaseReadiness::Wait => return Ok(MergeStatus::Wait),
            ReleaseReadiness::Behind => {
                // The stale head cannot land. Pin the update to the exact
                // head and hold the lane through the new head's CI. Never
                // replay the request, even if the command response was lost.
                if halt() {
                    return Ok(MergeStatus::Wait);
                }
                grant.assert_current()?;
                st.base_update = Some((head.to_owned(), jiff::Timestamp::now().as_second()));
                anyhow::ensure!(self.save(pr, st), "could not record release base update");
                match self.forge.update_branch(repo, &st.url, head).await {
                    Ok(true) => {}
                    Ok(false) => {
                        // The forge explicitly refused, so there is no
                        // asynchronous update to reconcile. Hold this head
                        // and require a new one rather than retrying blindly.
                        st.base_update = None;
                        st.held_head = Some(head.to_owned());
                        st.question = None;
                        anyhow::ensure!(
                            self.save(pr, st),
                            "could not record refused release update"
                        );
                        self.raise(
                            pr,
                            &st.url,
                            format!("base-update-refused:{head}"),
                            format!("Release PR {pr}: base update refused; update the branch on the forge"),
                        );
                        return Ok(MergeStatus::Wait);
                    }
                    Err(e) => {
                        self.raise(
                            pr,
                            &st.url,
                            format!("base-update:{head}"),
                            format!("Release PR {pr}: base update or its checks not confirmed; check the branch on the forge"),
                        );
                        tracing::warn!("release base update outcome unknown: {e:#}");
                    }
                }
                self.wait_base_update(repo, pr, st, &base, &grant, halt)
                    .await?;
                return Ok(MergeStatus::Wait);
            }
            ReleaseReadiness::Ready => {}
        }
        st.merge_base = Some(base.clone());
        anyhow::ensure!(self.save(pr, st), "could not save release merge target");
        let mut receipt = grant.begin_receipt(&op, &st.url, head, &base)?;
        match self.forge.merge(repo, &st.url, head).await {
            Ok(true) => grant.mark(&mut receipt, ReceiptState::Accepted)?,
            Ok(false) => {
                grant.settle(&receipt);
                st.merge_base = None;
                return Ok(MergeStatus::Refused);
            }
            Err(e) => {
                grant.mark(&mut receipt, ReceiptState::Uncertain)?;
                tracing::warn!("release merge outcome unknown: {e:#}");
            }
        }
        let status = self
            .observe_merge(repo, pr, st, &grant, &mut receipt)
            .await?;
        if status != MergeStatus::Wait {
            st.merge_base = None;
        }
        Ok(status)
    }

    /// The pull request is merged: create the job once, then drive it.
    async fn release_merged(
        &self,
        repo: &Path,
        pr: &str,
        mut st: WatchState,
        cfg: &crate::config::Config,
    ) {
        if st.ignored {
            return self.finish(pr, &st);
        }
        if st.job.is_none() {
            let info = match self.forge.info(repo, &st.url).await {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("could not read the merged {}: {e:#}", st.url);
                    return;
                }
            };
            let (Some(version), Some(commit)) = (
                release_local::version_from_branch(&info.branch),
                info.merge_commit,
            ) else {
                // Not a release branch, or the forge has not recorded the merge
                // commit yet: nothing to release (yet).
                if release_local::version_from_branch(&info.branch).is_none() {
                    self.finish(pr, &st);
                }
                return;
            };
            let mut job = Job::new(&version, &st.url, &commit);
            // An escalated pull request keeps its first branch name but gets a
            // new title; the manifest at the merge commit picks between them.
            job.accepted = release_local::version_from_title(&info.title)
                .into_iter()
                .filter(|t| *t != version)
                .collect();
            st.job = Some(job);
            if !self.save(pr, &st) {
                return;
            }
        }
        let Some(mut job) = st.job.take() else {
            return;
        };
        if job.finished {
            // Saved as finished, but a stop may have come before the task was
            // given back: do that now, and keep the record until it is.
            st.job = Some(job);
            if !self.record_on_run(&st) {
                self.save(pr, &st);
                return;
            }
            return self.complete(pr, &mut st);
        }
        if job.interrupted() {
            job.failed = Some(format!(
                "magi stopped while `{}` was running; it may have partly run, so it is not repeated on its own",
                job.running.clone().unwrap_or_default()
            ));
        }
        if let Some(why) = job.failed.clone() {
            // Reconcile first: a stop between saving the failure and holding
            // the task (or an interrupted step) must not leave the task Done.
            self.hold_task(&mut st, &format!("release {} is on hold: {why}", job.tag()));
            // Held: only the owner's `retry` runs it again.
            let retry = self.settle_job_question(pr, &mut st, &mut job);
            if !retry {
                st.job = Some(job);
                self.save(pr, &st);
                return;
            }
        }
        let shell = cfg.shell();
        let env = release_local::Env {
            repo,
            home: &self.home,
            key: pr,
            remote: &cfg.merge.remote,
            shell: &shell,
            release: &cfg.release,
        };
        let result = {
            let mut save = |j: &Job| {
                let mut copy = st.clone();
                copy.job = Some(j.clone());
                self.save(pr, &copy)
            };
            release_local::run_job(&env, &mut job, &mut save).await
        };
        match result {
            Ok(()) => {
                self.raise_released(pr, &st.url, &job);
                st.job = Some(job);
                if self.record_on_run(&st) {
                    self.complete(pr, &mut st);
                } else {
                    // Finished and saved as such: the next lap retries only
                    // the run record, never the commands.
                    self.save(pr, &st);
                }
            }
            Err(e) => {
                job.failed = Some(format!("{e:#}"));
                self.hold_task(&mut st, &format!("release {} failed: {e:#}", job.tag()));
                self.raise(
                    pr,
                    &st.url,
                    format!(
                        "release-failed:{}:{}:{}",
                        job.commit,
                        job.done,
                        job.log.len()
                    ),
                    failed_message(pr),
                );
                self.file_job_question(pr, &mut st, &job);
                st.job = Some(job);
                self.save(pr, &st);
                self.record_on_run(&st);
            }
        }
    }

    /// Copy the job onto the run that opened the release PR, so what the
    /// release did outlives the watcher's record. Returns whether the record
    /// may go: `false` only when a readable run could not be saved. No run, or
    /// a run that is gone, is warned about and counts as done.
    fn record_on_run(&self, st: &WatchState) -> bool {
        let (Some(run), Some(job)) = (st.run.as_deref(), st.job.as_ref()) else {
            return true;
        };
        let mut state = match RunState::load_under(run, &self.home) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not record the release on run {run}: {e:#}");
                return true;
            }
        };
        let bump = state.release_bump.get_or_insert_with(Default::default);
        if bump.release.as_ref() == Some(job) {
            return true;
        }
        bump.release = Some(job.clone());
        state.event(
            "release",
            format!(
                "release {} {}",
                job.tag(),
                if job.finished {
                    "finished"
                } else if let Some(why) = &job.failed {
                    why
                } else {
                    "stopped"
                }
            ),
        );
        match state.save_under(&self.home) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("could not save the release on run {run}: {e:#}");
                false
            }
        }
    }

    /// Hold the task whose run opened this release PR: the daemon marked it
    /// Done when the change merged, but the release is not done. Best-effort;
    /// a task the owner already holds or that cannot be found is left alone.
    fn hold_task(&self, st: &mut WatchState, reason: &str) {
        if st.held_task.is_some() {
            return;
        }
        let Some(run) = st.run.clone() else {
            return;
        };
        let q = crate::queue::Queue::at(self.home.join("queue"));
        for mut t in q.list() {
            if t.runs.contains(&run) {
                if t.status != crate::queue::TaskStatus::Held {
                    t.notice_cause("release-failed", Some(&run), None);
                    t.hold_machine(Some(format!("{HOLD_PREFIX}{reason}")));
                    match q.put(&mut t) {
                        Ok(()) => st.held_task = Some(t.id.clone()),
                        Err(e) => tracing::warn!("could not hold task {} for {run}: {e:#}", t.id),
                    }
                }
                return;
            }
        }
    }

    /// Give back the hold [`Watcher::hold_task`] put on a task, once the
    /// release succeeded. Only a machine hold carrying our marker is undone: a
    /// task the owner has since re-held or changed is left alone.
    ///
    /// Returns whether nothing is left to give back: `false` only when the
    /// write failed, in which case `held_task` is kept so a later lap retries.
    #[must_use]
    fn unhold_task(&self, st: &mut WatchState) -> bool {
        let Some(id) = st.held_task.take() else {
            return true;
        };
        let q = crate::queue::Queue::at(self.home.join("queue"));
        let mut t = match q.get(&id) {
            Ok(t) => t,
            // Only a task file confirmed absent is "nothing to restore";
            // any other failure may be transient, so keep the record.
            Err(_) if matches!(q.path_of(&id).try_exists(), Ok(false)) => return true,
            Err(e) => {
                tracing::warn!("could not read task {id} to restore it after the release: {e:#}");
                st.held_task = Some(id);
                return false;
            }
        };
        let ours = t.status == crate::queue::TaskStatus::Held
            && t.hold_source == Some(crate::queue::HoldSource::Machine)
            && t.hold_reason
                .as_deref()
                .is_some_and(|r| r.starts_with(HOLD_PREFIX));
        if ours {
            t.succeed(crate::queue::CompletionContext::new(
                crate::queue::CompletionActor::DaemonSettle,
                Some("Release completed; restoring the task after its release hold".into()),
                &self.home,
                &t,
            ));
            if let Err(e) = q.put(&mut t) {
                tracing::warn!("could not restore task {id} after the release: {e:#}");
                st.held_task = Some(id);
                return false;
            }
        }
        true
    }

    /// The release is done (`st.job` is finished): give the task back, then
    /// drop the record. If the task cannot be restored the record stays, so
    /// the next lap tries again instead of leaving the task Held for good.
    fn complete(&self, pr: &str, st: &mut WatchState) {
        if self.unhold_task(st) {
            self.finish(pr, st);
        } else {
            self.save(pr, st);
        }
    }

    fn raise_released(&self, pr: &str, url: &str, job: &Job) {
        notices::raise_in(
            &self.home,
            Notice::info(&released_key(pr), format!("Released {} ({pr})", job.tag()))
                .link(Link::Url {
                    url: url.to_owned(),
                })
                .about(self.notice_subjects(pr))
                .for_run(self.load(pr).run),
        );
    }

    /// Ask what to do about a held job. One question per failure.
    fn file_job_question(&self, pr: &str, st: &mut WatchState, job: &Job) {
        let last = job
            .log
            .last()
            .map(|l| format!("\nLast step: {}\n\n{}\n", l.name, l.tail))
            .unwrap_or_default();
        let mut q = Question::new(
            String::new(),
            crate::bump::NOTICE_NODE.to_owned(),
            "release-watch".to_owned(),
            format!("Release {} of {pr} is on hold: retry?", job.tag()),
            format!(
                "Pull request: {}\nWhy it stopped: {}\n{last}\n\
                 Full output is under the magi home's release-local directory.\n\n\
                 - `{RETRY}`: run it again from where it stopped (the tag is not \
                 recreated and finished commands are skipped).\n\
                 - `{LEAVE_IT}`: stop watching; release by hand.\n\n\
                 Nothing is retried on its own; silence is a hold.\n",
                job.pr_url,
                job.failed.clone().unwrap_or_default()
            ),
            vec![RETRY.to_owned(), LEAVE_IT.to_owned()],
        );
        match self.questions().put_executable(&mut q) {
            Ok(()) => st.question = Some(q.id.clone()),
            Err(e) => tracing::warn!("could not file the question for {pr}: {e:#}"),
        }
    }

    /// Read the owner's word on a held job. `true` means `retry`: the job was
    /// resumed. Files the question when there is none yet and the owner has not
    /// already held this exact failure.
    fn settle_job_question(&self, pr: &str, st: &mut WatchState, job: &mut Job) -> bool {
        let why = job.failed.clone().unwrap_or_default();
        if let Some(id) = st.question.clone() {
            match self.questions().get_for_effects(&id) {
                Ok(q) if q.status.open() => return false,
                Ok(q) => {
                    st.question = None;
                    match &q.answer {
                        Some(Answer::Choice(c)) if c == RETRY => {
                            job.resume();
                            st.held = None;
                            return true;
                        }
                        Some(Answer::Choice(c)) if c == LEAVE_IT => {
                            st.ignored = true;
                            if !st.applied.contains(&q.id) {
                                st.applied.push(q.id.clone());
                            }
                            let _ = Notices::at(self.home.join("notifications"))
                                .dismiss(&notices::id_of(&notice_key(pr)));
                        }
                        // Abandoned or anything else: this failure stays held.
                        _ => st.held = Some(why),
                    }
                    return false;
                }
                Err(_) => st.question = None,
            }
        }
        if !st.ignored && st.held.as_deref() != Some(why.as_str()) {
            self.raise(
                pr,
                &st.url,
                format!(
                    "release-failed:{}:{}:{}",
                    job.commit,
                    job.done,
                    job.log.len()
                ),
                failed_message(pr),
            );
            self.file_job_question(pr, st, job);
        }
        false
    }

    /// Apply a settled question's outcome to the record, once.
    fn apply_answer(
        &self,
        pr: &str,
        st: &mut WatchState,
        snap: &RollupView,
        q: &Question,
        now: i64,
    ) {
        st.question = None;
        if st.applied.contains(&q.id) {
            return;
        }
        st.applied.push(q.id.clone());
        if st.applied.len() > 20 {
            st.applied.remove(0);
        }
        match &q.answer {
            Some(Answer::Choice(c)) if c == RERUN_AGAIN => {
                st.held = None;
                if let Some(crate::ask::ChoiceAction::RerunChecks { runs, .. }) = q.chosen_action()
                {
                    // The daemon owns the external call. Suppress the watcher's
                    // automatic rerun, including across a watcher restart.
                    for run in runs {
                        st.reruns.insert(run.clone(), now);
                    }
                    return;
                }
                for c in snap.checks.iter().filter(|c| is_failed(c.verdict)) {
                    if let Some(r) = &c.run {
                        st.reruns.remove(r);
                    }
                }
            }
            Some(Answer::Choice(c)) if c == LEAVE_IT => {
                st.ignored = true;
                if let Err(e) = Notices::at(self.home.join("notifications"))
                    .dismiss(&notices::id_of(&notice_key(pr)))
                {
                    tracing::warn!("could not dismiss the notice for {pr}: {e:#}");
                }
            }
            // `hold`, no answer, abandoned: quiet until something changes.
            _ => st.held = Some(fingerprint(snap)),
        }
    }

    /// The pull request is confirmed merged or closed: clear everything.
    fn finish(&self, pr: &str, st: &WatchState) {
        // Do not retire the last live evidence until per-inquiry receipts are
        // durable too (including recovery after a partial save).
        if !st.applied.is_empty() && !self.save(pr, st) {
            return;
        }
        let _ =
            Notices::at(self.home.join("notifications")).dismiss(&notices::id_of(&notice_key(pr)));
        if let Some(id) = &st.question {
            let _ = self.questions().update(id, |q| {
                q.abandon("the release pull request is no longer open");
                Ok(())
            });
        }
        let _ = std::fs::remove_file(self.state_path(pr));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::land::CheckView;
    use anyhow::Context;
    use std::sync::Mutex;

    const URL: &str = "https://github.com/o/r/pull/7";

    fn check(name: &str, v: Verdict, run: Option<&str>) -> CheckView {
        CheckView {
            name: name.to_owned(),
            verdict: v,
            run: run.map(str::to_owned),
            url: run.map(|r| format!("https://github.com/o/r/actions/runs/{r}/job/1")),
        }
    }

    fn snap(state: PrLifecycle, head: &str, checks: Vec<CheckView>) -> RollupView {
        RollupView {
            url: URL.to_owned(),
            number: 7,
            state,
            head: head.to_owned(),
            checks,
        }
    }

    fn open(checks: Vec<CheckView>) -> RollupView {
        snap(PrLifecycle::Open, "h1", checks)
    }

    fn st_at(progress: i64) -> WatchState {
        WatchState {
            progress_at: progress,
            ..WatchState::default()
        }
    }

    #[test]
    fn release_notice_uses_saved_question_and_checks_its_current_status() {
        let dir = tempfile::tempdir().unwrap();
        let watcher = Watcher::new(Box::new(GhForge), dir.path().to_path_buf());
        let questions = Questions::at(dir.path().join("questions"));
        let mut q = Question::new(
            String::new(),
            crate::bump::NOTICE_NODE.into(),
            "release-watch".into(),
            "Release?".into(),
            String::new(),
            Vec::new(),
        );
        questions.put(&mut q).unwrap();
        let st = WatchState {
            url: "https://example.invalid/o/r/pull/7".into(),
            question: Some(q.id.clone()),
            ..WatchState::default()
        };
        assert!(watcher.save("o/r#7", &st));
        let n = Notice::warn("release-pr:o/r#7", "Release PR is waiting for approval.");
        assert_eq!(
            notices::answerable_question(&n, &questions),
            Some(q.id.clone())
        );
        questions
            .update(&q.id, |q| {
                q.abandon("obsolete approval");
                Ok(())
            })
            .unwrap();
        assert_eq!(notices::answerable_question(&n, &questions), None);
        assert_eq!(question_for_notice(dir.path(), "release-pr:o/r#8"), None);
    }

    #[test]
    fn unreadable_is_unknown_and_merged_or_closed_is_done() {
        assert_eq!(decide(None, &st_at(0), 10, 60), Step::Unknown);
        for s in [PrLifecycle::Merged, PrLifecycle::Closed] {
            assert_eq!(
                decide(Some(&snap(s, "h", vec![])), &st_at(0), 10, 60),
                Step::Done
            );
        }
    }

    #[test]
    fn a_failed_run_is_rerun_even_while_another_run_is_pending() {
        let s = open(vec![
            check("win", Verdict::Fail, Some("11")),
            check("lint", Verdict::Pending, Some("12")),
        ]);
        assert_eq!(
            decide(Some(&s), &st_at(0), 1, 3600),
            Step::Rerun(vec!["11".into()])
        );
    }

    #[test]
    fn a_run_with_a_job_still_pending_is_not_complete() {
        let s = open(vec![
            check("win", Verdict::Fail, Some("11")),
            check("mac", Verdict::Pending, Some("11")),
        ]);
        assert_eq!(decide(Some(&s), &st_at(0), 1, 3600), Step::Wait);
    }

    #[test]
    fn one_rerun_per_run_then_grace_then_escalation() {
        let s = open(vec![check("win", Verdict::Fail, Some("11"))]);
        let mut st = st_at(0);
        st.reruns.insert("11".into(), 100);
        assert_eq!(decide(Some(&s), &st, 100 + RERUN_GRACE - 1, 0), Step::Wait);
        assert_eq!(
            decide(Some(&s), &st, 100 + RERUN_GRACE, 0),
            Step::Escalate(Why::StillRed)
        );
    }

    #[test]
    fn a_failure_with_no_run_id_goes_straight_to_a_human_once_settled() {
        let s = open(vec![check("ci/ext", Verdict::Fail, None)]);
        assert_eq!(
            decide(Some(&s), &st_at(0), 1, 0),
            Step::Escalate(Why::StillRed)
        );
        let s = open(vec![
            check("ci/ext", Verdict::Fail, None),
            check("x", Verdict::Pending, Some("5")),
        ]);
        assert_eq!(decide(Some(&s), &st_at(0), 1, 0), Step::Wait);
    }

    #[test]
    fn no_progress_for_the_bounded_time_escalates_and_zero_disables_it() {
        let s = open(vec![check("a", Verdict::Pass, Some("1"))]);
        assert_eq!(decide(Some(&s), &st_at(0), 3599, 3600), Step::Wait);
        assert_eq!(
            decide(Some(&s), &st_at(0), 3600, 3600),
            Step::Escalate(Why::Stalled)
        );
        assert_eq!(decide(Some(&s), &st_at(0), 99_999, 0), Step::Wait);
    }

    #[test]
    fn held_and_ignored_stay_quiet_until_the_fingerprint_moves() {
        let s = open(vec![check("a", Verdict::Fail, None)]);
        let mut st = st_at(0);
        st.held = Some(fingerprint(&s));
        assert_eq!(decide(Some(&s), &st, 99_999, 60), Step::Wait);
        let moved = open(vec![
            check("a", Verdict::Pass, None),
            check("b", Verdict::Fail, None),
        ]);
        assert_eq!(
            decide(Some(&moved), &st, 99_999, 60),
            Step::Escalate(Why::StillRed)
        );
        st.ignored = true;
        assert_eq!(decide(Some(&moved), &st, 99_999, 60), Step::Wait);
    }

    #[test]
    fn observe_restarts_the_clock_only_on_change_and_forgets_reruns_on_a_new_head() {
        let mut st = st_at(0);
        let a = open(vec![check("a", Verdict::Pending, Some("1"))]);
        observe(&mut st, &a, 10);
        assert_eq!(st.progress_at, 10);
        observe(&mut st, &a, 50);
        assert_eq!(st.progress_at, 10);
        st.reruns.insert("1".into(), 5);
        observe(
            &mut st,
            &snap(PrLifecycle::Open, "h2", a.checks.clone()),
            60,
        );
        assert!(st.reruns.is_empty());
        assert_eq!(st.progress_at, 60);
    }

    #[test]
    fn pr_key_names_owner_repo_and_number() {
        assert_eq!(pr_key(URL).as_deref(), Some("o/r#7"));
        assert_eq!(pr_key("https://github.com/o/r/issues/7"), None);
        assert_eq!(pr_key("nonsense"), None);
    }

    #[test]
    fn notice_wording_does_not_vary_between_polls() {
        assert_eq!(rerun_message("o/r#7"), rerun_message("o/r#7"));
        assert!(
            !human_message("o/r#7")
                .chars()
                .any(|c| c.is_ascii_digit() && c != '7')
        );
    }

    #[test]
    fn the_release_question_is_not_claimed_by_other_machinery() {
        let q = Question::new(
            String::new(),
            crate::bump::NOTICE_NODE.into(),
            "release-watch".into(),
            "s".into(),
            String::new(),
            vec![HOLD.into()],
        );
        // The watcher's question is served by a deputy, but still covers nothing.
        assert_eq!(
            crate::deputy::kind_of(&q),
            Some(crate::deputy::Kind::Release)
        );
        let n = Notice::warn("release-pr:o/r#7", "m").about([String::new()]);
        assert!(!notices::covers(&q, &n));
        // A choice-less notice on the same node (seat `bump`) gets no deputy.
        let mut plain = q.clone();
        plain.seat = "bump".into();
        assert_eq!(crate::deputy::kind_of(&plain), None);
    }

    #[derive(Default)]
    struct Fake {
        snap: Mutex<Option<RollupView>>,
        reruns: Mutex<Vec<String>>,
        local: Mutex<bool>,
        info: Mutex<Option<PrInfo>>,
        merges: Mutex<Vec<String>>,
        ci: Mutex<crate::config::MergeCi>,
        readiness: Mutex<ReleaseReadiness>,
        updates: Mutex<Vec<String>>,
        update_fails: Mutex<bool>,
        update_refused: Mutex<bool>,
        update_polling: tokio::sync::Notify,
        update_observe: tokio::sync::Notify,
        /// `graph.land_approval` as read; `None` is an unreadable config.
        approval: Mutex<Option<bool>>,
        merge_fails: Mutex<bool>,
        /// Accepted without confirmation, or a lost command response.
        unconfirmed: Mutex<Option<bool>>,
        /// `Config::discover` itself fails.
        config_fails: Mutex<bool>,
        merge_paused: std::sync::atomic::AtomicBool,
        merge_entered: tokio::sync::Notify,
        merge_release: tokio::sync::Notify,
    }

    impl ReleaseForge for std::sync::Arc<Fake> {
        fn list<'a>(&'a self, _: &'a Path) -> Fut<'a, Result<Vec<(String, String)>>> {
            Box::pin(async { Ok(vec![("chore/release-v1.0.0".to_owned(), URL.to_owned())]) })
        }
        fn snapshot<'a>(&'a self, _: &'a Path, _: &'a str) -> Fut<'a, Result<RollupView>> {
            let s = self.snap.lock().unwrap().clone();
            Box::pin(async move { s.context("unreadable") })
        }
        fn base<'a>(&'a self, _: &'a Path, _: &'a str) -> Fut<'a, Result<String>> {
            Box::pin(async { Ok("main".into()) })
        }
        fn rerun<'a>(&'a self, _: &'a Path, run: &'a str) -> Fut<'a, Result<()>> {
            self.reruns.lock().unwrap().push(run.to_owned());
            Box::pin(async { Ok(()) })
        }
        fn config<'a>(&'a self, _: &'a Path) -> Fut<'a, Result<crate::config::Config>> {
            if *self.config_fails.lock().unwrap() {
                return Box::pin(async { bail!("unreadable config") });
            }
            let mut c = crate::config::Config::default();
            c.merge.ci = *self.ci.lock().unwrap();
            if *self.local.lock().unwrap() {
                c.release.mode = crate::config::ReleaseMode::Local;
                c.release.commands = vec!["true".to_owned()];
            }
            Box::pin(async move { Ok(c) })
        }
        fn info<'a>(&'a self, _: &'a Path, _: &'a str) -> Fut<'a, Result<PrInfo>> {
            let i = self.info.lock().unwrap().clone();
            Box::pin(async move { i.context("no info") })
        }
        fn merge_ready<'a>(
            &'a self,
            _: &'a Path,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: bool,
        ) -> Fut<'a, Result<ReleaseReadiness>> {
            let readiness = *self.readiness.lock().unwrap();
            Box::pin(async move { Ok(readiness) })
        }
        fn update_branch<'a>(
            &'a self,
            _: &'a Path,
            _: &'a str,
            head: &'a str,
        ) -> Fut<'a, Result<bool>> {
            self.updates.lock().unwrap().push(head.to_owned());
            let fails = *self.update_fails.lock().unwrap();
            let refused = *self.update_refused.lock().unwrap();
            Box::pin(async move {
                anyhow::ensure!(!fails, "lost update response");
                Ok(!refused)
            })
        }
        fn poll_update(&self) -> Fut<'_, ()> {
            Box::pin(async move {
                self.update_polling.notify_one();
                self.update_observe.notified().await;
            })
        }
        fn merge<'a>(&'a self, _: &'a Path, _: &'a str, head: &'a str) -> Fut<'a, Result<bool>> {
            self.merges.lock().unwrap().push(head.to_owned());
            let fails = *self.merge_fails.lock().unwrap();
            let unconfirmed = *self.unconfirmed.lock().unwrap();
            Box::pin(async move {
                if self.merge_paused.load(std::sync::atomic::Ordering::SeqCst) {
                    self.merge_entered.notify_one();
                    self.merge_release.notified().await;
                }
                if let Some(accepted) = unconfirmed {
                    return if accepted {
                        Ok(true)
                    } else {
                        Err(anyhow::anyhow!("lost response"))
                    };
                }
                if fails {
                    Ok(false)
                } else {
                    if let Some(snap) = self.snap.lock().unwrap().as_mut() {
                        snap.state = PrLifecycle::Merged;
                    }
                    Ok(true)
                }
            })
        }
        fn land_approval<'a>(&'a self, _: &'a Path) -> Fut<'a, Result<bool>> {
            let a = *self.approval.lock().unwrap();
            Box::pin(async move { a.context("unreadable config") })
        }
    }

    fn rig() -> (tempfile::TempDir, std::sync::Arc<Fake>, Watcher) {
        let dir = tempfile::tempdir().unwrap();
        let fake = std::sync::Arc::new(Fake::default());
        // The repository's default: `graph.land_approval` on.
        *fake.approval.lock().unwrap() = Some(true);
        let w = Watcher::new(Box::new(fake.clone()), dir.path().to_path_buf());
        (dir, fake, w)
    }

    #[tokio::test]
    async fn actions_release_waits_for_green_and_exact_owner_approval() {
        let (_dir, fake, watcher) = rig();
        let repo = Path::new("/nowhere");
        *fake.snap.lock().unwrap() = Some(open(vec![]));
        watcher.watch(repo, URL, 60, 1, &|| false).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        assert!(watcher.questions().list().is_empty());
        *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pass, Some("1"))]));
        watcher.watch(repo, URL, 60, 2, &|| false).await;
        let question = watcher.questions().list().pop().unwrap();
        assert_eq!(question.merge_target.unwrap().head, "h1");
        watcher.watch(repo, URL, 60, 3, &|| false).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        answer(&watcher, &question.id, land::APPROVE);
        *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pending, Some("1"))]));
        watcher.watch(repo, URL, 60, 4, &|| false).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pass, Some("1"))]));
        watcher.watch(repo, URL, 60, 5, &|| false).await;
        assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h1"]);
        assert!(!watcher.state_path("o/r#7").exists());
    }

    #[test]
    fn release_readiness_never_treats_missing_protection_state_as_ready() {
        use ReleaseReadiness::*;
        let mut view = serde_json::json!({
            "state": "OPEN",
            "headRefOid": "h1",
            "baseRefName": "main",
            "autoMergeRequest": null,
            "mergeStateStatus": "CLEAN",
        });
        assert_eq!(release_readiness(&view, "main", "h1", false), Ready);
        assert_eq!(release_readiness(&view, "main", "h2", false), Wait);
        assert_eq!(release_readiness(&view, "stable", "h1", false), Wait);
        for status in ["BLOCKED", "DIRTY", "UNKNOWN", "DRAFT"] {
            view["mergeStateStatus"] = status.into();
            assert_eq!(release_readiness(&view, "main", "h1", false), Wait);
        }
        view["mergeStateStatus"] = "BEHIND".into();
        assert_eq!(release_readiness(&view, "main", "h1", false), Behind);
        view.as_object_mut().unwrap().remove("autoMergeRequest");
        assert_eq!(release_readiness(&view, "main", "h1", false), Wait);
    }

    #[tokio::test]
    async fn actions_release_without_ci_still_requires_approval_and_forge_readiness() {
        let (_dir, fake, watcher) = rig();
        let repo = Path::new("/nowhere");
        *fake.ci.lock().unwrap() = crate::config::MergeCi::None;
        *fake.snap.lock().unwrap() = Some(open(vec![]));
        *fake.readiness.lock().unwrap() = ReleaseReadiness::Wait;
        watcher.watch(repo, URL, 60, 1, &|| false).await;
        let question = watcher.questions().list().pop().unwrap();
        assert!(question.detail.contains("CI is not expected"));
        assert_eq!(question.merge_target.unwrap().head, "h1");
        answer(&watcher, &question.id, land::APPROVE);
        watcher.watch(repo, URL, 60, 2, &|| false).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        *fake.readiness.lock().unwrap() = ReleaseReadiness::Ready;
        // Switching back to Expected while CI is absent does not merge.
        *fake.ci.lock().unwrap() = crate::config::MergeCi::Expected;
        watcher.watch(repo, URL, 60, 3, &|| false).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        *fake.ci.lock().unwrap() = crate::config::MergeCi::None;
        watcher.watch(repo, URL, 60, 4, &|| false).await;
        assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h1"]);
    }

    #[tokio::test]
    async fn behind_release_updates_only_under_lane_and_reapproves_the_new_green_head() {
        use crate::landing_lane::{self, LaneKey, Wait};
        for lost_response in [false, true] {
            let (dir, fake, watcher) = rig();
            let repo = Path::new("/nowhere");
            *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pass, Some("1"))]));
            watcher.watch(repo, URL, 60, 1, &|| false).await;
            let question = watcher.questions().list().pop().unwrap();
            answer(&watcher, &question.id, land::APPROVE);

            let key = LaneKey::forge(URL, "main").unwrap();
            let ordinary = landing_lane::acquire(dir.path(), &key, "ordinary", &Wait::standard())
                .await
                .unwrap();
            let mut lap = Box::pin(watcher.watch(repo, URL, 60, 2, &|| false));
            tokio::select! {
                () = &mut lap => panic!("release passed its occupied landing lane"),
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            assert!(fake.updates.lock().unwrap().is_empty());
            *fake.readiness.lock().unwrap() = ReleaseReadiness::Behind;
            *fake.update_fails.lock().unwrap() = lost_response;
            drop(ordinary);
            tokio::select! {
                () = &mut lap => panic!("release did not wait for the asynchronous update"),
                () = fake.update_polling.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(2)) => panic!("update never submitted"),
            }
            assert_eq!(fake.updates.lock().unwrap().as_slice(), ["h1"]);
            assert!(fake.merges.lock().unwrap().is_empty());
            assert!(
                landing_lane::acquire(
                    dir.path(),
                    &key,
                    "ordinary",
                    &Wait::bounded(Duration::from_millis(20)),
                )
                .await
                .is_err(),
                "the lane must remain held through the update"
            );
            // Simulate cancellation while the forge still reports the old head.
            drop(lap);

            // HTTP acceptance and a lost response alike leave the same head
            // temporarily visible. Restarting must not repeat the mutation.
            let restarted = Watcher::new(Box::new(fake.clone()), dir.path().to_path_buf());
            let mut resumed = Box::pin(restarted.watch(repo, URL, 60, 3, &|| false));
            tokio::select! {
                () = &mut resumed => panic!("pending base update not reconciled"),
                () = fake.update_polling.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(2)) => panic!("update observation never resumed"),
            }
            assert_eq!(fake.updates.lock().unwrap().as_slice(), ["h1"]);
            *fake.readiness.lock().unwrap() = ReleaseReadiness::Ready;
            *fake.snap.lock().unwrap() = Some(snap(
                PrLifecycle::Open,
                "h2",
                vec![check("ci", Verdict::Pending, Some("2"))],
            ));
            fake.update_observe.notify_one();
            tokio::select! {
                () = &mut resumed => panic!("released the lane while new-head CI was pending"),
                () = fake.update_polling.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(2)) => panic!("CI observation never started"),
            }
            assert!(fake.merges.lock().unwrap().is_empty());
            assert_eq!(restarted.questions().list().len(), 1);
            assert!(
                landing_lane::acquire(
                    dir.path(),
                    &key,
                    "ordinary",
                    &Wait::bounded(Duration::from_millis(20)),
                )
                .await
                .is_err(),
                "the lane must remain held through new-head CI"
            );
            // A new head with red CI releases the lane for maintenance, not
            // a merge on the old approval.
            *fake.snap.lock().unwrap() = Some(snap(
                PrLifecycle::Open,
                "h2",
                vec![check("ci", Verdict::Fail, Some("2"))],
            ));
            fake.update_observe.notify_one();
            resumed.await;
            restarted.watch(repo, URL, 60, 4, &|| false).await;
            assert_eq!(fake.reruns.lock().unwrap().as_slice(), ["2"]);
            assert!(fake.merges.lock().unwrap().is_empty());
            *fake.snap.lock().unwrap() = Some(snap(
                PrLifecycle::Open,
                "h2",
                vec![check("ci", Verdict::Pass, Some("2"))],
            ));
            restarted.watch(repo, URL, 60, 5, &|| false).await;
            let question = restarted
                .questions()
                .list()
                .into_iter()
                .find(|q| q.status.open())
                .unwrap();
            assert_eq!(question.merge_target.unwrap().head, "h2");
            assert!(fake.merges.lock().unwrap().is_empty());
            answer(&restarted, &question.id, land::APPROVE);
            restarted.watch(repo, URL, 60, 6, &|| false).await;
            assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h2"]);
        }
    }

    #[test]
    fn base_update_refusal_requires_an_explicit_http_response() {
        assert!(update_refused("HTTP/2.0 422 Unprocessable Entity\r\n"));
        assert!(update_refused("HTTP/1.1 403 Forbidden\r\n"));
        assert!(!update_refused("network failure: HTTP 422"));
        assert!(!update_refused("HTTP/2.0 502 Bad Gateway\r\n"));
    }

    #[tokio::test]
    async fn refused_base_update_holds_only_the_refused_head() {
        let (_dir, fake, watcher) = rig();
        let repo = Path::new("/nowhere");
        *fake.approval.lock().unwrap() = Some(false);
        *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pass, Some("1"))]));
        *fake.readiness.lock().unwrap() = ReleaseReadiness::Behind;
        *fake.update_refused.lock().unwrap() = true;
        watcher.watch(repo, URL, 60, 1, &|| false).await;
        let state = watcher.load("o/r#7");
        assert!(state.base_update.is_none());
        assert_eq!(state.held_head.as_deref(), Some("h1"));
        watcher.watch(repo, URL, 60, 2, &|| false).await;
        assert_eq!(fake.updates.lock().unwrap().as_slice(), ["h1"]);
        assert!(fake.merges.lock().unwrap().is_empty());
        *fake.readiness.lock().unwrap() = ReleaseReadiness::Ready;
        *fake.snap.lock().unwrap() = Some(snap(
            PrLifecycle::Open,
            "h2",
            vec![check("ci", Verdict::Pass, Some("2"))],
        ));
        watcher.watch(repo, URL, 60, 3, &|| false).await;
        assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h2"]);
    }

    #[tokio::test]
    async fn release_receipt_fences_accepted_and_lost_submissions_across_restart() {
        use crate::landing_lane::{self, LaneKey, ReceiptState, Wait};
        for accepted in [true, false] {
            let (dir, fake, watcher) = rig();
            let repo = Path::new("/nowhere");
            *fake.approval.lock().unwrap() = Some(false);
            *fake.unconfirmed.lock().unwrap() = Some(accepted);
            *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pass, Some("1"))]));
            watcher.watch(repo, URL, 60, 1, &|| false).await;
            let key = LaneKey::forge(URL, "main").unwrap();
            let op = release_op(URL);
            let grant = landing_lane::acquire(dir.path(), &key, &op, &Wait::standard())
                .await
                .unwrap();
            let receipt = grant.receipt(&op).unwrap().unwrap();
            assert_eq!(receipt.head, "h1");
            assert_eq!(
                receipt.state,
                if accepted {
                    ReceiptState::Accepted
                } else {
                    ReceiptState::Uncertain
                }
            );
            drop(grant);
            // An OPEN read and a new head do not prove the old call refused.
            *fake.snap.lock().unwrap() = Some(snap(
                PrLifecycle::Open,
                "h2",
                vec![check("ci", Verdict::Pass, Some("2"))],
            ));
            let restarted = Watcher::new(Box::new(fake.clone()), dir.path().to_path_buf());
            restarted.watch(repo, URL, 60, 2, &|| false).await;
            assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h1"]);
            let grant = landing_lane::acquire(dir.path(), &key, &op, &Wait::standard())
                .await
                .unwrap();
            let current = grant.receipt(&op).unwrap().unwrap();
            assert_eq!(current.state, receipt.state);
            assert_eq!(current.started_at, receipt.started_at);
            drop(grant);
            *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h2", vec![]));
            restarted.watch(repo, URL, 60, 3, &|| false).await;
            assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h1"]);
            let grant = landing_lane::acquire(dir.path(), &key, &op, &Wait::standard())
                .await
                .unwrap();
            assert!(grant.receipt(&op).unwrap().is_none());
            assert!(!restarted.state_path("o/r#7").exists());
        }
    }

    #[tokio::test]
    async fn interrupted_release_submission_is_not_replayed_by_another_watcher() {
        use crate::landing_lane::{self, LaneKey, ReceiptState, Wait};
        let (dir, fake, watcher) = rig();
        let repo = Path::new("/nowhere");
        *fake.approval.lock().unwrap() = Some(false);
        *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pass, Some("1"))]));
        fake.merge_paused
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut interrupted = Box::pin(watcher.watch(repo, URL, 60, 1, &|| false));
        tokio::select! {
            () = fake.merge_entered.notified() => {}
            () = &mut interrupted => panic!("merge not submitted"),
            () = tokio::time::sleep(Duration::from_secs(2)) => panic!("merge never started"),
        }
        let key = LaneKey::forge(URL, "main").unwrap();
        let op = release_op(URL);
        let grant = landing_lane::acquire(dir.path(), &key, &op, &Wait::standard())
            .await
            .unwrap();
        assert_eq!(
            grant.receipt(&op).unwrap().unwrap().state,
            ReceiptState::Started
        );
        drop(grant);
        let other = Watcher::new(Box::new(fake.clone()), dir.path().to_path_buf());
        // A concurrent service or standalone watcher cannot enter while the
        // first owns the PR; a restart also cannot replay the Started receipt.
        other.watch(repo, URL, 60, 2, &|| false).await;
        assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h1"]);
        drop(interrupted);
        fake.merge_paused
            .store(false, std::sync::atomic::Ordering::SeqCst);
        other.watch(repo, URL, 60, 3, &|| false).await;
        assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h1"]);
    }

    #[tokio::test]
    async fn release_rechecks_ci_after_waiting_for_same_target_not_other_target() {
        use crate::landing_lane::{self, LaneKey, Wait};
        let (dir, fake, watcher) = rig();
        let repo = Path::new("/nowhere");
        *fake.approval.lock().unwrap() = Some(false);
        *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pass, Some("1"))]));
        let same = LaneKey::forge("git@github.com:o/r.git", "main").unwrap();
        let other = LaneKey::forge(URL, "stable").unwrap();
        let wait = Wait::bounded(Duration::from_secs(1));
        let same_guard = landing_lane::acquire(dir.path(), &same, "ordinary", &wait)
            .await
            .unwrap();
        let _other_guard = landing_lane::acquire(dir.path(), &other, "stable", &wait)
            .await
            .unwrap();
        let lap = watcher.watch(repo, URL, 60, 1, &|| false);
        tokio::pin!(lap);
        tokio::select! {
            () = &mut lap => panic!("release passed its occupied landing lane"),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        assert!(fake.merges.lock().unwrap().is_empty());
        *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pending, Some("1"))]));
        drop(same_guard);
        lap.await;
        assert!(fake.merges.lock().unwrap().is_empty());
        *fake.snap.lock().unwrap() = Some(open(vec![check("ci", Verdict::Pass, Some("1"))]));
        tokio::time::timeout(
            Duration::from_secs(1),
            watcher.watch(repo, URL, 60, 2, &|| false),
        )
        .await
        .expect("unrelated stable lane must not block release into main");
        assert_eq!(fake.merges.lock().unwrap().as_slice(), ["h1"]);
    }

    fn red() -> RollupView {
        open(vec![check("win", Verdict::Fail, Some("11"))])
    }

    #[tokio::test]
    async fn reruns_once_survives_a_restart_then_escalates_with_one_question() {
        let (dir, fake, w) = rig();
        *fake.snap.lock().unwrap() = Some(red());
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        w.lap(std::slice::from_ref(&repo), 3600, 1000, &no).await;
        assert_eq!(*fake.reruns.lock().unwrap(), vec!["11".to_owned()]);

        // A restart is a new Watcher over the same home: no second rerun.
        let w2 = Watcher::new(Box::new(fake.clone()), dir.path().to_path_buf());
        w2.lap(
            std::slice::from_ref(&repo),
            3600,
            1000 + RERUN_GRACE - 1,
            &no,
        )
        .await;
        assert_eq!(fake.reruns.lock().unwrap().len(), 1);
        assert!(w2.questions().list().is_empty());

        w2.lap(
            std::slice::from_ref(&repo),
            3600,
            1000 + RERUN_GRACE + 1,
            &no,
        )
        .await;
        w2.lap(
            std::slice::from_ref(&repo),
            3600,
            1000 + RERUN_GRACE + 400,
            &no,
        )
        .await;
        assert_eq!(fake.reruns.lock().unwrap().len(), 1);
        let qs = w2.questions().list();
        assert_eq!(qs.len(), 1, "asked once, not every lap");
        assert_eq!(qs[0].node, crate::bump::NOTICE_NODE);
        assert!(qs[0].detail.contains("win") && qs[0].detail.contains(URL));
        assert_eq!(qs[0].choices, vec![RERUN_AGAIN, HOLD, LEAVE_IT]);
        let ns = Notices::at(dir.path().join("notifications")).list();
        assert_eq!(ns.len(), 1);
        assert_eq!(ns[0].key, "release-pr:o/r#7");
        assert_eq!(
            ns[0].link,
            Some(Link::Url {
                url: URL.to_owned(),
            })
        );
    }

    async fn escalated() -> (tempfile::TempDir, std::sync::Arc<Fake>, Watcher, String) {
        let (dir, fake, w) = rig();
        *fake.snap.lock().unwrap() = Some(red());
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        w.lap(std::slice::from_ref(&repo), 3600, 1000, &no).await;
        w.lap(&[repo], 3600, 2000, &no).await;
        let id = w.questions().list()[0].id.clone();
        (dir, fake, w, id)
    }

    fn answer(w: &Watcher, id: &str, choice: &str) {
        w.questions()
            .update(id, |q| q.answer(Answer::Choice(choice.to_owned())))
            .unwrap();
    }

    #[test]
    fn quiet_effect_receipts_survive_watch_retirement_and_restart() {
        for choice in [HOLD, LEAVE_IT, RERUN_AGAIN] {
            let (dir, _fake, w) = rig();
            let mut q = Question::new(
                "run".into(),
                crate::bump::NOTICE_NODE.into(),
                "release-watch".into(),
                "stalled release".into(),
                String::new(),
                vec![choice.into()],
            );
            q.answer(Answer::Choice(choice.into())).unwrap();
            let mut st = WatchState {
                url: URL.into(),
                question: Some(q.id.clone()),
                ..WatchState::default()
            };
            assert!(
                !quiet_effect_applied(dir.path(), &q).unwrap(),
                "answering is not application"
            );
            w.apply_answer("o/r#7", &mut st, &red(), &q, 3000);
            assert!(
                !quiet_effect_applied(dir.path(), &q).unwrap(),
                "memory is not durable evidence"
            );
            assert!(w.save("o/r#7", &st));
            assert_eq!(
                quiet_effect_applied(dir.path(), &q).unwrap(),
                choice != RERUN_AGAIN
            );
            // Both the rolling applied list and the live watch may disappear.
            st.applied.clear();
            assert!(w.save("o/r#7", &st));
            w.finish("o/r#7", &st);
            assert!(w.stored().is_empty());
            assert_eq!(
                quiet_effect_applied(dir.path(), &q).unwrap(),
                choice != RERUN_AGAIN
            );
        }
    }

    #[test]
    fn receipt_write_failure_keeps_the_watch_for_reconciliation() {
        let (dir, _fake, w) = rig();
        let mut q = Question::new(
            "run".into(),
            crate::bump::NOTICE_NODE.into(),
            "release-watch".into(),
            "release".into(),
            String::new(),
            vec![HOLD.into()],
        );
        q.answer(Answer::Choice(HOLD.into())).unwrap();
        let mut st = WatchState {
            url: URL.into(),
            ..WatchState::default()
        };
        w.apply_answer("o/r#7", &mut st, &red(), &q, 3000);
        let receipts = dir.path().join("release-watch-receipts");
        std::fs::write(&receipts, "unavailable").unwrap();
        assert!(!w.save("o/r#7", &st));
        w.finish("o/r#7", &st);
        assert_eq!(w.stored().len(), 1, "live effect evidence is retained");
        std::fs::remove_file(receipts).unwrap();
        let restarted = Watcher::new(
            Box::new(std::sync::Arc::new(Fake::default())),
            dir.path().into(),
        );
        restarted.finish("o/r#7", &restarted.load("o/r#7"));
        assert!(restarted.stored().is_empty());
        assert!(quiet_effect_applied(dir.path(), &q).unwrap());
    }

    #[tokio::test]
    async fn legacy_rerun_again_reruns_exactly_once_more() {
        let (_d, fake, w, id) = escalated().await;
        w.questions()
            .update(&id, |q| {
                q.actions.clear();
                Ok(())
            })
            .unwrap();
        answer(&w, &id, RERUN_AGAIN);
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        w.lap(std::slice::from_ref(&repo), 3600, 3000, &no).await;
        w.lap(&[repo], 3600, 3001, &no).await;
        assert_eq!(fake.reruns.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn typed_rerun_is_left_to_the_daemon_instead_of_the_watcher() {
        let (_d, fake, w, id) = escalated().await;
        let q = w.questions().get(&id).unwrap();
        assert!(
            matches!(q.actions.get(RERUN_AGAIN), Some(crate::ask::ChoiceAction::RerunChecks { head, runs, .. })
            if head == "h1" && runs == &["11"])
        );
        answer(&w, &id, RERUN_AGAIN);
        w.lap(&[PathBuf::from("/nowhere")], 3600, 3000, &|| false)
            .await;
        assert_eq!(
            fake.reruns.lock().unwrap().len(),
            1,
            "only the earlier automatic rerun"
        );
    }

    #[test]
    fn no_failed_workflow_means_no_rerun_choice() {
        let snap = open(vec![check("external", Verdict::Fail, None)]);
        assert_eq!(maintenance_choices(&snap), vec![HOLD, LEAVE_IT]);
    }

    #[tokio::test]
    async fn hold_and_silence_do_not_reask_and_leave_it_dismisses() {
        let (d, fake, w, id) = escalated().await;
        answer(&w, &id, HOLD);
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        for t in [3000, 90_000, 200_000] {
            w.lap(std::slice::from_ref(&repo), 3600, t, &no).await;
        }
        assert_eq!(w.questions().list().len(), 1, "held: no second question");
        assert_eq!(fake.reruns.lock().unwrap().len(), 1);

        let (d2, _f2, w2, id2) = escalated().await;
        answer(&w2, &id2, LEAVE_IT);
        w2.lap(std::slice::from_ref(&repo), 3600, 3000, &no).await;
        let ns = Notices::at(d2.path().join("notifications")).list();
        assert!(ns.is_empty(), "dismissed notices are hidden");
        drop(d);
    }

    /// Give the question a deputy seat the way `Deputies::attach` + a turn do.
    fn with_deputy(w: &Watcher, id: &str, home: &Path) -> String {
        let seat = crate::agent::SeatState::new(&crate::ask::deputy_seat_key(id), "a", 1);
        let key = seat.key.clone();
        let brief = deputy_brief(&w.questions().get(id).unwrap(), home);
        w.questions()
            .update(id, |q| {
                let mut d = crate::ask::Deputy::new(brief);
                d.seat = Some(seat);
                q.deputy = Some(d);
                Ok(())
            })
            .unwrap();
        key
    }

    #[tokio::test]
    async fn the_brief_names_the_pull_request_and_what_leave_it_really_does() {
        let (d, _f, w, id) = escalated().await;
        let q = w.questions().get(&id).unwrap();
        let b = deputy_brief(&q, d.path());
        assert!(b.contains(URL), "{b}");
        assert!(
            b.contains("`leave it`") && b.contains("does NOT close"),
            "{b}"
        );
        assert!(b.contains("`rerun again`") && b.contains("`hold`"), "{b}");
        assert!(!b.contains("`merge`"), "no merge on an escalation: {b}");

        // No record naming the question: said, not invented.
        let empty = tempfile::tempdir().unwrap();
        let b = deputy_brief(&q, empty.path());
        assert!(b.contains("could not be found") && !b.contains(URL), "{b}");
    }

    #[tokio::test]
    async fn a_settled_leave_it_is_applied_once_by_the_watcher_and_closes_nothing() {
        let (d, fake, w, id) = escalated().await;
        let seat = with_deputy(&w, &id, d.path());
        let say = "クローズしていいよ。private repo だから、何回やっても失敗しちゃうから";
        w.questions().update(&id, |q| q.say(say)).unwrap();
        w.questions()
            .update(&id, |q| q.settle_by_deputy(&seat, LEAVE_IT, None))
            .unwrap();
        let q = w.questions().get(&id).unwrap();
        assert_eq!(q.answer, Some(Answer::Choice(LEAVE_IT.to_owned())));

        let repo = PathBuf::from("/nowhere");
        let no = || false;
        for t in [3000, 3100] {
            w.lap(std::slice::from_ref(&repo), 3600, t, &no).await;
        }
        let st = w.stored().pop().unwrap();
        assert!(st.ignored, "watching stopped");
        assert_eq!(st.applied, vec![id.clone()], "applied exactly once");
        assert!(
            Notices::at(d.path().join("notifications"))
                .list()
                .is_empty()
        );
        assert_eq!(fake.reruns.lock().unwrap().len(), 1, "no extra rerun");
        assert_eq!(w.questions().list().len(), 1, "no second question");
    }

    #[tokio::test]
    async fn the_task_of_a_release_question_comes_from_the_watch_record() {
        let (d, _f, w, id) = escalated().await;
        let q = w.questions().get(&id).unwrap();
        let queue = crate::queue::Queue::at(d.path().join("queue"));
        assert!(
            task_of_question(d.path(), &q, &queue).is_none(),
            "no run known"
        );
        assert!(task_of_question(d.path(), &q, &queue).is_none());
        let mut st = w.stored().pop().unwrap();
        st.run = Some("run-1".into());
        w.save("o/r#7", &st);
        // A known run with no task is still nothing to refuse on.
        assert!(task_of_question(d.path(), &q, &queue).is_none());
        let mut t = crate::queue::Task::new(
            "t".into(),
            "i".into(),
            PathBuf::from("/nowhere"),
            crate::queue::Source::Human,
        );
        t.runs.push("run-1".into());
        queue.put(&mut t).unwrap();
        assert_eq!(task_of_question(d.path(), &q, &queue).unwrap().id, t.id);
    }

    #[tokio::test]
    async fn merged_clears_the_notice_the_question_and_the_record() {
        let (d, fake, w, _id) = escalated().await;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h1", vec![]));
        let repo = PathBuf::from("/nowhere");
        w.lap(&[repo], 3600, 5000, &(|| false)).await;
        assert!(
            Notices::at(d.path().join("notifications"))
                .list()
                .is_empty()
        );
        assert!(w.questions().list().iter().all(|q| !q.status.open()));
        assert!(w.stored().is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_forge_changes_nothing() {
        let (_d, fake, w) = rig();
        *fake.snap.lock().unwrap() = None;
        w.lap(&[PathBuf::from("/nowhere")], 60, 99_999, &(|| false))
            .await;
        assert!(fake.reruns.lock().unwrap().is_empty());
        assert!(w.questions().list().is_empty());
        assert!(w.stored().is_empty());
    }

    #[tokio::test]
    async fn no_rerun_when_the_record_cannot_be_saved() {
        let (d, fake, w) = rig();
        *fake.snap.lock().unwrap() = Some(red());
        // A file where the directory should be makes every save fail.
        std::fs::write(d.path().join("release-watch"), "x").unwrap();
        w.lap(&[PathBuf::from("/nowhere")], 3600, 1000, &(|| false))
            .await;
        assert!(fake.reruns.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_park_stops_the_lap_before_any_call() {
        let (_d, fake, w) = rig();
        *fake.snap.lock().unwrap() = Some(red());
        w.lap(&[PathBuf::from("/nowhere")], 60, 1000, &(|| true))
            .await;
        assert!(fake.reruns.lock().unwrap().is_empty());
    }

    // ---- [release] mode = "local" ----

    #[tokio::test]
    async fn local_quiet_decisions_reconcile_through_the_real_watch_consumers() {
        use crate::{
            queue::{Queue, Source, Task},
            talk::{self, Talks},
            task_decision::Status,
            task_inquiry::Outbox,
        };
        for choice in [HOLD, LEAVE_IT] {
            let (dir, fake, w) = rig();
            let home = dir.path();
            let repo = home.join("repo");
            std::fs::create_dir(&repo).unwrap();
            let mut config = crate::config::Config::default();
            config.agents.push(
                serde_json::from_value(serde_json::json!({
                    "id": "test", "kind": "command", "command": [std::env::current_exe().unwrap()]
                }))
                .unwrap(),
            );
            let talks = Talks::at(home.join("talks"));
            let chat = talk::begin(&talks, &config, repo.clone(), Some("test")).unwrap();
            let queue = Queue::at(home.join("queue"));
            let mut task = Task::new(
                "release".into(),
                "release".into(),
                repo.clone(),
                Source::Human,
            );
            task.runs.push("run1".into());
            task.origin_chat = Some(chat.id.clone());
            task.status = crate::queue::TaskStatus::Done;
            queue.put(&mut task).unwrap();
            register(home, &repo, URL, "run1", true);
            *fake.local.lock().unwrap() = true;
            *fake.snap.lock().unwrap() = Some(snap(
                if choice == HOLD {
                    PrLifecycle::Open
                } else {
                    PrLifecycle::Merged
                },
                "h1",
                vec![],
            ));
            *fake.info.lock().unwrap() = Some(PrInfo {
                branch: "chore/release-v1.0.0".into(),
                merge_commit: Some("deadbeef".into()),
                title: "release".into(),
            });
            // The failed-job case uses the actual release driver: the empty
            // fixture repository cannot provide the release commit.
            w.watch(&repo, URL, 60, 1, &|| false).await;
            let questions = w.questions();
            let q = questions
                .list()
                .into_iter()
                .find(|q| q.status.open())
                .unwrap();
            crate::task_chat::sweep(&queue, &talks, &questions, home);
            crate::chat_control::decide(&talks, home, &chat.id, &q.id, choice).unwrap();
            assert_eq!(
                Outbox::at(home)
                    .get(&q.id)
                    .unwrap()
                    .decision
                    .unwrap()
                    .status,
                Status::Queued
            );
            w.watch(&repo, URL, 60, 2, &|| false).await;
            let st = w.load("o/r#7");
            assert!(st.applied.contains(&q.id));
            if choice == HOLD {
                assert_eq!(st.held_head.as_deref(), Some("h1"));
            } else {
                assert!(st.ignored);
            }
            for now in [3, 4] {
                let restarted = Watcher::new(Box::new(fake.clone()), home.into());
                restarted.watch(&repo, URL, 60, now, &|| false).await;
                crate::task_chat::sweep(&Queue::at(home.join("queue")), &talks, &questions, home);
                assert_eq!(
                    Outbox::at(home)
                        .get(&q.id)
                        .unwrap()
                        .decision
                        .unwrap()
                        .status,
                    Status::Resolved
                );
            }
            assert!(fake.merges.lock().unwrap().is_empty());
            assert!(fake.reruns.lock().unwrap().is_empty());
        }
    }

    fn local_st(asked: Option<&str>, held: Option<&str>) -> WatchState {
        WatchState {
            asked_head: asked.map(str::to_owned),
            held_head: held.map(str::to_owned),
            ..WatchState::default()
        }
    }

    #[test]
    fn local_decisions_never_wait_on_ci_and_bind_approval_to_the_head() {
        use Approved::*;
        let none = local_st(None, None);
        assert_eq!(decide_local("h1", &none, NoQuestion, true), LocalStep::Ask);
        assert_eq!(decide_local("h1", &none, Open, true), LocalStep::Wait);
        let asked = local_st(Some("h1"), None);
        assert_eq!(
            decide_local("h1", &asked, Merge, true),
            LocalStep::Merge("h1".to_owned())
        );
        assert_eq!(
            decide_local("h1", &asked, Hold, true),
            LocalStep::Hold("h1".to_owned())
        );
        // The head moved after the owner answered: ask again, never merge.
        assert_eq!(decide_local("h2", &asked, Merge, true), LocalStep::Ask);
        assert_eq!(decide_local("h2", &asked, Hold, true), LocalStep::Ask);
        // A held head stays quiet until it moves; ignored stays quiet.
        let held = local_st(Some("h1"), Some("h1"));
        assert_eq!(decide_local("h1", &held, NoQuestion, true), LocalStep::Wait);
        assert_eq!(decide_local("h2", &held, NoQuestion, true), LocalStep::Ask);
        let mut ign = local_st(None, None);
        ign.ignored = true;
        assert_eq!(decide_local("h1", &ign, NoQuestion, true), LocalStep::Wait);
    }

    #[test]
    fn without_land_approval_an_unasked_head_merges_but_stops_stay_stopped() {
        use Approved::*;
        let none = local_st(None, None);
        assert_eq!(
            decide_local("h1", &none, NoQuestion, false),
            LocalStep::Merge("h1".to_owned())
        );
        // An open question is respected, a held head and ignored stay quiet.
        assert_eq!(decide_local("h1", &none, Open, false), LocalStep::Wait);
        let held = local_st(Some("h1"), Some("h1"));
        assert_eq!(
            decide_local("h1", &held, NoQuestion, false),
            LocalStep::Wait
        );
        assert_eq!(
            decide_local("h2", &held, NoQuestion, false),
            LocalStep::Merge("h2".to_owned())
        );
        let mut ign = local_st(None, None);
        ign.ignored = true;
        assert_eq!(decide_local("h1", &ign, NoQuestion, false), LocalStep::Wait);
        // The owner's recorded no for this head still holds.
        let asked = local_st(Some("h1"), None);
        assert_eq!(
            decide_local("h1", &asked, Hold, false),
            LocalStep::Hold("h1".to_owned())
        );
    }

    #[tokio::test]
    async fn a_registered_local_pr_still_asks_but_never_merges_while_the_config_is_unreadable() {
        let (dir, fake, w) = rig();
        *fake.config_fails.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Open, "h1", vec![]));
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        let pr = pr_key(URL).unwrap();
        register(dir.path(), &repo, URL, "run1", true);
        // `register` goes through the real forge; make sure the record exists.
        assert!(w.load(&pr).local);
        w.lap(std::slice::from_ref(&repo), 60, 1, &no).await;
        w.lap(std::slice::from_ref(&repo), 60, 2, &no).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        let qs = w.questions().list();
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].choices, vec![land::APPROVE, land::HOLD]);
        // The owner says merge: nothing merges and the answer is not consumed.
        answer(&w, &qs[0].id, land::APPROVE);
        w.lap(std::slice::from_ref(&repo), 60, 3, &no).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        assert_eq!(w.load(&pr).question.as_deref(), Some(qs[0].id.as_str()));
        // The config is readable again: the kept answer merges.
        *fake.config_fails.lock().unwrap() = false;
        *fake.local.lock().unwrap() = true;
        w.lap(std::slice::from_ref(&repo), 60, 4, &no).await;
        assert_eq!(*fake.merges.lock().unwrap(), vec!["h1".to_owned()]);
    }

    #[tokio::test]
    async fn a_local_record_written_before_the_flag_existed_is_still_local() {
        let (_d, fake, w) = rig();
        *fake.config_fails.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Open, "h1", vec![]));
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        let pr = pr_key(URL).unwrap();
        let old = WatchState {
            repo: repo.to_string_lossy().into_owned(),
            url: URL.to_owned(),
            run: Some("run1".to_owned()),
            ..WatchState::default()
        };
        assert!(!old.local);
        w.save(&pr, &old);
        w.lap(std::slice::from_ref(&repo), 60, 1, &no).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        let qs = w.questions().list();
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].choices, vec![land::APPROVE, land::HOLD]);
    }

    #[tokio::test]
    async fn an_unregistered_pr_is_an_actions_release_when_the_config_is_unreadable() {
        let (_d, fake, w) = rig();
        *fake.config_fails.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(red());
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        w.lap(std::slice::from_ref(&repo), 3600, 1000, &no).await;
        assert_eq!(*fake.reruns.lock().unwrap(), vec!["11".to_owned()]);
    }

    #[tokio::test]
    async fn a_merged_local_pr_waits_with_its_record_while_the_config_is_unreadable() {
        let (dir, fake, w) = rig();
        *fake.config_fails.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h1", vec![]));
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        let pr = pr_key(URL).unwrap();
        register(dir.path(), &repo, URL, "run1", true);
        w.lap(std::slice::from_ref(&repo), 60, 1, &no).await;
        assert!(w.state_path(&pr).exists(), "the record is kept");
    }

    #[tokio::test]
    async fn land_approval_off_merges_the_observed_head_without_a_question() {
        let (_d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.approval.lock().unwrap() = Some(false);
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Open, "h1", vec![]));
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        w.lap(std::slice::from_ref(&repo), 60, 1, &no).await;
        assert_eq!(*fake.merges.lock().unwrap(), vec!["h1".to_owned()]);
        assert!(w.questions().list().is_empty(), "no approval question");
    }

    #[tokio::test]
    async fn land_approval_on_or_unreadable_still_asks_and_never_merges() {
        for approval in [Some(true), None] {
            let (_d, fake, w) = rig();
            *fake.local.lock().unwrap() = true;
            *fake.approval.lock().unwrap() = approval;
            *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Open, "h1", vec![]));
            let repo = PathBuf::from("/nowhere");
            let no = || false;
            w.lap(std::slice::from_ref(&repo), 60, 1, &no).await;
            w.lap(std::slice::from_ref(&repo), 60, 2, &no).await;
            assert!(fake.merges.lock().unwrap().is_empty(), "silence is a hold");
            let qs = w.questions().list();
            assert_eq!(qs.len(), 1);
            assert_eq!(qs[0].choices, vec![land::APPROVE, land::HOLD]);
        }
    }

    #[tokio::test]
    async fn land_approval_off_does_not_merge_on_an_unreadable_forge_or_retry_a_refusal() {
        let (_d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.approval.lock().unwrap() = Some(false);
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        // Unreadable forge answer: nothing moves.
        *fake.snap.lock().unwrap() = None;
        w.lap(std::slice::from_ref(&repo), 60, 1, &no).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        // A refused merge holds that head: one attempt, no retry loop.
        *fake.merge_fails.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Open, "h1", vec![]));
        w.lap(std::slice::from_ref(&repo), 60, 2, &no).await;
        w.lap(std::slice::from_ref(&repo), 60, 3, &no).await;
        assert_eq!(fake.merges.lock().unwrap().len(), 1);
        assert!(w.questions().list().is_empty());
        // A moved head is judged afresh.
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Open, "h2", vec![]));
        w.lap(std::slice::from_ref(&repo), 60, 4, &no).await;
        assert_eq!(
            *fake.merges.lock().unwrap(),
            vec!["h1".to_owned(), "h2".to_owned()]
        );
    }

    #[test]
    fn pr_info_is_read_from_gh_json() {
        let i = parse_info(
            r#"{"headRefName":"chore/release-v1.2.3","title":"chore: release v1.2.3","mergeCommit":{"oid":"abc"}}"#,
        )
        .unwrap();
        assert_eq!(i.branch, "chore/release-v1.2.3");
        assert_eq!(i.merge_commit.as_deref(), Some("abc"));
        let open = parse_info(r#"{"headRefName":"b","title":"t","mergeCommit":null}"#).unwrap();
        assert_eq!(open.merge_commit, None);
    }

    #[tokio::test]
    async fn a_local_release_asks_once_without_ci_reruns_or_stall_escalation() {
        let (_d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        // Red checks that would rerun in Actions mode, and a stall clock far
        // past the limit: neither matters here.
        *fake.snap.lock().unwrap() = Some(red());
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        w.lap(std::slice::from_ref(&repo), 60, 1_000_000, &no).await;
        w.lap(std::slice::from_ref(&repo), 60, 2_000_000, &no).await;
        assert!(fake.reruns.lock().unwrap().is_empty());
        let qs = w.questions().list();
        assert_eq!(qs.len(), 1, "one approval question, not one per lap");
        assert_eq!(qs[0].choices, vec![land::APPROVE, land::HOLD]);
        assert!(fake.merges.lock().unwrap().is_empty(), "silence is a hold");
    }

    #[tokio::test]
    async fn historical_local_approval_never_replays_or_becomes_a_hold_effect() {
        let (dir, fake, watcher) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(open(vec![]));
        let repo = PathBuf::from("/nowhere");
        watcher
            .lap(std::slice::from_ref(&repo), 60, 1, &|| false)
            .await;
        let questions = watcher.questions();
        let mut q = questions.list().pop().unwrap();
        q.answer(Answer::Choice(land::APPROVE.into())).unwrap();
        q.answer_delivered = true;
        questions.put(&mut q).unwrap();
        let source = std::fs::read(questions.path_of(&q.id)).unwrap();
        let migration = dir.path().join("notifications/task-chat-migration-v1");
        std::fs::create_dir_all(&migration).unwrap();
        std::fs::write(
            migration.join("state.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema": 1, "sources": [q.id], "pending": [q.id]
            }))
            .unwrap(),
        )
        .unwrap();
        let outbox = crate::task_inquiry::Outbox::at(dir.path());
        for phase in 0..3 {
            if phase == 1 {
                crate::task_chat::sweep(
                    &crate::queue::Queue::at(dir.path().join("queue")),
                    &crate::talk::Talks::at(dir.path().join("talks")),
                    &questions,
                    dir.path(),
                );
            } else if phase == 2 {
                // Even completed native history must not become an abandoned
                // source that triggers a legacy hold/default branch.
                outbox
                    .update_decision(&q.id, |d| d.applied("existing exact effect receipt"))
                    .unwrap();
            }
            let restarted = Watcher::new(Box::new(fake.clone()), dir.path().to_owned());
            restarted
                .lap(std::slice::from_ref(&repo), 60, 2 + phase, &|| false)
                .await;
            let state = restarted.load("o/r#7");
            assert_eq!(state.question.as_deref(), Some(q.id.as_str()));
            assert!(state.held_head.is_none());
            assert!(state.applied.is_empty());
            assert!(fake.merges.lock().unwrap().is_empty());
            assert!(fake.reruns.lock().unwrap().is_empty());
            assert_eq!(std::fs::read(questions.path_of(&q.id)).unwrap(), source);
        }
    }

    #[tokio::test]
    async fn legacy_settlement_is_fenced_through_the_external_merge() {
        for settle_first in [false, true] {
            let (dir, fake, w) = rig();
            *fake.local.lock().unwrap() = true;
            *fake.snap.lock().unwrap() = Some(open(vec![]));
            let repo = PathBuf::from("/nowhere");
            w.lap(std::slice::from_ref(&repo), 60, 1, &|| false).await;
            let q = w.questions().list().pop().unwrap();
            answer(&w, &q.id, land::APPROVE);
            let outbox = crate::task_inquiry::Outbox::at(dir.path());
            let task = crate::queue::Task::new(
                "release".into(),
                "release".into(),
                repo.clone(),
                crate::queue::Source::Human,
            );
            let mut inquiry = outbox
                .file(&task, None, "release-watch".into(), "Merge release", "")
                .unwrap();
            inquiry.id = q.id.clone();
            inquiry.task.clear();
            inquiry
                .decision
                .as_mut()
                .unwrap()
                .accept("decision: merge")
                .unwrap();
            outbox.enqueue(inquiry).unwrap();
            if settle_first {
                outbox
                    .settle(&q.id, "chat", "Owner confirmed no effect remains", None)
                    .unwrap();
            }
            fake.merge_paused
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let no = || false;
            let lap = w.lap(std::slice::from_ref(&repo), 60, 2, &no);
            tokio::pin!(lap);
            if !settle_first {
                tokio::select! {
                    () = fake.merge_entered.notified() => {}
                    () = &mut lap => panic!("merge did not reach the held external call"),
                    () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("merge did not start"),
                }
                assert!(
                    outbox
                        .settle(&q.id, "chat", "Cannot settle an executing merge", None)
                        .is_err()
                );
                assert_eq!(
                    outbox.get(&q.id).unwrap().decision.unwrap().status,
                    crate::task_decision::Status::Queued
                );
                fake.merge_release.notify_one();
            }
            lap.await;
            assert_eq!(
                fake.merges.lock().unwrap().len(),
                usize::from(!settle_first)
            );
            // After the consumer returns, explicit settlement is supported.
            outbox
                .settle(&q.id, "chat", "Owner inspected the outcome", None)
                .unwrap();
            w.lap(std::slice::from_ref(&repo), 60, 3, &no).await;
            assert_eq!(
                fake.merges.lock().unwrap().len(),
                usize::from(!settle_first)
            );
        }
    }

    #[tokio::test]
    async fn a_merge_failure_pages_after_the_approval_notice_was_delivered() {
        let (dir, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(open(vec![]));
        let repo = PathBuf::from("/nowhere");
        w.lap(std::slice::from_ref(&repo), 60, 1, &|| false).await;
        let store = Notices::at(dir.path().join("notifications"));
        let approval = store.list().pop().unwrap();
        assert_eq!(approval.cause.as_deref(), Some("approval:h1"));
        // A chat receipt leaves the outbox read; the same key must relight
        // when the approved merge itself fails, despite identical severity.
        store.mark_read(&approval.id).unwrap();
        let question = w.questions().list().pop().unwrap();
        answer(&w, &question.id, land::APPROVE);
        *fake.merge_fails.lock().unwrap() = true;
        w.lap(std::slice::from_ref(&repo), 60, 2, &|| false).await;
        let failure = store.get(&approval.id).unwrap();
        assert!(failure.unread());
        assert_eq!(failure.generation, approval.generation + 1);
        assert_eq!(failure.cause.as_deref(), Some("merge-failed:h1"));
        assert!(failure.message.contains("could not be merged"));
        store.mark_read(&failure.id).unwrap();
        let restarted = Watcher::new(Box::new(fake.clone()), dir.path().to_path_buf());
        restarted
            .lap(std::slice::from_ref(&repo), 60, 3, &|| false)
            .await;
        assert_eq!(fake.merges.lock().unwrap().len(), 1);
        assert!(!store.get(&approval.id).unwrap().unread());
        assert_eq!(
            store.get(&approval.id).unwrap().generation,
            failure.generation
        );
    }

    #[tokio::test]
    async fn merge_is_pinned_to_the_approved_head_and_a_moved_head_asks_again() {
        let (_d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(open(vec![]));
        let repo = PathBuf::from("/nowhere");
        let no = || false;
        w.lap(std::slice::from_ref(&repo), 60, 1, &no).await;
        let original = &w.questions().list()[0];
        assert_eq!(original.merge_target.as_ref().unwrap().head, "h1");
        let id = original.id.clone();
        w.questions()
            .update(&id, |q| {
                q.merge_target = None;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            w.questions()
                .get(&id)
                .unwrap()
                .merge_target
                .as_ref()
                .unwrap()
                .head,
            "h1",
            "legacy binding comes from the matching persisted watch record"
        );
        // The head moves before the owner answers.
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Open, "h2", vec![]));
        answer(&w, &id, land::APPROVE);
        w.lap(std::slice::from_ref(&repo), 60, 2, &no).await;
        assert!(fake.merges.lock().unwrap().is_empty());
        assert_eq!(w.questions().list().len(), 2, "asked again about h2");
        // Answering the new question merges exactly h2.
        let id2 = w
            .questions()
            .list()
            .into_iter()
            .find(|q| q.status.open())
            .unwrap()
            .id;
        answer(&w, &id2, land::APPROVE);
        w.lap(std::slice::from_ref(&repo), 60, 3, &no).await;
        assert_eq!(*fake.merges.lock().unwrap(), vec!["h2".to_owned()]);
    }

    #[tokio::test]
    async fn a_failed_release_holds_with_one_notice_and_one_question_and_never_retries() {
        let (d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h1", vec![]));
        *fake.info.lock().unwrap() = Some(PrInfo {
            branch: "chore/release-v1.0.0".to_owned(),
            merge_commit: Some("deadbeef".to_owned()),
            title: "chore: release v1.0.0".to_owned(),
        });
        // The checkout is not a repository, so the release cannot start.
        let repo = d.path().join("nowhere");
        let no = || false;
        w.lap(std::slice::from_ref(&repo), 60, 1, &no).await;
        let st = w.load("o/r#7");
        let job = st.job.expect("the job is recorded");
        assert!(job.failed.is_some() && !job.tag_done && !job.finished);
        let qs = w.questions().list();
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].choices, vec![RETRY, LEAVE_IT]);
        // Later laps change nothing: no retry, no second question.
        w.lap(std::slice::from_ref(&repo), 60, 2, &no).await;
        assert_eq!(w.questions().list().len(), 1);
        let ns = Notices::at(d.path().join("notifications")).list();
        assert_eq!(ns.len(), 1);
        assert_eq!(
            ns[0].link,
            Some(Link::Url {
                url: URL.to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn an_escalated_pull_request_records_the_title_version_as_acceptable() {
        let (d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h1", vec![]));
        *fake.info.lock().unwrap() = Some(PrInfo {
            branch: "chore/release-v0.1.4".to_owned(),
            merge_commit: Some("deadbeef".to_owned()),
            title: "chore: release v0.2.0 (minor bump)".to_owned(),
        });
        let repo = d.path().join("nowhere");
        w.lap(std::slice::from_ref(&repo), 60, 1, &(|| false)).await;
        let job = w.load("o/r#7").job.expect("the job is recorded");
        assert_eq!(job.version, "0.1.4");
        assert_eq!(job.accepted, vec!["0.2.0".to_owned()]);
    }

    #[tokio::test]
    async fn a_failed_release_holds_the_task_whose_run_opened_the_pr() {
        let (d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h1", vec![]));
        *fake.info.lock().unwrap() = Some(PrInfo {
            branch: "chore/release-v1.0.0".to_owned(),
            merge_commit: Some("deadbeef".to_owned()),
            title: "t".to_owned(),
        });
        let repo = d.path().join("nowhere");
        let q = crate::queue::Queue::at(d.path().join("queue"));
        let mut t = crate::queue::Task::new(
            "t".to_owned(),
            "i".to_owned(),
            repo.clone(),
            crate::queue::Source::Human,
        );
        t.runs.push("run1".to_owned());
        t.status = crate::queue::TaskStatus::Done;
        q.put(&mut t).unwrap();
        register(d.path(), &repo, URL, "run1", true);
        w.lap(std::slice::from_ref(&repo), 60, 1, &(|| false)).await;
        let held = q.get(&t.id).unwrap();
        assert_eq!(held.status, crate::queue::TaskStatus::Held);
        assert!(
            held.hold_reason
                .unwrap_or_default()
                .contains("release v1.0.0")
        );
    }

    #[tokio::test]
    async fn unhold_gives_the_task_back_only_when_the_hold_is_ours() {
        let (d, _fake, w) = rig();
        let q = crate::queue::Queue::at(d.path().join("queue"));
        let mut t = crate::queue::Task::new(
            "t".to_owned(),
            "i".to_owned(),
            PathBuf::from("/r"),
            crate::queue::Source::Human,
        );
        t.runs.push("run1".to_owned());
        t.status = crate::queue::TaskStatus::Done;
        q.put(&mut t).unwrap();
        let mut st = WatchState {
            run: Some("run1".to_owned()),
            ..WatchState::default()
        };
        w.hold_task(&mut st, "failed");
        assert_eq!(q.get(&t.id).unwrap().status, crate::queue::TaskStatus::Held);
        // A restart reconciling again does not hold twice.
        w.hold_task(&mut st, "failed again");
        assert!(w.unhold_task(&mut st));
        let restored = q.get(&t.id).unwrap();
        assert_eq!(restored.status, crate::queue::TaskStatus::Done);
        let completion = restored.completion_history.last().unwrap();
        assert_eq!(
            completion.actor,
            crate::queue::CompletionActor::DaemonSettle
        );
        assert_eq!(completion.prior_status, crate::queue::TaskStatus::Held);
        assert!(
            completion
                .reason
                .as_deref()
                .unwrap()
                .contains("Release completed")
        );
        assert!(st.held_task.is_none());

        // The owner re-held it by hand with their own reason: left alone.
        let mut h = q.get(&t.id).unwrap();
        st.held_task = Some(h.id.clone());
        h.hold_manual(Some("mine".to_owned()));
        q.put(&mut h).unwrap();
        assert!(w.unhold_task(&mut st));
        assert_eq!(q.get(&t.id).unwrap().status, crate::queue::TaskStatus::Held);
        assert_eq!(q.get(&t.id).unwrap().completion_history.len(), 1);
    }

    #[tokio::test]
    async fn a_restart_after_the_failure_was_saved_still_holds_the_task() {
        let (d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h1", vec![]));
        let repo = d.path().join("nowhere");
        let q = crate::queue::Queue::at(d.path().join("queue"));
        let mut t = crate::queue::Task::new(
            "t".to_owned(),
            "i".to_owned(),
            repo.clone(),
            crate::queue::Source::Human,
        );
        t.runs.push("run1".to_owned());
        t.status = crate::queue::TaskStatus::Done;
        q.put(&mut t).unwrap();
        // The state a crash leaves: failure persisted, task never held.
        let mut job = Job::new("1.0.0", URL, "deadbeef");
        job.failed = Some("command 1 exited 3".to_owned());
        let st = WatchState {
            repo: repo.to_string_lossy().into_owned(),
            url: URL.to_owned(),
            run: Some("run1".to_owned()),
            job: Some(job),
            ..WatchState::default()
        };
        w.save("o/r#7", &st);
        w.lap(std::slice::from_ref(&repo), 60, 1, &(|| false)).await;
        assert_eq!(q.get(&t.id).unwrap().status, crate::queue::TaskStatus::Held);
    }

    #[tokio::test]
    async fn a_restart_after_the_job_finished_still_gives_the_task_back() {
        let (d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h1", vec![]));
        let repo = d.path().join("nowhere");
        let q = crate::queue::Queue::at(d.path().join("queue"));
        let mut t = crate::queue::Task::new(
            "t".to_owned(),
            "i".to_owned(),
            repo.clone(),
            crate::queue::Source::Human,
        );
        t.runs.push("run1".to_owned());
        t.hold_machine(Some(format!("{HOLD_PREFIX}release v1.0.0 failed")));
        q.put(&mut t).unwrap();
        // The state a crash leaves: finished saved, task never given back.
        let mut job = Job::new("1.0.0", URL, "deadbeef");
        job.finished = true;
        let st = WatchState {
            repo: repo.to_string_lossy().into_owned(),
            url: URL.to_owned(),
            run: Some("run1".to_owned()),
            job: Some(job),
            held_task: Some(t.id.clone()),
            ..WatchState::default()
        };
        w.save("o/r#7", &st);
        w.lap(std::slice::from_ref(&repo), 60, 1, &(|| false)).await;
        assert_eq!(q.get(&t.id).unwrap().status, crate::queue::TaskStatus::Done);
        assert!(!w.state_path("o/r#7").exists());
    }

    #[tokio::test]
    async fn a_pull_request_registered_at_open_is_picked_up_even_if_unlisted() {
        let (d, _fake, w) = rig();
        register(d.path(), Path::new("/r"), URL, "run1", true);
        let st = w.load("o/r#7");
        assert_eq!(st.url, URL);
        assert_eq!(st.repo, "/r");
        // Never overwrites a live record.
        let mut live = st.clone();
        live.head = "keep".to_owned();
        w.save("o/r#7", &live);
        register(d.path(), Path::new("/r"), URL, "run1", true);
        assert_eq!(w.load("o/r#7").head, "keep");
    }

    #[tokio::test]
    async fn a_finished_release_is_kept_on_the_run_and_a_missing_run_still_completes() {
        let (d, fake, w) = rig();
        *fake.local.lock().unwrap() = true;
        *fake.snap.lock().unwrap() = Some(snap(PrLifecycle::Merged, "h1", vec![]));
        let repo = d.path().join("nowhere");
        let mut run = RunState::new(
            repo.clone(),
            "main".to_owned(),
            "0123456789abcdef".to_owned(),
            "t".to_owned(),
            crate::config::Config::default(),
        );
        run.id = "run1".to_owned();
        run.save_under(d.path()).unwrap();
        let mut job = Job::new("1.0.0", URL, "deadbeef");
        job.finished = true;
        job.log.push(release_local::StepLog {
            name: "cmd".to_owned(),
            code: Some(0),
            tail: "ok".to_owned(),
            output: None,
        });
        let mk = |run: &str| WatchState {
            repo: repo.to_string_lossy().into_owned(),
            url: URL.to_owned(),
            run: Some(run.to_owned()),
            job: Some(job.clone()),
            ..WatchState::default()
        };
        w.save("o/r#7", &mk("run1"));
        w.lap(std::slice::from_ref(&repo), 60, 1, &(|| false)).await;
        assert!(!w.state_path("o/r#7").exists());
        let kept = RunState::load_under("run1", d.path()).unwrap();
        assert_eq!(kept.release_bump.unwrap().release, Some(job.clone()));

        // A run that is gone must not keep the watcher record forever.
        w.save("o/r#7", &mk("gone"));
        w.lap(std::slice::from_ref(&repo), 60, 1, &(|| false)).await;
        assert!(!w.state_path("o/r#7").exists());
    }

    #[tokio::test]
    async fn raise_released_attaches_url_link() {
        let (d, _fake, w) = rig();
        let job = Job::new("1.0.0", URL, "deadbeef");
        w.raise_released("o/r#7", URL, &job);
        let ns = Notices::at(d.path().join("notifications")).list();
        assert_eq!(ns.len(), 1);
        assert_eq!(ns[0].key, "release-done:o/r#7");
        assert_eq!(
            ns[0].link,
            Some(Link::Url {
                url: URL.to_owned(),
            })
        );
    }
}
