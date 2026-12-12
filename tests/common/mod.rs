//! Shared fixture for the end-to-end graph tests.
//!
//! The mock agent is a POSIX shell script driven by `kind = "command"`. It
//! dispatches on the prompt magi wrote for it (`MAGI_PROMPT_FILE`), which means
//! the tests exercise the *real* prompts: if a node's wording changes so much
//! that the phrase a reviewer keys on disappears, these tests notice.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use magi::config::{
    AgentKind, AgentSpec, Blind, Config, Disk, Graph, Merge, MergeMode, MergeStyle, Roles, Update,
    UpdateMode, Verify,
};

mod cli;
use cli::{SEAT_ENV, WORKER_ENV};
#[allow(unused_imports)]
pub use cli::{magi_cli, magi_cli_env, magi_cli_environment};
pub mod progress;
pub mod seat_block;
#[allow(unused_imports)]
pub use seat_block::SeatBlock;

/// `set_home` is a process-wide global, so scenes that share one test binary
/// (multiple runs, includes a `--resume`) must not run concurrently or they
/// will clobber each other's run directory. Take one of these for the life of
/// the test to serialize them. Async-aware because the guard is held across
/// the `execute` awaits.
static HOME_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Proof of having called [`home_lock`], for the life of the test.
///
/// Every `fixture*` constructor below demands one by reference. That is not
/// decoration: a fixture that could be built without it is exactly how a test
/// forgets to serialize against `run::set_home`'s process-wide `OnceLock` and
/// silently steals the shared home out from under whatever else the suite is
/// running — the mistake reads clean in isolation and only shows up as some
/// *other* test's failure once the binary runs its tests together. Making the
/// guard a parameter turns "forgot to lock" into a compile error instead of a
/// flake somebody else has to chase down.
pub type HomeGuard = tokio::sync::MutexGuard<'static, ()>;

/// Hold for the duration of a test that touches a magi run.
pub async fn home_lock() -> HomeGuard {
    HOME_LOCK.lock().await
}

/// Set in the child a test re-executes itself as (see [`isolated`]).
const CHILD_ENV: &str = "MAGI_E2E_CHILD";

/// Counting semaphore bounding how many isolated children run at once.
static SLOTS: LazyLock<(std::sync::Mutex<usize>, std::sync::Condvar)> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    (
        std::sync::Mutex::new((cpus / 2).clamp(2, 4)),
        std::sync::Condvar::new(),
    )
});

/// Run one end-to-end test in a process of its own.
///
/// These tests each mint runs under `run::set_home`'s process-wide `OnceLock`,
/// so inside one process they can only take turns (`home_lock`), and the
/// binaries themselves run one after another: the suite was a single queue of
/// tens of subprocess-heavy scenes. Handed to libtest as an ordinary `#[test]`,
/// the parent instead re-executes this same binary filtered to exactly this
/// test, with `MAGI_E2E_CHILD` set. The child is the only place the body runs,
/// on a runtime like `#[tokio::test]`'s; the parent's threads therefore run
/// many children at once, each with a home of its own. Nothing about what a
/// test asserts changes — only where it runs.
///
/// The parent insists the child reported `1 passed`: a name that drifts from
/// what libtest filters on would otherwise run zero tests and pass. Concurrency
/// is capped (half the CPUs, at most four, matching nextest's e2e group)
/// so subprocess contention cannot grow unchecked on larger machines.
///
/// Under `cargo nextest` (`NEXTEST_EXECUTION_MODE=process-per-test`) the body
/// runs directly: the process is already the test's own, and the cap lives in
/// `.config/nextest.toml` as a test group.
pub fn isolated<F, Fut>(name: &str, body: F)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // Under `cargo nextest` every test already owns a process (and so its own
    // `set_home` OnceLock), so re-executing would only pay start-up twice.
    // Only the exact mode nextest documents counts; anything else re-executes.
    let own_process = std::env::var_os(CHILD_ENV).is_some()
        || std::env::var("NEXTEST_EXECUTION_MODE").is_ok_and(|m| m == "process-per-test");
    if own_process {
        if std::env::var_os(CHILD_ENV).is_none() {
            // Under nextest nobody set the empty machine layer for us (the
            // re-executed child gets it from its parent). The process holds
            // exactly this one test and no runtime exists yet, so nothing else
            // reads the environment concurrently.
            // SAFETY: single test per process, set before any runtime or task.
            unsafe {
                std::env::set_var(magi::config::Config::CONFIG_DIR_ENV, "");
                for key in SEAT_ENV.into_iter().chain(WORKER_ENV) {
                    std::env::remove_var(key);
                }
                std::env::set_var("MAGI_WORKER_EXE", cli::magi_executable());
                std::env::set_var(magi::build_id::EXPECT_ENV, magi::build_id::BUILD_ID);
            };
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
            .block_on(Box::pin(body()));
        return;
    }
    let (lock, cv) = &*SLOTS;
    let mut free = lock.lock().unwrap();
    while *free == 0 {
        free = cv.wait(free).unwrap();
    }
    *free -= 1;
    drop(free);
    let mut command = std::process::Command::new(std::env::current_exe().expect("current_exe"));
    for key in WORKER_ENV.into_iter().chain(cli::CONTROL_ENV) {
        command.env_remove(key);
    }
    let out = command
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .env_remove("MAGI_RUN")
        .env_remove("MAGI_NODE")
        .env_remove("MAGI_SEAT")
        // Named and empty: no machine layer. `Config::discover` in an
        // integration binary links the non-test library, so the operator's own
        // `config.toml` would otherwise merge with a fixture's `magi.toml` and
        // trip the "array declared in two layers" refusal on that machine only.
        .env(magi::config::Config::CONFIG_DIR_ENV, "")
        .env("MAGI_WORKER_EXE", cli::magi_executable())
        .env(magi::build_id::EXPECT_ENV, magi::build_id::BUILD_ID)
        .output();
    *lock.lock().unwrap() += 1;
    cv.notify_one();
    let out = out.expect("spawn the test child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "isolated test `{name}` did not pass ({})\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        out.status
    );
}

/// Declares `async fn name() { .. }` as a `#[test]` that runs through
/// [`isolated`]. The body is written exactly as a `#[tokio::test]` body was.
#[allow(unused_macros)]
macro_rules! e2e {
    ($(#[$m:meta])* async fn $name:ident() $body:block) => {
        $(#[$m])*
        #[test]
        fn $name() {
            // libtest omits the crate name but includes nested module names.
            let qualified = concat!(module_path!(), "::", stringify!($name));
            let (_, name) = qualified.split_once("::").expect("crate and test name");
            $crate::common::isolated(name, || async $body)
        }
    };
}
#[allow(unused_imports)]
pub(crate) use e2e;

/// Judge behaviour for a scenario.
pub enum Judges {
    /// Every judge ranks `A` first: no deliberation.
    Unanimous,
    /// Judges rank `A`, `B`, `C` first respectively, then all vote `B`.
    Split,
}

/// A temporary repository plus a mock agent.
pub struct Fixture {
    /// Keeps the temp tree alive.
    pub tmp: tempfile::TempDir,
    /// The repository magi operates on.
    pub repo: PathBuf,
    /// Config with a three-agent roster of mocks.
    pub config: Config,
    /// Held for as long as the fixture is: a reference would let the guard
    /// backing it drop at the end of the constructor call instead of the end
    /// of the test, which is exactly early enough to let two fixtures in the
    /// same test binary race `run::set_home` again.
    _home: HomeGuard,
}

impl Fixture {
    pub fn clone_repo(&self, name: &str) -> PathBuf {
        run_git(self.tmp.path(), &["clone", "fixture-origin.git", name]);
        let repo = self.tmp.path().join(name);
        configure_git_identity(&repo);
        repo
    }
}

const MOCK: &str = r##"#!/bin/sh
# Mock agent. Dispatches on the prompt magi generated for this seat.
set -e
p="$MAGI_PROMPT_FILE"
# dirname also understands native Windows separators and bare filenames.
# Compute it once rather than spawning it for every log entry.
artifacts=$(dirname "$p")
seat="$MAGI_SEAT"

# One read of the prompt, matched with shell builtins: each `grep -q` below was
# a process spawn, and on Windows a spawn is the expensive part of a mock call.
prompt=$(cat "$p")
has() { case "$prompt" in *"$1"*) return 0 ;; esac; return 1; }

# Attribution trail. `magi task add` turns MAGI_RUN / MAGI_NODE into a task's
# source, so a run whose agents never receive them would silently attribute
# agent-filed work to a passing human. Recording them here is what lets a test
# assert the plumbing from inside a real graph run.
printf '%s %s %s\n' "$MAGI_RUN" "$MAGI_NODE" "$seat" \
  >> "$artifacts/attribution.log"

# Context trail: which of the pieces a seat with no session of its own needs
# this prompt carried. A seat resumed on its own conversation gets a short
# prompt with none of them; a seat handed to another agent must get all.
ctx=""
if has "# Candidates"; then ctx="$ctx cands"; fi
if has "# The task the candidates were given"; then ctx="$ctx task"; fi
if has "Your own earlier ranking"; then ctx="$ctx own"; fi
if has "(re-sent in full)"; then ctx="$ctx resent"; fi
if has "# Patch under review"; then ctx="$ctx patch"; fi
if has "What was argued before this vote"; then ctx="$ctx argued"; fi
if has "# The panel's votes and findings"; then ctx="$ctx panel"; fi
printf '%s %s%s\n' "$MAGI_NODE" "$seat" "$ctx" >> "$artifacts/prompts.log"

# Notification turns and chat titles operate in the original repository, not
# an implementation worktree. Never fall through to the committing mock.
case "$MAGI_NODE" in
  chat)
    printf 'Recorded the task update.\n'
    exit 0
    ;;
  talk-title)
    printf '{"title":"Task update"}\n'
    exit 0
    ;;
esac

# Failure knobs below fire only when this is satisfied: `MOCK_ONLY_NODE` names
# the node, `MOCK_ONLY_HAS` a phrase the prompt must carry. Unset means always.
only() {
  if [ -n "$MOCK_ONLY_NODE" ] && [ "$MAGI_NODE" != "$MOCK_ONLY_NODE" ]; then return 1; fi
  if [ -n "$MOCK_ONLY_HAS" ] && ! has "$MOCK_ONLY_HAS"; then return 1; fi
  return 0
}

if [ "$MAGI_NODE" = "conduct" ] && [ -n "$MOCK_CONDUCT_NOOP" ]; then
  printf '{"decisions":[]}\n'
  exit 0
fi

# The conductor (`conduct::NODE`). With `MOCK_CONDUCT_LOG` set it records that
# it was consulted and answers the worst case: hold every task id it was shown.
# A test that must keep the conductor away from a task asserts on the log.
if [ "$MAGI_NODE" = "conduct" ] && [ -n "$MOCK_CONDUCT_LOG" ]; then
  echo "$seat" >> "$MOCK_CONDUCT_LOG"
  ids=$(printf '%s' "$prompt" | grep -o '[0-9]\{8\}-[0-9]\{6\}-[0-9a-f]\{4\}' | sort -u || true)
  out=""; sep=""
  for id in $ids; do
    out="$out$sep{\"id\":\"$id\",\"recovery\":\"hold\",\"reason\":\"mock conductor holds\"}"
    sep=","
  done
  printf '{"decisions":[%s]}\n' "$out"
  exit 0
fi

# The land fix round (`land::fix_round`): the fixer commits for itself and
# neither pushes nor leaves anything for `rescue_commit`, which is what a real
# fixer does. Prompt phrasing matches `land::fix_prompt`'s opening line.
if has "Your patch is open as a pull request and it is not landing"; then
  echo "land fix $$" >> landfix.txt
  git add -A >/dev/null 2>&1
  git commit -q -m "fix the failing check" >/dev/null 2>&1
  printf '{"addressed":[],"rejected":[],"notes":"committed landfix.txt"}\n'
  exit 0
fi

# Owner-approved merge repair leaves metadata to the launcher.
if has "Resolve the owner-authorized retained base merge conflict"; then
  echo "$seat" >> "$artifacts/base-conflict.log"
  has "Keep both notes" || has "Choose 7200 and preserve history" || exit 9
  if [ -n "$MOCK_BASE_CONFLICT_NOOP" ]; then exit 0; fi
  if has "Keep both notes"; then
    { git show :2:note.txt; git show :3:note.txt; } > note.txt
  else
    printf 'timeout = 7200\n' > README.md
  fi
  if [ -n "$MOCK_BASE_CONFLICT_STRAY" ]; then echo unauthorized > stray.txt; fi
  printf '{"addressed":[],"rejected":[],"notes":"resolved approved timeout"}\n'
  exit 0
fi

# A rebase stopped on a conflict (`prompt::rebase_conflict`; its heading
# phrase is what this greps for). The fixer resolves by keeping both sides of
# every unmerged file, stages them and continues the rebase, repeating while
# git stops again. `MOCK_REBASE_FIX_NOOP` leaves the conflict standing, for a
# fixer that cannot help; `MOCK_REBASE_FIX_ABORT` runs `git rebase --abort`,
# which leaves a tidy tree with no base in it. `MOCK_REBASE_FIX_SKIP_ONE` runs
# `git rebase --skip` once, on the first stop only, then resolves as usual. Both count their calls in
# `rebase-fix.log` in the run's artifacts directory.
if has "Your rebase stopped on a conflict"; then
  echo "$seat" >> "$artifacts/rebase-fix.log"
  if [ -n "$MOCK_REBASE_AUTH" ]; then
    printf '%s\n' '{"is_error":true,"terminal_reason":"api_error","result":"Failed to authenticate: OAuth session expired and could not be refreshed"}'
    exit 1
  fi
  if [ -n "$MOCK_REBASE_FIX_NOOP" ]; then
    printf '{"addressed":[],"rejected":[],"notes":"changed nothing"}\n'
    exit 0
  fi
  if [ -n "$MOCK_REBASE_FIX_ABORT" ]; then
    git rebase --abort >/dev/null 2>&1 || true
    printf '{"addressed":[],"rejected":[],"notes":"aborted"}\n'
    exit 0
  fi
  if [ -n "$MOCK_REBASE_FIX_SKIP_ONE" ] && [ ! -f "$artifacts/skipped-once" ]; then
    : > "$artifacts/skipped-once"
    GIT_EDITOR=true git rebase --skip >/dev/null 2>&1 || true
  fi
  if [ -n "$MOCK_REBASE_FIX_SKIP" ]; then
    n=0
    while [ "$n" -lt 5 ] && [ -d "$(git rev-parse --git-path rebase-merge)" ]; do
      git rebase --skip >/dev/null 2>&1 || true
      n=$((n + 1))
    done
    printf '{"addressed":[],"rejected":[],"notes":"skipped"}\n'
    exit 0
  fi
  n=0
  while [ "$n" -lt 5 ]; do
    files=$(git diff --name-only --diff-filter=U)
    [ -z "$files" ] && break
    for f in $files; do
      { git show ":2:$f"; git show ":3:$f"; } > "$f.merged"
      mv "$f.merged" "$f"
      git add "$f" >/dev/null 2>&1
    done
    GIT_EDITOR=true git rebase --continue >/dev/null 2>&1 || true
    n=$((n + 1))
  done
  printf '{"addressed":[],"rejected":[],"notes":"kept both sides"}\n'
  exit 0
fi

# A conductor question's deputy (`prompt::deputy`). Records each turn, and
# whether it came back to its own earlier conversation. It answers the owner's
# unread word in prose rather than through `magi ask --thread`, so the runner
# has to keep the reply on the record itself.
if has "You are the conductor's deputy"; then
  if has "Do not run any command now"; then
    echo "$seat" >> handover.log
    printf 'ready\n'
    exit 0
  fi
  # A merge approval's deputy acting on a mixed reply: the test writes what a
  # careful reader would run (`magi task add --hold ...`, `magi ask --settle
  # ...`) to deputy-actions.sh, with the real CLI, and this runs it.
  if { has "approval to merge a pull request" || has "Maintenance"; } && [ -f deputy-actions.sh ]; then
    qid=$(printf '%s\n' "$prompt" | sed -n 's/^## The question (\(.*\))$/\1/p' | head -1)
    . ./deputy-actions.sh
  fi
  if has "resuming your own earlier conversation"; then
    echo "$seat resumed" >> deputy.log
  else
    echo "$seat started" >> deputy.log
  fi
  if has "nobody has answered yet"; then
    printf 'mock deputy reply from %s\n' "$seat"
  else
    printf 'mock deputy standing by as %s\n' "$seat"
  fi
  exit 0
fi

# The daemon waiter resuming a seat whose `magi ask` is gone
# (`prompt::question_resumed`). Records that the seat was resumed, and answers
# in prose - not through `magi ask --thread` - so the waiter has to keep the
# reply on the record itself.
if has "The owner has replied to the question you asked"; then
  echo "$seat" >> resumes.log
  printf 'mock reply from %s\n' "$seat"
  exit 0
fi

# Handshake simulation for "is a call genuinely in flight when a park is
# requested": a matching implement seat writes a `started-<seat>` marker,
# proof the caller can wait on that this process has actually begun, then
# blocks until a `release-<seat>` marker appears before falling through to
# the ordinary implementation branch below. `MOCK_BLOCK_NODE` names another
# node (say `judge`) to block instead of `implement`.
#
# A polling loop in this shell, never `exec sleep`: on Windows (MSYS) `exec`
# spawns a child, so killing the shell leaves the sleeper alive and holding
# the inherited stdout. Here the shell is the only long-lived process; once it
# is killed an orphan lives at most one 0.01s sleep. Never cap the poll count
# and fall through silently: a missing release must surface as a failure (via
# `abandon-<seat>` when `SeatBlock` drops, or the node timeout), never as a
# passing call.
if [ -n "$MOCK_BLOCK_SEAT" ] && [ "$MAGI_NODE" = "${MOCK_BLOCK_NODE:-implement}" ] && { case ",$MOCK_BLOCK_SEAT," in *",$seat,"*) true ;; *) false ;; esac; }; then
  : > "$MOCK_BLOCK_DIR/started-$seat" || exit 1
  while [ ! -f "$MOCK_BLOCK_DIR/release-$seat" ]; do
    if [ -f "$MOCK_BLOCK_DIR/abandon-$seat" ]; then
      echo "mock: block on $seat abandoned without release" >&2
      exit 1
    fi
    sleep 0.01 || exit 1
  done
fi

# Ordinary-failure / hang simulation, scoped by the agent's own env so one
# roster entry can fail a seat that the next one answers. `MOCK_FAIL_SEAT`
# exits non-zero with nothing usable on every prompt for that seat;
# `MOCK_HANG_SEAT` outlives its agent turn cap, so
# the CLI is killed and the turn reads as timed out.
if [ -n "$MOCK_FAIL_SEAT" ] && { case ",$MOCK_FAIL_SEAT," in *",$seat,"*) true ;; *) false ;; esac; } && only; then
  echo "mock failure" >&2
  exit 1
fi
if [ -n "$MOCK_HANG_SEAT" ] && { case ",$MOCK_HANG_SEAT," in *",$seat,"*) true ;; *) false ;; esac; } && only; then
  # Prove the real process reached the hang before its deadline. Sleep's
  # handles are detached: killing the MSYS shell must not leave a child
  # holding stdout. Any orphan lives at most one second, with one spawn per
  # second rather than ten. The 600-iteration safety cap is far above
  # HANG_TURN_SECS, but prevents an endless hang if killing the shell fails.
  printf '%s %s %s\n' "$MAGI_NODE" "$seat" "$MOCK_AGENT_ID" >> "$artifacts/hangs.log"
  hang=0
  while [ "$hang" -lt 600 ]; do
    sleep 1 </dev/null >/dev/null 2>&1
    hang=$((hang + 1))
  done
  exit 1
fi

# Rate-limit simulation: a matching seat reports the same error shape a real
# claude prints on quota exhaustion, and exits non-zero. The graph must read
# this as "rate limited" — not a normal failure, not retried.
#
# Deliberately NOT gated on which prompt arrived. A quota is a property of the
# account, not of the question: an exhausted seat answers every prompt the same
# way, including a retry nudge. Gating it on the judging prompt let the nudge
# fall through to the implementation branch below, so a seat that had just been
# rate limited answered a retry with a SUMMARY block claiming it created
# note.txt — which looks like success, and hid the very retry this forbids.
# Authentication outages use the same node/seat filters as quota, but need
# explicit operator recovery rather than a timed reset.
if [ -n "$MOCK_AUTH_SEAT" ] && { case ",$MOCK_AUTH_SEAT," in *",$seat,"*) true ;; *) false ;; esac; } && only; then
  printf '%s\n' '{"is_error":true,"terminal_reason":"api_error","result":"Failed to authenticate: OAuth session expired and could not be refreshed"}'
  exit 1
fi

if [ -n "$MOCK_QUOTA_SEAT" ] && { case ",$MOCK_QUOTA_SEAT," in *",$seat,"*) true ;; *) false ;; esac; } && only; then
  printf '{"is_error":true,"terminal_reason":"api_error","result":"You'\''ve hit your session limit","session_id":"quota-test"}\n'
  exit 1
fi

# Dropped-stream simulation: a matching implement seat's first reply is the
# "billed work, nothing delivered" shape a CLI leaves when it hangs up on its
# own stream mid-response (see `agent::dropped_stream`). The resumed call is
# recognisable by the words `prompt::resume_after_drop` actually sends, and
# falls through to the ordinary implementation branch at the bottom so it
# always succeeds.
if [ -n "$MOCK_DROPPED_SEAT" ] && { case ",$MOCK_DROPPED_SEAT," in *",$seat,"*) true ;; *) false ;; esac; } && ! has "Your last reply never reached me"; then
  printf '{"conversation_id":"mock-convo-%s","status":"ERROR","response":"","error":"subscriber fell behind updates, stalled for 5s","usage":{"output_tokens":500}}\n' "$seat"
  exit 1
fi

# Ordinary-failure simulation: a matching judge seat produces no usable output
# and exits non-zero — distinctly NOT the rate-limit shape above, so the graph
# must treat it as a plain failure (retried the configured number of times),
# meanwhile still collapsing the quorum if enough seats drop.
if [ -n "$MOCK_FAILED_SEAT" ] && { case ",$MOCK_FAILED_SEAT," in *",$seat,"*) true ;; *) false ;; esac; } && has "independent judges"; then
  echo 'not a ranking at all'
  exit 1
fi

if has "Final vote"; then
  printf '```json\n{"vote":"%s","reason":"mock final vote"}\n```\n' "$MOCK_VOTE"
  exit 0
fi

# Dropped-stream simulation, deliberation-only: a matching judge's
# *deliberation round* reply (never its initial ranking or its vote) is the
# same "billed work, nothing delivered" shape as above. Regression coverage
# for `deliberate()`'s own `AgentOutcome` handling, which must skip the turn
# rather than record the CLI's raw error JSON as the judge's position.
if [ -n "$MOCK_DROPPED_DELIBERATE_SEAT" ] && { case ",$MOCK_DROPPED_DELIBERATE_SEAT," in *",$seat,"*) true ;; *) false ;; esac; } && has "deliberation round"; then
  printf '{"conversation_id":"mock-convo-%s","status":"ERROR","response":"","error":"subscriber fell behind updates, stalled for 5s","usage":{"output_tokens":500}}\n' "$seat"
  exit 1
fi

if has "deliberation round"; then
  printf '## POSITION\nThe mock argues for %s and cites nothing.\n\n' "$MOCK_VOTE"
  printf '```json\n{"tentative":"%s"}\n```\n' "$MOCK_VOTE"
  exit 0
fi

if has "independent judges"; then
  n="${seat#judge-}"
  if [ "$MOCK_JUDGES" = "split" ]; then
    case "$n" in
      1) r='["A","B","C"]' ;;
      2) r='["B","C","A"]' ;;
      *) r='["C","A","B"]' ;;
    esac
  else
    r='["A","B","C"]'
  fi
  # `MOCK_STRENGTHS` makes every judge name a portable strength for B and C,
  # the input of the graft phase.
  if [ -n "$MOCK_STRENGTHS" ]; then
    printf '```json\n{"ranking":%s,"reasons":{"A":"mock"},"strengths":{"B":["mock strength of B"],"C":["mock strength of C"]},"confidence":4}\n```\n' "$r"
  else
    printf '```json\n{"ranking":%s,"reasons":{"A":"mock"},"confidence":4}\n```\n' "$r"
  fi
  exit 0
fi

if has "Your revote"; then
  # Reconsideration after a split vote. A matching seat holds the same
  # `approve_with_findings` vote it cast initially; every other seat holds
  # its `approve`. Deterministic on purpose: the fixtures that exercise this
  # branch assert the round's recorded verdict, not a specific argument.
  if [ -n "$MOCK_SPLIT_REVIEW_SEAT" ] && { case ",$MOCK_SPLIT_REVIEW_SEAT," in *",$seat,"*) true ;; *) false ;; esac; }; then
    printf '{"vote":"approve_with_findings","reason":"mock reconsideration: the nit stands but is not blocking"}\n'
  elif [ -n "$MOCK_ALWAYS_FINDING" ] || { [ -n "$MOCK_FINDING" ] && [ ! -f fixed.txt ]; }; then
    printf '{"vote":"reject","reason":"mock reconsideration: the finding still holds"}\n'
  else
    printf '{"vote":"approve","reason":"mock reconsideration: nothing outstanding"}\n'
  fi
  exit 0
fi

# Retry-recovery simulation for a review seat: a matching seat's first call
# this round produces nothing usable, then its nudge (`ask_json_wave`'s own
# retry, distinct from a resume) succeeds. Recognized by a marker file left
# in the seat's own worktree rather than by prompt content, so it matches
# both shapes a nudge can take — the whole original prompt plus the nudge
# text when sessions do not continue, or the nudge text alone when they do
# (see `prompt::nudge`) — without keying on either one. `MAGI_NODE` scopes
# this to `review` so it cannot fire for a same-named seat elsewhere.
if [ "$MAGI_NODE" = "review" ] && [ -n "$MOCK_REVIEW_RECOVERS_ON_RETRY_SEAT" ] && { case ",$MOCK_REVIEW_RECOVERS_ON_RETRY_SEAT," in *",$seat,"*) true ;; *) false ;; esac; } && ! has "Your revote"; then
  marker="retried-$seat"
  if [ ! -f "$marker" ]; then
    : > "$marker"
    echo 'not parsable the first time'
    exit 1
  fi
  printf '{"summary":"mock review: clean after a retry","vote":"approve","findings":[]}\n'
  exit 0
fi

if has "reviewers of"; then
  # Silent-seat simulation: a matching review seat produces nothing usable and
  # exits non-zero, which is exactly the record a real timeout leaves — the
  # graph sees one `ReviewRecord` with `failed` set either way.
  #
  # Not `sleep`ing past a short `timeout_review` to make the kill do it: on
  # Windows there is no `execve`, so MSYS emulates `exec` by spawning a fresh
  # process and letting the shell exit. magi kills the process it spawned —
  # the shell — and the sleeper survives it, holding the inherited stdout
  # handle and a cwd inside the run's temp tree. The test then pays the whole
  # sleep at teardown rather than one timeout: measured at 302s against a 45s
  # `timeout_review`. The timeout leg itself is covered where it belongs, in
  # `agent::tests::timeout_is_reported_not_hung`.
  if [ -n "$MOCK_SILENT_SEAT" ] && { case ",$MOCK_SILENT_SEAT," in *",$seat,"*) true ;; *) false ;; esac; }; then
    echo 'not a review at all'
    exit 1
  fi
  # Split-vote simulation: a matching seat casts the lone dissenting vote —
  # fine to proceed, but with a finding — while every other seat below
  # approves clean. The finding is deliberately non-blocking, so the round
  # still gates on its own: only the vote tally disagrees.
  if [ -n "$MOCK_SPLIT_REVIEW_SEAT" ] && { case ",$MOCK_SPLIT_REVIEW_SEAT," in *",$seat,"*) true ;; *) false ;; esac; }; then
    printf '{"summary":"mock split review","vote":"approve_with_findings","findings":[{"severity":"minor","file":"note.txt","line":1,"title":"nit: consider a comment","detail":"cosmetic only"}]}\n'
    exit 0
  fi
  if [ -n "$MOCK_ALWAYS_FINDING" ] || { [ -n "$MOCK_FINDING" ] && [ ! -f fixed.txt ]; }; then
    printf '{"summary":"mock review","vote":"reject","findings":[{"severity":"blocker","file":"note.txt","line":1,"title":"needs a fixed marker","detail":"create fixed.txt"}]}\n'
  else
    printf '{"summary":"mock review: clean","vote":"approve","findings":[]}\n'
  fi
  exit 0
fi

# Fixer-report-recovery simulation: the resumed call `graph::Runner::
# continue_fix_report` sends after a fixer's clean CLI turn held no
# FixReport (see `prompt::resume_incomplete` — its wording, never the
# original prompt's, is what this greps for). `MOCK_FIX_ALWAYS_INCOMPLETE_SEAT`
# never recovers, for exhaustion coverage; every other matching seat recovers
# on this, its first resumed call.
if has "the report this step requires"; then
  if [ -n "$MOCK_CONTINUATION_AUTH" ]; then
    printf '%s\n' '{"is_error":true,"terminal_reason":"api_error","result":"Failed to authenticate: OAuth session expired and could not be refreshed"}'
    exit 1
  fi
  if [ -n "$MOCK_FIX_ALWAYS_INCOMPLETE_SEAT" ] && { case ",$MOCK_FIX_ALWAYS_INCOMPLETE_SEAT," in *",$seat,"*) true ;; *) false ;; esac; }; then
    printf "Still waiting on the background test run; I will report back once it finishes.\n"
    exit 0
  fi
  echo "fixed $$" >> fixed.txt
  git add -A >/dev/null 2>&1
  git commit -q -m "address review findings (recovered)" >/dev/null 2>&1
  printf '{"addressed":[],"rejected":[],"notes":"created fixed.txt after confirming the background run finished"}\n'
  exit 0
fi

# The gate-fix round: the failure came from `verify.gate`, not a reviewer, so
# there is no finding id to echo back. `MOCK_GATE_FIX_NOOP` leaves the tree as
# it is, for a fixer that cannot help.
# The graft round (`prompt::graft`). `MOCK_GRAFT` picks the behaviour: `apply`
# commits a small file, `huge` commits 500 lines, `fail`
# exits non-zero, `noop` changes nothing, `dirty` leaves the work uncommitted.
if has "# Graft the runner-up strengths"; then
  case "$MOCK_GRAFT" in
    fail) echo "graft failed" >&2; exit 1 ;;
    noop) ;;
    binary)
      printf '\000ported' > grafted.txt
      git add -A >/dev/null 2>&1
      git commit -q -m "graft binary strength" >/dev/null 2>&1
      ;;
    huge)
      i=0; : > grafted.txt
      while [ "$i" -lt 500 ]; do echo "line $i" >> grafted.txt; i=$((i + 1)); done
      git add -A >/dev/null 2>&1
      git commit -q -m "graft a lot" >/dev/null 2>&1
      ;;
    *)
      echo "ported" > grafted.txt
      git add -A >/dev/null 2>&1
      git commit -q -m "graft a strength" >/dev/null 2>&1
      ;;
  esac
  printf '{"addressed":[],"rejected":[],"notes":"graft mock"}\n'
  exit 0
fi

if has "failed the verification gate"; then
  if [ -n "$MOCK_GATE_FIX_NOOP" ]; then
    printf '{"addressed":[],"rejected":[],"notes":"changed nothing"}\n'
    exit 0
  fi
  echo "gate fix $$" >> gatefix.txt
  git add -A >/dev/null 2>&1
  git commit -q -m "fix the gate" >/dev/null 2>&1
  printf '{"addressed":[],"rejected":[],"notes":"created gatefix.txt"}\n'
  exit 0
fi

if has "Your patch was reviewed"; then
  id=$(grep -o 'R[0-9]*-[0-9]*-[0-9]*' "$p" | head -1)
  # A fixer that claims to have addressed the finding but never touches the
  # tree — the self-report `graph::Runner::review_loop` no longer trusts for
  # whether a round made progress.
  if [ -n "$MOCK_FIXER_NOOP" ]; then
    printf '{"addressed":["%s"],"rejected":[],"notes":"claims to have fixed it"}\n' "$id"
    exit 0
  fi
  if [ -n "$MOCK_FIXER_EMPTY_COMMIT" ]; then
    git commit --allow-empty -q -m "address review findings" >/dev/null 2>&1
    printf '{"addressed":["%s"],"rejected":[],"notes":"empty commit"}\n' "$id"
    exit 0
  fi
  # The CLI's turn ends cleanly (exit 0, non-empty text) but the reply is a
  # progress update, not a report — the shape behind fix-1 and fix-2 in run
  # 20260912-114326-d3b8, which ended "I'll pause here until the `cargo make
  # check` background run reports back." instead of a FixReport. A matching
  # seat answers this way on every *original* call (never on a resumed one —
  # that prompt does not contain "Your patch was reviewed" at all, see the
  # branch above); `MOCK_FIX_ALWAYS_INCOMPLETE_SEAT` also never recovers on
  # resume, `MOCK_FIX_INCOMPLETE_SEAT` does.
  if { [ -n "$MOCK_FIX_INCOMPLETE_SEAT" ] && { case ",$MOCK_FIX_INCOMPLETE_SEAT," in *",$seat,"*) true ;; *) false ;; esac; }; } \
    || { [ -n "$MOCK_FIX_ALWAYS_INCOMPLETE_SEAT" ] && { case ",$MOCK_FIX_ALWAYS_INCOMPLETE_SEAT," in *",$seat,"*) true ;; *) false ;; esac; }; }; then
    if [ -n "$MOCK_FIX_UNCOMMITTED" ]; then
      echo "work before report loss" > retained-fix.txt
    fi
    printf "I'll pause here until the background test run reports back. I will continue once it completes.\n"
    exit 0
  fi
  # A fixer whose *first-try*, valid FixReport happens to mention having
  # waited on something must never be resumed — the completion contract is
  # purely structural (did `extract_json::<FixReport>` succeed), never a
  # keyword match on the reply's prose.
  if [ -n "$MOCK_FIXER_MENTIONS_WAITING" ]; then
    echo "fixed $$" >> fixed.txt
    git add -A >/dev/null 2>&1
    git commit -q -m "address review findings" >/dev/null 2>&1
    printf '{"addressed":["%s"],"rejected":[],"notes":"addressed after waiting for the background build to finish"}\n' "$id"
    exit 0
  fi
  # Appended with a nonce so a fixer invoked round after round always has a
  # real diff to commit — otherwise `git commit` on an unchanged `fixed.txt`
  # fails with nothing to commit, and the loop stops early on "the fixer
  # produced no commit" instead of actually exhausting `review_rounds`.
  echo "fixed $$" >> fixed.txt
  git add -A >/dev/null 2>&1
  git commit -q -m "address review findings" >/dev/null 2>&1
  printf '{"addressed":["%s"],"rejected":[],"notes":"created fixed.txt"}\n' "$id"
  exit 0
fi

# Design-deliberation advisor simulation: a matching seat produces nothing
# usable and exits non-zero, exactly the record a real crash or unparsable
# reply also leaves. Every other advisor seat proposes a design naming its
# own seat and touching note.txt, so a synthesis that names a seat outright
# has real, seat-specific wording to quote back.
if has "You are advisor"; then
  if [ "$MOCK_ADVISOR_DIRTY_SEAT" = "$seat" ]; then
    printf '{"stray":true}\n' > design_proposal.json
  fi
  if [ -n "$MOCK_ADVISOR_FAIL_SEAT" ] && { case ",$MOCK_ADVISOR_FAIL_SEAT," in *",$seat,"*) true ;; *) false ;; esac; }; then
    echo 'not a proposal at all'
    exit 1
  fi
  printf '```json\n{"approach":"have %s add retries around note.txt","key_tradeoff":"latency versus simplicity","risks":["flaky retries"],"touches":["note.txt"],"why_not_naive":"a naive retry loop busy-waits"}\n```\n' "$seat"
  exit 0
fi

# Design-deliberation synthesis simulation: blends the advisors, naming
# `MOCK_SYNTH_NAMES` outright (space-separated seat keys) so the reflection
# heuristic has an unambiguous "strong" case for those and a "faint" one for
# any advisor left unnamed. Defaults to naming every seat that answered.
if has "opening a task for magi"; then
  if [ -n "$MOCK_SYNTH_FAIL" ]; then
    echo 'not a synthesis at all'
    exit 1
  fi
  names="${MOCK_SYNTH_NAMES:-advisor-1}"
  printf '## Synthesis\n\n'
  for n in $names; do
    printf '%s argued for adding retries around note.txt; the brief adopts that.\n\n' "$n"
  done
  exit 0
fi

# Whole-change description for the pull request: read-only, an English reply.
if has "Describe a change for its pull request"; then
  if [ -n "$MOCK_CHANGE_DESCRIPTION" ]; then
    printf '%s\n' "$MOCK_CHANGE_DESCRIPTION"
  else
    printf 'TITLE: feat(note): create note.txt\nAdds `note.txt` with the seat output.\n'
  fi
  exit 0
fi

# Anything else is the implementation node.
echo "content from $seat" > note.txt
if [ -n "$MOCK_WINNER_BINARY" ]; then
  printf '\000winner' > winner.bin
fi
git add -A >/dev/null 2>&1
git commit -q -m "add note from $seat" >/dev/null 2>&1
if [ -n "$MOCK_IMPL_TWO_COMMITS" ]; then
  echo "second" > second.txt
  git add -A >/dev/null 2>&1
  git commit -q -m "add second from $seat" >/dev/null 2>&1
  if [ -n "$MOCK_IMPL_THIRD_COMMIT" ]; then
    echo "second, revised" > second.txt
    git add -A >/dev/null 2>&1
    git commit -q -m "revise second from $seat" >/dev/null 2>&1
  fi
fi
printf '## SUMMARY\nTITLE: feat(note): create note.txt\n- created note.txt\n- no risks\n'
"##;

fn run_git(repo: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn configure_git_identity(repo: &Path) {
    run_git(repo, &["config", "user.name", "magi test"]);
    run_git(repo, &["config", "user.email", "magi@example.com"]);
}

/// Build a repository, a mock agent, and a config wired to both.
///
/// `require_fix` makes the reviewers raise one blocking finding on the first
/// round, so the review + fix loop is actually exercised.
///
/// `home` is [`home_lock`]'s guard, taken by value and stored on the returned
/// `Fixture` so it stays held for the fixture's own lifetime rather than
/// dropping at the end of this call.
pub fn fixture(home: HomeGuard, judges: Judges, require_fix: bool) -> Fixture {
    // Pin and verify the matching CLI binary before creating any fixture state.
    let _ = cli::magi_executable();
    magi::test_root::note_if_ambient("test fixtures");
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    configure_git_identity(&repo);
    std::fs::write(repo.join("README.md"), "# fixture\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);
    // A local bare repository as `origin`: the base is read from the remote,
    // and a missing remote is an error rather than a fallback.
    let origin = tmp.path().join("fixture-origin.git");
    run_git(
        tmp.path(),
        &["init", "--bare", "-b", "main", "fixture-origin.git"],
    );
    run_git(
        &repo,
        &["remote", "add", "origin", &origin.to_string_lossy()],
    );
    run_git(&repo, &["push", "origin", "main"]);
    run_git(&repo, &["fetch", "origin"]);

    let script = tmp.path().join("mock-agent.sh");
    std::fs::write(&script, MOCK).unwrap();

    // Keep every run and worktree inside the temp tree.
    magi::run::set_home(tmp.path().join("magi-home"));

    let (judge_mode, vote) = match judges {
        Judges::Unanimous => ("unanimous", "A"),
        Judges::Split => ("split", "B"),
    };
    let mut env = BTreeMap::from([
        ("MOCK_JUDGES".to_owned(), judge_mode.to_owned()),
        ("MOCK_VOTE".to_owned(), vote.to_owned()),
    ]);
    if require_fix {
        env.insert("MOCK_FINDING".to_owned(), "1".to_owned());
    }

    let agent = |id: &str| AgentSpec {
        id: id.to_owned(),
        kind: AgentKind::Command,
        model: None,
        command: vec!["sh".to_owned(), script.to_string_lossy().into_owned()],
        extra_args: Vec::new(),
        env: {
            let mut env = env.clone();
            env.insert("MOCK_AGENT_ID".to_owned(), id.to_owned());
            env
        },
        prompt_delivery: None,
        max_turn_secs: None,
    };

    let config = Config {
        agents: vec![agent("alpha"), agent("beta"), agent("gamma")],
        roles: Roles::default(),
        graph: Graph {
            implementers: 3,
            judges: 3,
            deliberate_rounds: 1,
            reviewers: 2,
            review_rounds: 3,
            max_parallel: 3,
            language: "en".to_owned(),
            sessions: true,
            timeout_implement: 120,
            timeout_judge: 120,
            timeout_review: 120,
            timeout_fix: 120,
            retries: 1,
            worktree_root: Some(tmp.path().join("wt")),
            // Off: these fixtures predate the design-deliberation stage, and
            // every scenario built on `fixture` asserts a specific sequence
            // of mock invocations and events. Turning the stage on here would
            // spend three more mock calls per run and add `advise` events to
            // every one of them for no assertion that wants it — the stage
            // gets its own fixture and mock branches in
            // `graph_advise.rs` instead.
            advise: false,
            // Everything else at its default. Naming every field here means a
            // new config option breaks four integration tests that do not care
            // about it, which is a cost with no matching benefit.
            ..Graph::default()
        },
        // Pinned so the label assignment and the per-judge presentation orders
        // are the same on every run. Without it the run id supplies the seed,
        // and any assertion about *which* order a judge got is a dice roll —
        // three judges shuffling three candidates land on the same permutation
        // about once in 36 runs, which is exactly how `test (windows-latest)`
        // went red on an unrelated Renovate PR.
        blind: Blind {
            seed: Some(20_260_830),
            ..Blind::default()
        },
        verify: Verify {
            e2e: vec!["test -f note.txt".to_owned()],
            gate: vec!["test -f note.txt".to_owned()],
            shell: Some(vec!["sh".to_owned(), "-c".to_owned()]),
            ..Verify::default()
        },
        merge: Merge {
            mode: MergeMode::None,
            ci: Default::default(),
            base: None,
            style: MergeStyle::default(),
            remote: "origin".to_owned(),
            release_bump: true,
        },
        // Tests must never reach the network.
        update: Update {
            mode: UpdateMode::Off,
            interval: None,
            auto_restart: false,
        },
        // モックの実行フローをホストの空き容量から独立させる。
        // ディスク保護を検証するテストでは、そのシナリオの閾値を明示する。
        disk: Disk {
            min_free_bytes: 0,
            ..Disk::default()
        },
        ..Config::default()
    };

    Fixture {
        tmp,
        repo,
        config,
        _home: home,
    }
}

/// Publish a roster whose every agent records entry before doing any work.
/// Filing must not invoke even the chatter or title agent.
pub fn queue_chat_fixture(home: HomeGuard) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    let script = fx.tmp.path().join("count-spawn.sh");
    let log = fx.tmp.path().join("agent-spawns.log");
    std::fs::write(&log, "").unwrap();
    std::fs::write(
        &script,
        "printf '%s\\n' \"$MOCK_AGENT_ID\" >> \"$SPAWN_LOG\"\nexit 1\n",
    )
    .unwrap();
    for agent in &mut fx.config.agents {
        agent.command = vec!["sh".into(), script.to_string_lossy().into_owned()];
        agent
            .env
            .insert("SPAWN_LOG".into(), log.to_string_lossy().into_owned());
    }
    fx.config.roles.chatter = Some("beta".into());
    fx.config.talk.completion_chat = true;
    std::fs::write(
        fx.repo.join("magi.toml"),
        toml::to_string(&fx.config).unwrap(),
    )
    .unwrap();
    run_git(&fx.repo, &["add", "magi.toml"]);
    run_git(&fx.repo, &["commit", "-m", "configure queue chat"]);
    run_git(&fx.repo, &["push", "origin", "main"]);
    run_git(&fx.repo, &["remote", "set-head", "origin", "main"]);
    fx
}

pub fn assert_no_queue_chat_spawns(fx: &Fixture) {
    let log = std::fs::read_to_string(fx.tmp.path().join("agent-spawns.log")).unwrap();
    assert_eq!(log.lines().count(), 0, "unexpected agent calls: {log}");
}

pub fn file_queue_chat_cli(fx: &Fixture) -> magi::queue::Task {
    let out = magi_cli(&fx.tmp.path().join("magi-home"))
        .current_dir(&fx.repo)
        .args([
            "task",
            "add",
            "--force",
            "--json",
            "Create the queue chat example",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// Like [`fixture`], but the given judge seats hit a simulated rate limit at
/// their initial ranking. `Judges::Unanimous` keeps the surviving judges
/// agreeing, so the only variable left is how many seats remain.
pub fn fixture_with_quota(home: HomeGuard, quota_seats: &[&str]) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    let value = quota_seats.join(",");
    for a in &mut fx.config.agents {
        a.env.insert("MOCK_QUOTA_SEAT".to_owned(), value.clone());
    }
    fx
}

/// Like [`fixture_with_quota`], but the rate limit is scoped to specific
/// *agents* rather than shared by the whole roster — the shape needed to
/// exercise the implement node's per-seat quota fallback
/// (`graph::Runner::resume_quota_losses`), where the same seat key must
/// quota on one agent's turn and succeed once a different agent takes over.
///
/// Forces `candidates = 1`: a solo run is the motivating case for the
/// fallback, since `Config::resolve_roles` only ever gives a solo seat one
/// implementer slot, and judging a single candidate is skipped, so a test
/// built on this fixture only pays for the implement calls it is actually
/// about.
pub fn fixture_with_quota_on_agents(
    home: HomeGuard,
    quota_agents: &[&str],
    seats: &[&str],
) -> Fixture {
    fixture_with_quota_on_agents_and_candidates(home, quota_agents, seats, 1)
}

/// Like [`fixture_with_quota_on_agents`], but leaves `candidates` to the
/// caller instead of forcing the solo shape — for exercising *which* agent
/// the fallback picks when more than one candidate slot is in play. Getting
/// that choice wrong (e.g. always falling back to the roster's front instead
/// of walking forward from the seat's own slot) would silently hand two
/// candidates the same agent, or fall back onto an agent a different
/// candidate slot already owns.
pub fn fixture_with_quota_on_agents_and_candidates(
    home: HomeGuard,
    quota_agents: &[&str],
    seats: &[&str],
    candidates: usize,
) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    fx.config.graph.implementers = candidates;
    let value = seats.join(",");
    for a in &mut fx.config.agents {
        if quota_agents.contains(&a.id.as_str()) {
            a.env.insert("MOCK_QUOTA_SEAT".to_owned(), value.clone());
        }
    }
    fx
}

/// Like [`fixture`], but the given judge seats fail with a *plain* error (no
/// usable output) at their initial ranking — the non-quota counterpart to
/// [`fixture_with_quota`]. Enough of these collapse the quorum the same way a
/// rate limit does.
pub fn fixture_with_failure(home: HomeGuard, failed_seats: &[&str]) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    let value = failed_seats.join(",");
    for a in &mut fx.config.agents {
        a.env.insert("MOCK_FAILED_SEAT".to_owned(), value.clone());
    }
    fx
}

/// Generous caller budget retained for the successor after a short agent turn.
pub const HANDOVER_BUDGET: u64 = 20;
/// Only the hanging roster agent gets this per-turn cap. Allow Windows
/// process startup under load before requiring the child's hang marker.
const HANG_TURN_SECS: u64 = if cfg!(windows) { 10 } else { 2 };

/// Assert that the real child entered the hang, rather than timing out during
/// startup. Include the node so a later-turn test proves the intended turn hung.
pub fn assert_hung(state: &magi::run::RunState, node: &str, seat: &str, agent: &str) {
    let log = magi::agent::artifacts_dir(&state.dir()).join("hangs.log");
    let seen = std::fs::read_to_string(log).expect("real process reached hang");
    assert_eq!(
        seen.lines()
            .filter(|line| *line == format!("{node} {seat} {agent}"))
            .count(),
        1,
        "{seen}"
    );
}

/// Solo-run fixture where named agents fail or hang on the given seats.
/// The hanging agent's short turn cap leaves the successor a generous budget.
pub fn fixture_with_handover_failures(
    home: HomeGuard,
    fail_agents: &[&str],
    hang_agents: &[&str],
    seats: &[&str],
) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    fx.config.graph.implementers = 1;
    let value = seats.join(",");
    for a in &mut fx.config.agents {
        if fail_agents.contains(&a.id.as_str()) {
            a.env.insert("MOCK_FAIL_SEAT".to_owned(), value.clone());
        }
        if hang_agents.contains(&a.id.as_str()) {
            a.env.insert("MOCK_HANG_SEAT".to_owned(), value.clone());
            a.max_turn_secs = Some(HANG_TURN_SECS);
            fx.config.graph.timeout_implement = HANDOVER_BUDGET;
        }
    }
    fx
}

/// Like [`fixture`], but the given implement seats' first reply is the
/// "billed work, nothing delivered" shape a CLI leaves when it hung up on its
/// own stream — the counterpart to [`fixture_with_failure`] for
/// `agent::dropped_stream`. The resumed call always succeeds, so a candidate
/// that gets resumed ends up healthy and one that does not (no session left to
/// resume) ends up looking like an ordinary failure.
pub fn fixture_with_dropped_stream(home: HomeGuard, seats: &[&str]) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    let value = seats.join(",");
    for a in &mut fx.config.agents {
        a.env.insert("MOCK_DROPPED_SEAT".to_owned(), value.clone());
    }
    fx
}

/// `require_fix = true`, so reviewers raise a blocking finding until
/// `fixed.txt` exists, and the given fixer seats' first reply to it is the
/// "clean CLI turn, no FixReport" shape — a prose reply ending on a promise
/// to check back once a background run finishes, never a parsable
/// `FixReport`. See `graph::MAX_FIX_CONTINUATIONS`'s own doc for the run
/// this reproduces. The seat recovers on `graph::Runner::continue_fix_report`'s
/// resumed call, which always succeeds, so a run built on this fixture still
/// reaches a clean review round.
pub fn fixture_with_fix_report_lost(home: HomeGuard, seats: &[&str]) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, true);
    let value = seats.join(",");
    for a in &mut fx.config.agents {
        a.env
            .insert("MOCK_FIX_INCOMPLETE_SEAT".to_owned(), value.clone());
    }
    fx
}

/// Like [`fixture_with_fix_report_lost`], but the given fixer seats never
/// recover: every call, original or resumed, answers with the same
/// no-FixReport shape, so `continue_fix_report`'s budget genuinely runs out.
pub fn fixture_with_fix_report_always_lost(home: HomeGuard, seats: &[&str]) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, true);
    let value = seats.join(",");
    for a in &mut fx.config.agents {
        a.env
            .insert("MOCK_FIX_ALWAYS_INCOMPLETE_SEAT".to_owned(), value.clone());
    }
    fx
}

/// Like [`fixture_with_fix_report_lost`], but every fixer seat's *first-try*
/// reply already carries a valid `FixReport` — the notes just happen to
/// mention having waited on a background build. The completion contract must
/// never trigger a continuation on that wording; only a failed
/// `extract_json::<FixReport>` does.
pub fn fixture_with_fixer_mentioning_waiting(home: HomeGuard) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, true);
    for a in &mut fx.config.agents {
        a.env
            .insert("MOCK_FIXER_MENTIONS_WAITING".to_owned(), "1".to_owned());
    }
    fx
}

/// A solo candidate (`graph.implementers = 1`, the shipped default) whose
/// reviewers raise a blocking finding every round, no matter what the fixer
/// does, **and** whose own e2e never passes — so the review loop exhausts
/// its budget with a real red command in hand and the run ends `Blocked`.
/// A round budget spent with *green* verification is a hand-off, not a
/// block (see `graph::Runner::stop_reviewing`); this fixture is for the
/// genuinely-blocked leg specifically. Built for reentry tests: a single
/// viable candidate is what makes `judge` skip the panel instead of asking
/// it.
pub fn fixture_always_blocked(home: HomeGuard) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, true);
    fx.config.graph.implementers = 1;
    fx.config.verify.e2e = vec!["false".to_owned()];
    for a in &mut fx.config.agents {
        a.env
            .insert("MOCK_ALWAYS_FINDING".to_owned(), "1".to_owned());
    }
    fx
}

/// Like [`fixture_with_dropped_stream`], but the dropped shape happens on a
/// judge's *deliberation round* reply instead of an implementer's. Needs
/// `Judges::Split` — deliberation only opens once judges disagree.
pub fn fixture_with_dropped_deliberation(home: HomeGuard, seats: &[&str]) -> Fixture {
    let mut fx = fixture(home, Judges::Split, false);
    let value = seats.join(",");
    for a in &mut fx.config.agents {
        a.env
            .insert("MOCK_DROPPED_DELIBERATE_SEAT".to_owned(), value.clone());
    }
    fx
}

/// Like [`fixture`], but the given review seats never answer: they exit
/// non-zero with nothing a `Review` can be parsed out of, so the round records
/// them with `failed` set. The other seats review normally with no findings,
/// so the only reason any round is not clean is the missing seat.
///
/// That record is what a real reviewer timeout also leaves — the graph cannot
/// tell the two apart, and does not need to. Simulating the timeout itself
/// with a sleep costs the *whole sleep* on Windows rather than one
/// `timeout_review` (see the `MOCK_SILENT_SEAT` comment in the mock: 302s
/// measured against a 45s budget), and the timeout leg has its own coverage in
/// `agent::tests::timeout_is_reported_not_hung`. The classification this
/// fixture feeds is additionally pinned process-free by the
/// `graph::tests::round_is_clean` family.
pub fn fixture_with_silent_review_seat(home: HomeGuard, silent_seats: &[&str]) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    // No re-ask: the seat is meant to be absent from the round, not absent
    // once and then absent again.
    fx.config.graph.retries = 0;
    let value = silent_seats.join(",");
    for a in &mut fx.config.agents {
        a.env.insert("MOCK_SILENT_SEAT".to_owned(), value.clone());
    }
    fx
}

/// Like [`fixture`], but the given review seats fail their first call and
/// only answer once `ask_json_wave`'s own nudge re-asks them — the seat
/// `ReviewRecord::attempts` exists to tell apart from
/// [`fixture_with_silent_review_seat`]'s: `failed: None` with `attempts > 0`
/// (recovered), never `failed: Some(_)` (never answered), even though both
/// leave a visible retry in the event log.
pub fn fixture_with_review_seat_that_recovers_on_retry(home: HomeGuard, seats: &[&str]) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    let value = seats.join(",");
    for a in &mut fx.config.agents {
        a.env.insert(
            "MOCK_REVIEW_RECOVERS_ON_RETRY_SEAT".to_owned(),
            value.clone(),
        );
    }
    fx
}

/// Like [`fixture`], but the given review seat casts a lone
/// `approve_with_findings` vote (with one non-blocking finding) while every
/// other seat approves clean — a split that never produces a blocking
/// finding, so the round still gates clean and the only thing worth
/// asserting is what the vote machinery itself did: `vote_split`,
/// `reconsideration`, and `verdict` on the round record.
///
/// The mock's reconsideration branch has the split seat hold its vote and
/// every other seat hold theirs, so the round's final verdict is
/// deterministic: `approve_with_findings`, the more cautious of the two.
///
/// `candidates = 1`: this is a review-panel scenario, not an implementer
/// panel one, so judging a solo candidate is skipped rather than spending
/// three implement calls and a judge/vote wave nothing here asserts on.
pub fn fixture_with_split_review_vote(home: HomeGuard, split_seat: &str) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    fx.config.graph.implementers = 1;
    for a in &mut fx.config.agents {
        a.env
            .insert("MOCK_SPLIT_REVIEW_SEAT".to_owned(), split_seat.to_owned());
    }
    fx
}

/// Reviewers that never run out of a blocking finding to raise, so the review
/// loop can be driven all the way to `rounds` without ever going clean. The
/// fixer still runs and still commits a real, distinct change every round
/// (see the mock script) — the point of this fixture is a round budget spent
/// on a change that keeps moving, never a tree that stopped moving.
///
/// `candidates = 1` because every scenario built on this fixture is about the
/// review loop, not the panel: judging a solo candidate is skipped entirely
/// (see `graph::Runner::judge`), which drops three implement calls, three
/// judge rankings and a vote wave that none of these tests assert anything
/// about. Real subprocesses stay real; there are just fewer of them.
pub fn fixture_that_never_clears(home: HomeGuard, rounds: usize) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    fx.config.graph.implementers = 1;
    fx.config.graph.review_rounds = rounds;
    for a in &mut fx.config.agents {
        a.env
            .insert("MOCK_ALWAYS_FINDING".to_owned(), "1".to_owned());
    }
    fx
}

/// Like [`fixture`], but with the design-deliberation stage turned on
/// (`[graph] advise = true`, `[graph] advisors = advisors`) — `fixture`
/// itself turns it off, so every scenario that wants the stage opts in here
/// rather than the other way around. See the mock's own "Design-deliberation"
/// branches for what an advisor seat and the synthesis seat answer, and the
/// `MOCK_ADVISOR_FAIL_SEAT` / `MOCK_SYNTH_NAMES` / `MOCK_SYNTH_FAIL` knobs
/// they read.
pub fn fixture_with_advise(home: HomeGuard, advisors: usize) -> Fixture {
    let mut fx = fixture(home, Judges::Unanimous, false);
    // Deliberation tests must not interrupt mock agents based on host disk capacity.
    fx.config.disk.min_free_bytes = 0;
    fx.config.graph.advise = true;
    fx.config.graph.advisors = advisors;
    fx
}

/// Like [`fixture_that_never_clears`], but the fixer also never actually
/// touches the tree — it reports `addressed` while leaving the diff exactly
/// as it was. This is what a vibrating round looks like from `git`'s side,
/// as opposed to what the fixer's own report claims.
pub fn fixture_with_noop_fixer(home: HomeGuard, rounds: usize) -> Fixture {
    let mut fx = fixture_that_never_clears(home, rounds);
    for a in &mut fx.config.agents {
        a.env.insert("MOCK_FIXER_NOOP".to_owned(), "1".to_owned());
    }
    fx
}
