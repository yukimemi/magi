//! `magi` command line entry point.
use std::fmt::Write as _;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use clap::{ArgAction, CommandFactory as _, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use magi::config::{BuildCache, Config, MergeMode};
use magi::graph::{Runner, fold_run};
use magi::proc::Quiet as _;
use magi::queue::{self, Queue, Source, Task, TaskStatus};
use magi::run::{RunState, RunStatus, is_run_id, latest_id, list_ids, resolve_id};
use magi::{agent, ask, daemon, land, report, repos, stats, triage, tui, updater, web};

/// Evangelion palette for `--help` and clap's errors: EVA-01 purple for
/// headers, NERV green for literals, orange for placeholders. 16 colours where
/// they exist (the terminal theme keeps them legible on dark and light);
/// orange has no 16-colour slot, so it is 256-colour 208. Never 24-bit.
fn cli_styles() -> clap::builder::Styles {
    use clap::builder::styling::{Ansi256Color, AnsiColor, Color, Effects, Style};
    let orange = Color::Ansi256(Ansi256Color(208));
    let purple = Style::new()
        .fg_color(Some(AnsiColor::Magenta.into()))
        .effects(Effects::BOLD);
    let green = Style::new()
        .fg_color(Some(AnsiColor::Green.into()))
        .effects(Effects::BOLD);
    clap::builder::Styles::styled()
        .header(purple)
        .usage(purple)
        .literal(green)
        .valid(green)
        .placeholder(Style::new().fg_color(Some(orange)))
        .invalid(Style::new().fg_color(Some(orange)).effects(Effects::BOLD))
        .error(
            Style::new()
                .fg_color(Some(AnsiColor::Red.into()))
                .effects(Effects::BOLD),
        )
}

/// clap renders help and usage errors inside `Cli::parse`, before `--no-color`
/// is read as a field, so the flag is looked for in argv first. Anything else
/// (`NO_COLOR`, a pipe, `CLICOLOR_FORCE`) is left to clap. A `--no-color` that
/// is really a value errs towards plain text, never towards stray escapes.
fn clap_color(args: &[std::ffi::OsString]) -> clap::ColorChoice {
    let plain = args
        .iter()
        .skip(1)
        .take_while(|a| *a != "--")
        .any(|a| a == "--no-color");
    if plain {
        clap::ColorChoice::Never
    } else {
        clap::ColorChoice::Auto
    }
}

/// Blind multi-agent implementation competition.
#[derive(Debug, Parser)]
#[command(name = "magi", version, about, long_about = None, styles = cli_styles())]
struct Cli {
    /// Increase log verbosity (-v, -vv).
    #[arg(short, long, action = ArgAction::Count, global = true)]
    verbose: u8,
    /// Disable colour (also respected via NO_COLOR).
    #[arg(long, global = true)]
    no_color: bool,
    /// Omitted: open the TUI on a terminal, print the latest run otherwise.
    #[command(subcommand)]
    command: Option<Command>,
}

#[cfg(test)]
impl Cli {
    // Unlike the binary's main thread, libtest's threads may have only 2 MiB.
    // Keep the derived clap parser's growing command-tree frame off them.
    fn try_parse_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
        on_command_tree_stack(|| <Self as Parser>::try_parse_from(args))
    }
}

/// Merge mode, on the command line.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum MergeArg {
    /// Print the merge command and stop.
    None,
    /// Merge into the base branch, using the merge style from configuration
    /// (`[merge] style`; `--no-ff` by default).
    Local,
    /// Push and open a pull request with `gh`.
    Pr,
}

impl From<MergeArg> for MergeMode {
    fn from(a: MergeArg) -> Self {
        match a {
            MergeArg::None => Self::None,
            MergeArg::Local => Self::Local,
            MergeArg::Pr => Self::Pr,
        }
    }
}

impl MergeArg {
    /// Name as the config parser spells it. Written out rather than derived
    /// from `Debug`, which would change silently if a variant were renamed.
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Local => "local",
            Self::Pr => "pr",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BuildCacheArg {
    Shared,
    Isolated,
    Default,
}

/// Source selection is never inferred from task or conversation text.
#[derive(Debug, Clone, Default, clap::Args)]
struct SourceArgs {
    /// Start at this branch/commit, including its ancestry; pinned to a full SHA.
    #[arg(long, value_name = "BRANCH|COMMIT")]
    start_from: Option<String>,
    /// Apply one commit (not its ancestors), in argument order. Repeatable; SHA only.
    #[arg(long, value_name = "COMMIT")]
    pick_commit: Vec<String>,
}

impl SourceArgs {
    fn supplied(&self) -> bool {
        self.start_from.is_some() || !self.pick_commit.is_empty()
    }

    async fn resolve(&self, repo: &Path, config: &Config) -> Result<magi::refs::Sources> {
        let sources = magi::refs::Sources::resolve(
            repo,
            &config.merge.remote,
            self.start_from.as_deref(),
            &self.pick_commit,
        )
        .await?;
        let base =
            magi::git::merge_base_branch(repo, &config.merge.remote, config.merge.base.as_deref())
                .await?;
        let base = magi::git::rev_parse(repo, &format!("{}/{base}", config.merge.remote)).await?;
        sources.plan(repo, &base).await?;
        Ok(sources)
    }
}

/// Execution knobs a competition run takes, shared by `magi run <instruction>`
/// and the free-text fallback of `magi run rm <words...>` (see [`RunCmd::Rm`]):
/// once clap commits to the `rm` subcommand it stops recognising `Run`'s own
/// flags, so a flag placed after prose that happens to start with "rm"
/// (`magi run rm the dead code --candidates 3`) needs its own declaration or
/// parsing fails outright. Left unset (`None`/default) on whichever side of
/// "rm" the caller did not use.
#[derive(Debug, Clone, Default, clap::Args)]
struct RunOpts {
    #[command(flatten)]
    sources: SourceArgs,
    /// Repository to work on.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Config file; defaults to <repo>/magi.toml.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Parallel implementations (`--candidates` is a deprecated alias).
    #[arg(short = 'c', long, alias = "candidates")]
    implementers: Option<usize>,
    /// Independent judges.
    #[arg(short = 'j', long)]
    judges: Option<usize>,
    /// Review + fix rounds before giving up.
    #[arg(long)]
    review_rounds: Option<usize>,
    /// What to do with the winning branch.
    #[arg(long, value_enum)]
    merge: Option<MergeArg>,
    /// Cargo build output policy. Defaults to the repository setting.
    #[arg(long, value_enum)]
    build_cache: Option<BuildCache>,
    /// Seed for label assignment, to reproduce a run.
    #[arg(long)]
    seed: Option<u64>,
    /// Prepare and print the plan without spending an agent call.
    #[arg(long)]
    dry_run: bool,
    /// Start even though the instruction names a branch, commit or pull
    /// request that unfinished work already owns.
    #[arg(long)]
    force: bool,
    /// Run an existing queue task instead of filing a new one.
    #[arg(long, value_name = "TASK_ID")]
    task: Option<String>,
}

impl RunOpts {
    /// Combines the flags clap captured on each side of a literal "rm" that
    /// turned out to be prose. Only one side is ever populated in practice —
    /// a flag is either before "rm" or after it — so preferring `self` is an
    /// arbitrary but harmless tie-break for the case of a flag on both sides.
    fn merge(self, other: Self) -> Result<Self> {
        anyhow::ensure!(
            self.sources.start_from.is_none() || other.sources.start_from.is_none(),
            "--start-from may be supplied only once"
        );
        Ok(Self {
            sources: SourceArgs {
                start_from: self.sources.start_from.or(other.sources.start_from),
                pick_commit: [other.sources.pick_commit, self.sources.pick_commit].concat(),
            },
            repo: self.repo.or(other.repo),
            config: self.config.or(other.config),
            implementers: self.implementers.or(other.implementers),
            judges: self.judges.or(other.judges),
            review_rounds: self.review_rounds.or(other.review_rounds),
            merge: self.merge.or(other.merge),
            build_cache: self.build_cache.or(other.build_cache),
            seed: self.seed.or(other.seed),
            dry_run: self.dry_run || other.dry_run,
            force: self.force || other.force,
            task: self.task.or(other.task),
        })
    }
}

/// Operations on recorded runs.
#[derive(Debug, Subcommand)]
enum RunCmd {
    /// Delete a recorded run.
    ///
    /// Takes every remaining word, not just one: clap commits to this
    /// subcommand as soon as it sees the literal token "rm", so an
    /// instruction that happens to start with "rm" (`magi run rm the dead
    /// code`) must still parse here rather than erroring out. Dispatch tells
    /// the two apart by word count — exactly one word is a run id, more than
    /// one is free-text instruction that starts with "rm".
    Rm {
        /// Run id or unambiguous prefix/suffix.
        #[arg(required = true)]
        id: Vec<String>,
        #[command(flatten)]
        opts: Box<RunOpts>,
    },
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Validate and display archived checkout evidence, or restore it for inspection.
    SourceEvidence {
        /// Immutable archive directory from the run's eviction record.
        evidence: PathBuf,
        /// Create a new inspection repository; never changes run/public authority.
        #[arg(long)]
        restore: Option<PathBuf>,
    },
    /// Run a competition for one task.
    ///
    /// Every run is a task: this files one in the queue (like `magi task add`)
    /// and prints its id; open it with `magi task show <id>`. When a `magi
    /// serve` / `magi web` loop is alive the task is filed urgent and that
    /// loop runs it - this command follows it and exits with its outcome.
    /// Otherwise an independent worker runs it and this command follows its
    /// outcome. Exiting this command does not terminate the execution.
    Run {
        #[command(subcommand)]
        command: Option<RunCmd>,
        /// The task. Omit when using --file, --issue, or --resume.
        instruction: Vec<String>,
        /// Read the task from a file.
        #[arg(long, conflicts_with = "instruction")]
        file: Option<PathBuf>,
        /// Read the task from a GitHub issue via `gh`.
        #[arg(long, conflicts_with_all = ["instruction", "file"])]
        issue: Option<u64>,
        /// Continue an interrupted run.
        /// Uses the saved build-cache mode; --build-cache cannot override it.
        #[arg(long, value_name = "RUN_ID", conflicts_with_all = ["instruction", "file", "issue", "build_cache"])]
        resume: Option<String>,
        /// Synchronize the retained winner to the fetched base, then hold without verification.
        #[arg(long, requires = "resume", conflicts_with = "dry_run")]
        sync_base_only: bool,
        #[command(flatten)]
        opts: RunOpts,
    },
    /// Run only the review + verification + gate loop, on work that already
    /// exists on a branch. Nothing competes: no implementation, no judging, no
    /// vote. This is the cheap half of the graph, for hand-written changes.
    ///
    /// Like `magi run`, this files a task first (its id is printed; open it
    /// with `magi task show <id>`), then follows an independent worker. A live
    /// scheduler receives it as urgent; otherwise a standalone worker owns it.
    Review {
        /// Branch holding the work to review.
        branch: String,
        /// Repository to work on.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Config file; defaults to <repo>/magi.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Parallel implementations (`--candidates` is a deprecated alias).
        #[arg(short = 'c', long, alias = "candidates")]
        implementers: Option<usize>,
        /// Reviewers per round.
        #[arg(long)]
        reviewers: Option<usize>,
        /// Review + fix rounds before giving up.
        #[arg(long)]
        review_rounds: Option<usize>,
        /// What to do with the branch once it is clean.
        #[arg(long, value_enum)]
        merge: Option<MergeArg>,
        /// Cargo build output policy. Defaults to the repository setting.
        #[arg(long, value_enum)]
        build_cache: Option<BuildCache>,
        /// Review even though an unfinished task or run already owns this
        /// branch.
        #[arg(long)]
        force: bool,
        /// Run an existing queue task instead of filing a new one.
        #[arg(long, value_name = "TASK_ID")]
        task: Option<String>,
    },
    /// Route specific, already-recorded review findings from a saved run to
    /// a fixer, for a targeted fix on the same branch — never a re-review or
    /// a new competition. Only meaningful on a `ready` or `blocked` run
    /// whose review has already concluded; a run still in progress should
    /// simply be resumed with `magi run --resume`.
    ///
    /// A committed fix opens a fresh, cheap review-only run on the same
    /// branch to re-verify it (the same machinery `magi review` uses), gated
    /// by the same human merge approval as any other run — this never
    /// bypasses it. Findings not named here are left untouched; a reviewer's
    /// recorded severity and vote are never rewritten, only added to.
    Fix {
        /// Run id or unambiguous prefix/suffix whose saved review holds the
        /// findings.
        run: String,
        /// Finding id to route to the fixer, e.g. `R2-1-3`; repeat for more
        /// than one.
        #[arg(short = 'f', long = "finding", required = true)]
        finding: Vec<String>,
        /// Why this fix is being requested now — kept as part of the
        /// permanent record, alongside each finding's original severity,
        /// vote, and round.
        #[arg(long)]
        reason: String,
        /// Proceed even though the branch has moved since a selected
        /// finding's own round — the fixer is told which findings are stale
        /// and against which commit.
        #[arg(long)]
        allow_stale: bool,
    },
    /// Inspect an empty legacy review reservation; --apply records a verified
    /// startup failure without resuming the task or changing its approvals.
    ReconcileStartup {
        /// JSON attribution and the operator-reviewed refusal log excerpt.
        #[arg(long)]
        evidence: PathBuf,
        /// Apply the audited repair; by default only validate and print the plan.
        #[arg(long)]
        apply: bool,
    },
    /// List recorded runs.
    List {
        /// How many to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show one run in full. Defaults to the most recent.
    Show {
        /// Run id or unambiguous prefix/suffix.
        id: Option<String>,
        /// Print the raw state file instead.
        #[arg(long)]
        json: bool,
    },
    /// Open the observation deck: every run, live, in one screen. This is what
    /// bare `magi` does on a terminal.
    Tui,
    /// Aggregate win rates, reviewer precision, and verification yield.
    Stats {
        /// Narrow the report to one repository, resolved the same way
        /// `--repo` is resolved for `task add` (a path, or an `owner/repo`
        /// name against `[repos] roots`). When that fails, falls back once
        /// to a name match against repositories recorded in run history — a
        /// checkout may have moved or been deleted since its runs completed,
        /// and the history should stay filterable regardless. Omit this flag
        /// entirely for the aggregate report across every repository; no
        /// discovery fallback runs in that case, so a bare `magi stats`
        /// never silently narrows itself to whatever repository `cwd`
        /// happens to be in.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Include agents that are no longer in the current config roster
        /// (hidden by default).
        #[arg(long)]
        all: bool,
    },
    /// Remove a run's worktrees and branches.
    Fold {
        /// Run id. Plain cleanup defaults to the most recent run. An explicit
        /// id is required for --merged, --override-recovery-retention and
        /// archived-seat inspection/restoration; these never guess the run.
        id: Option<String>,
        /// Also drop the winner's worktree and branch.
        #[arg(long)]
        all: bool,
        /// Override only recovery-lineage/source retention for this explicit run.
        /// Requires a finished, non-resumable run and proven stopped driver.
        /// Source evidence is archived before deletion; all other safety checks
        /// remain enabled. --all still selects the winner, not multiple runs.
        #[arg(long, requires = "id", conflicts_with_all = ["merged", "repair_prs", "show_seats", "restore_seat"])]
        override_recovery_retention: bool,
        /// Correct a run stuck on a failed automatic merge: the operator (or
        /// an agent on their behalf) created and merged the pull request by
        /// hand, and this is its URL. Requires an explicit run id (no
        /// "most recent run" fallback - this rewrites `status`/`merge`, not
        /// just worktrees) and is verified against the forge before anything
        /// is written: a URL that is not actually merged refuses rather than
        /// guesses, and a URL whose repository does not match the run's own
        /// recorded repository refuses too. Only then does `status` and the
        /// `merge` section get rewritten to match, exactly as the automatic
        /// land loop would have written them itself.
        #[arg(long, value_name = "PR_URL", requires = "id")]
        merged: Option<String>,
        /// Repair run records that froze an `open` pull request: for every
        /// finished run still recording one, ask the forge, and rewrite the
        /// merged / closed ones (a run that was handed over or left blocked
        /// while another run landed the pull request never learns of it). A
        /// pull request still open, or one the forge cannot be asked about, is
        /// left untouched. Safe to repeat; the daemon's janitor does a bounded
        /// version of the same pass on its own.
        #[arg(long, conflicts_with_all = ["id", "all", "merged"])]
        repair_prs: bool,
        /// List validated archived seat heads, trees and patch sizes.
        #[arg(long, requires = "id", conflicts_with_all = ["all", "merged", "restore_seat", "repair_prs"])]
        show_seats: bool,
        /// Restore an archived head to a new independent inspection repository.
        #[arg(long, value_name = "HEAD", requires_all = ["id", "dest"], conflicts_with_all = ["all", "merged", "repair_prs"])]
        restore_seat: Option<String>,
        /// New destination for --restore-seat; must not already exist.
        #[arg(long, value_name = "PATH", requires = "restore_seat")]
        dest: Option<PathBuf>,
    },
    /// Inspect and shrink the shared build cache.
    ///
    /// `CARGO_TARGET_DIR` is read back out of the rendered verify commands in
    /// the repository's magi.toml, so `magi cache` in a repository whose
    /// config sets none has nothing to show.
    Cache {
        /// The cache is pruned automatically once a day's work overgrows it
        /// only when the overflow is real.
        #[command(subcommand)]
        command: CacheCmd,
    },
    /// Read, file, and hold work in the queue that `magi serve` drains.
    ///
    /// This is the surface an agent uses too: an implementer that spots
    /// something worth doing but out of scope runs `magi task add`, and the
    /// task is attributed to its run rather than to a passing human.
    Task {
        /// What to do with the queue.
        #[command(subcommand)]
        command: TaskCmd,
    },
    /// Inspect standing chats, send external messages, or report from a task seat.
    Talk {
        /// What to do with the conversation.
        #[command(subcommand)]
        command: TalkCmd,
    },
    /// Dispatch queued work to independent execution workers.
    ///
    /// Restarting the scheduler does not stop workers already running. Ordinary
    /// execution slots follow `[daemon] max_concurrent_runs`; urgent work keeps
    /// its separate bounded slot.
    Serve {
        /// Repository used by tasks that name none.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Config file; defaults to <repo>/magi.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Seconds between queue polls.
        #[arg(long, default_value_t = 5)]
        poll: u64,
        /// Attempts a task gets before it is held for a human.
        #[arg(long, default_value_t = 2)]
        max_attempts: usize,
        /// Drain what is runnable now, then stop.
        #[arg(long)]
        once: bool,
        /// What to do with each winning branch.
        #[arg(long, value_enum)]
        merge: Option<MergeArg>,
    },
    /// Serve the phone UI: the same runs and queue, from a browser.
    ///
    /// There is no authentication. The default bind is the machine's Tailscale
    /// address precisely so the tailnet is the boundary; it is not a mistake
    /// that this does not listen on 0.0.0.0.
    Web {
        /// `auto` for the Tailscale address, or an explicit IP.
        #[arg(long, default_value_t = web::Bind::Auto)]
        bind: web::Bind,
        /// Port to listen on.
        #[arg(long, default_value_t = web::DEFAULT_PORT)]
        port: u16,
        /// Repository used by tasks filed without one.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// What each winning branch should become.
        ///
        /// Passed to the independent queue scheduler started from the phone.
        #[arg(long, value_enum)]
        merge: Option<MergeArg>,
    },
    /// List local repositories found under `[repos] roots`.
    Repos {
        /// Re-scan rather than trust anything cached. The CLI keeps no cache
        /// between invocations, so this only matters for symmetry with
        /// `GET /api/repos?refresh=1` - every `magi repos` already scans
        /// fresh.
        #[arg(long)]
        refresh: bool,
    },
    /// Post a task decision as free text to its chat, without waiting.
    /// Legacy non-task questions retain the wait/thread/choice workflow.
    ///
    /// The owner may talk back instead of answering, in which case this
    /// returns with their words on stdout and exit code 0 rather than
    /// blocking forever or failing (see [`ask::Wait::Replied`]). `--thread`
    /// is how the same agent picks the conversation back up: it appends
    /// `--summary` (`--detail` too, if given) to the question's thread as
    /// this agent's own turn and waits again, rather than filing a new
    /// question the owner would have no context for.
    ///
    /// A single call never blocks longer than [`ask::Wait::Pending`] allows -
    /// see that variant for why. `--wait` is how a call picks a still-open
    /// wait back up without adding anything to it, once that slice has run
    /// out.
    Ask {
        /// One-line question, or - with `--thread` - this agent's reply. Not
        /// given with `--wait`, which has nothing new to say.
        #[arg(
            long,
            required_unless_present_any = ["wait", "settle"],
            conflicts_with_all = ["wait", "settle"]
        )]
        summary: Option<String>,
        /// Longer explanation, markdown. Reads stdin when omitted.
        #[arg(long, conflicts_with = "wait")]
        detail: Option<String>,
        /// Stable task-inquiry occurrence ID for retrying the same post.
        /// Omit to create a new inquiry on each invocation.
        #[arg(long, conflicts_with_all = ["wait", "thread", "settle"])]
        request: Option<String>,
        /// An answer to offer; repeat for more. Omit for a free-text reply.
        ///
        /// With `--thread`, replaces the question's choices wholesale rather
        /// than adding to them - asking back is usually exactly the moment the
        /// right choices change, and a caller that wants the old set kept can
        /// just repeat it.
        #[arg(long = "choice", conflicts_with = "wait")]
        choices: Vec<String>,
        /// Have the daemon act when a choice is answered:
        /// `<choice>=resume[:<run>]`, `<choice>=requeue`, `<choice>=hold` or `<choice>=done`.
        /// Named maintenance actions also accept `<choice>=<typed action JSON>`.
        /// The choice must be one of the `--choice` values, matched exactly;
        /// `resume` without a run means this run (`MAGI_RUN`). The daemon acts
        /// on the task that owns the run - resuming a run, requeuing the task
        /// as a fresh competition, or closing it - and never guesses from the
        /// answer's wording. With `--thread`, replaces the earlier actions.
        #[arg(long = "action", conflicts_with = "wait")]
        actions: Vec<String>,
        /// Seconds until the question's answer_timeout is reached. Defaults
        /// to the config's answer_timeout. Each call still only blocks for one
        /// slice of it - see the command's own doc. Recorded on the question
        /// itself when it is first filed, so a later `--wait` enforces this
        /// number regardless of what `--timeout` (or the config) says by
        /// then; this flag only matters again for a question filed before
        /// that recording existed.
        #[arg(long)]
        timeout: Option<u64>,
        /// An HTML page to show with the question: a diff, a table, images.
        ///
        /// Rendered in a sandbox with no JavaScript and no network access, so
        /// inline the CSS and reference assets by bare filename.
        #[arg(long, conflicts_with = "wait")]
        panel: Option<PathBuf>,
        /// A file the panel references, copied in beside it; repeat for more.
        #[arg(long = "asset", requires = "panel")]
        assets: Vec<PathBuf>,
        /// Repository whose config supplies the default answer timeout.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Reply to an open question of this run's instead of asking a new
        /// one: id or unambiguous prefix/suffix. Refused for a question this
        /// run did not ask, or one already answered or abandoned.
        #[arg(long, conflicts_with = "wait")]
        thread: Option<String>,
        /// Resume waiting on an open question of this run's, id or
        /// unambiguous prefix/suffix, without filing a reply: for picking a
        /// wait back up once its slice has run out (see
        /// [`ask::Wait::Pending`]), in a fresh process the tool timeout that
        /// killed the last one has never seen. Same ownership rule as
        /// `--thread` - refused for a question this run did not ask.
        #[arg(long, conflicts_with = "settle")]
        wait: Option<String>,
        /// For a question's deputy only: record the option the owner's own
        /// words decided. Takes the question id; give the decided option as
        /// the single `--choice`. Refused unless this is that question's
        /// deputy seat and the option was offered. Nothing is applied here -
        /// the daemon acts on the recorded answer exactly as it does for one
        /// tapped on the phone.
        #[arg(long)]
        settle: Option<String>,
        /// Your own report on a `--settle`, shown to the owner under the
        /// "Settled as" line: what you did besides recording the choice (task
        /// ids filed) and which of their requests you could not carry out.
        /// It is your claim; magi does not check it.
        #[arg(long, requires = "settle")]
        note: Option<String>,
    },
    /// Answer a question an agent is waiting on, or ask it back.
    Answer {
        /// Question id or unambiguous prefix/suffix. Omit for the oldest open one.
        id: Option<String>,
        /// The answer: an offered label, supported internal action alias, or free text.
        #[arg(long, conflicts_with_all = ["list", "say", "ask_chat"])]
        reply: Option<String>,
        /// The literal replacement title for a publication decision's `use my text`.
        #[arg(long, requires = "reply")]
        title: Option<String>,
        /// Record the owner's alternative as a note and end consultation only; the question stays open.
        #[arg(long, conflicts_with_all = ["reply", "say", "ask_chat", "list"])]
        reply_other: Option<String>,
        /// Speak back without deciding: a clarifying question, a request for
        /// more context. The run stays parked; the agent picks the
        /// conversation back up with `magi ask --thread`. Exclusive with
        /// `--reply` - a question is either answered or asked back, not both
        /// at once, and the terminal has the same choice the phone's "Send"
        /// box does.
        #[arg(long, conflicts_with_all = ["list", "reply", "ask_chat"])]
        say: Option<String>,
        /// Hand the question to the chat conversation its task came from; the
        /// chat agent answers it or puts the decision to you there. The
        /// question stays open. Exclusive with `--reply` and `--say`.
        #[arg(long, conflicts_with_all = ["list", "reply", "say"])]
        ask_chat: bool,
        /// Show the open questions and stop.
        #[arg(long)]
        list: bool,
    },
    /// Check the environment and the resolved roster.
    Doctor {
        /// Repository to inspect.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Config file; defaults to <repo>/magi.toml.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Write a starter magi.toml.
    Init {
        /// Where to write it.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Print a shell completion script.
    Completion {
        /// Target shell.
        shell: Shell,
    },
    /// Run one durable internal worker reservation.
    #[command(name = "__worker", hide = true)]
    Worker {
        /// State directory containing the reservation.
        #[arg(long)]
        home: PathBuf,
        /// Full worker reservation identifier.
        id: String,
    },
    /// Update the magi binary from GitHub releases.
    SelfUpdate {
        /// Only report whether an update exists.
        #[arg(long)]
        check_only: bool,
        /// Install without asking.
        #[arg(long)]
        yes: bool,
    },
}

/// Operations on a chat conversation.
#[derive(Debug, Subcommand)]
enum TalkCmd {
    /// List standing conversations and their current availability.
    List {
        /// Print machine-readable JSON on one line.
        #[arg(long)]
        json: bool,
    },
    /// 会話履歴を読む。--after なしでは最新の --limit 件を返す。
    History {
        /// Conversation id or unambiguous prefix.
        id: String,
        /// Cursor returned by an earlier history response.
        #[arg(long)]
        after: Option<String>,
        /// 最大メッセージ数 (1..=500)。--after 指定時はカーソルの次から取得する。
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print machine-readable JSON on one line.
        #[arg(long)]
        json: bool,
    },
    /// Submit an external message once; persist the request ID before calling.
    Send {
        /// Conversation id or unambiguous prefix.
        id: String,
        /// Stable caller-generated request ID; never replace after a timeout.
        #[arg(long)]
        request: String,
        /// Self-reported display label, not an authenticated identity.
        #[arg(long)]
        sender: String,
        /// Message text, or - to read all of stdin, preserving line breaks.
        #[arg(value_name = "TEXT|-")]
        text: String,
        /// Print machine-readable JSON on one line.
        #[arg(long)]
        json: bool,
    },
    /// Submit an owner request from the trusted local terminal, not a magi seat.
    #[command(
        long_about = "Submit an actual owner request (including an explicitly delegated send) to an existing chat from the owner's trusted local terminal and private MAGI_HOME. This trusts the OS account, not a sender label. Save the full Chat ID, request ID and exact text before sending; after a lost response, use talk reply --request with that ID. A reply is not proof that a Goal or another effect succeeded."
    )]
    SendOwner {
        /// Full conversation ID from talk list.
        id: String,
        /// Stable caller-generated request ID scoped to this MAGI_HOME.
        #[arg(long)]
        request: String,
        /// Owner request text, or - to read all of stdin.
        #[arg(value_name = "TEXT|-")]
        text: String,
        /// Print machine-readable JSON on one line.
        #[arg(long)]
        json: bool,
    },
    /// Stop a Goal of any conversation, open or closed, from the owner's terminal.
    #[command(
        long_about = "Stop one saved Goal of an existing chat on the owner's authority, with the owner's private MAGI_HOME. Usable from the owner's terminal or a chat seat acting on an owner request; refused inside task seats and workers. Idempotent: an already stopped Goal is reported, not changed. Goal ids are shown in the chat view; a wrong id is answered with the ids that chat has."
    )]
    GoalStop {
        /// Full conversation ID from talk list.
        id: String,
        /// Exact saved Goal identity.
        goal: String,
        /// Why the Goal is stopped.
        #[arg(long)]
        reason: String,
    },
    /// Observe an exact CLI submission and any saved Goal authorizations.
    Reply {
        /// Conversation id or unambiguous prefix.
        id: String,
        /// Request ID originally supplied to send or send-owner.
        #[arg(long)]
        request: String,
        /// Maximum seconds to wait; zero queries the current state.
        #[arg(long, default_value_t = 0)]
        wait: u64,
        /// Print machine-readable JSON on one line.
        #[arg(long)]
        json: bool,
    },
    /// Append a message to a conversation's transcript without starting a turn.
    ///
    /// Only for an agent seat (`MAGI_RUN` / `MAGI_NODE`) working on a task that
    /// this very conversation filed. The chat agent sees the message in its
    /// next turn; nobody is woken up.
    Post {
        /// Conversation id or unambiguous prefix.
        talk_id: String,
        /// What to say.
        message: String,
    },
}

/// Direct control of this chat's own tasks and runs (standing chat seat only).
#[derive(Debug, Subcommand)]
enum ControlCmd {
    /// Establish or manage durable owner-authorized follow-through.
    Goal {
        #[command(subcommand)]
        command: magi::chat_goal::Command,
    },
    /// Reopen unfinished, mistakenly completed work on hold without starting it.
    Reopen {
        id: String,
        #[arg(long)]
        reason: String,
    },
    /// Reassign an idle task; keep history and start future work in the selected repository.
    Reassign {
        /// Task id or unambiguous prefix.
        id: String,
        /// Path, owner/repo, or unique short name (same selectors as task add).
        #[arg(long)]
        repo: PathBuf,
    },

    /// Grant bounded repair on explicit owner request. An automatic recovery-budget hold needs no release.
    GrantRepair {
        #[command(flatten)]
        request: magi::repair_budget::Request,
    },
    /// Reconcile an unimported repair receipt against its original owner answer.
    ReconcileRepairGrant {
        #[command(flatten)]
        request: magi::repair_budget::reconcile::Request,
    },
    /// Reconcile an uncertain task-local effect without replaying it.
    ReconcileDecision { inquiry: String },
    /// Explicitly confirm no effect remains, including accepted legacy choices.
    SettleDecision {
        inquiry: String,
        /// Owner's reason; reading or delivery never settles a decision.
        #[arg(long)]
        reason: String,
        /// Existing active replacement inquiry in this task chat.
        #[arg(long)]
        replacement: Option<String>,
    },
    /// Close unanswered decisions for finished or missing tasks across chats.
    SettleStaleDecisions {
        /// Owner's reason; no answer or task operation will be executed.
        #[arg(long)]
        reason: String,
    },
    /// Explicitly retire a closed unmerged PR after a settled repair and select a new implementer.
    RetireClosedPr {
        id: String,
        #[arg(long)]
        run: String,
        #[arg(long)]
        pr: String,
        #[arg(long)]
        head: String,
        #[arg(long)]
        decision_id: String,
        #[arg(long)]
        agent: String,
    },
    /// Merge a PR at the head read from the forge when the owner asks.
    MergePr {
        repo: String,
        number: u64,
        #[arg(long)]
        head: String,
        #[arg(long)]
        request: String,
    },
    /// Adopt the task's revised instruction into its retained run and open PR, then queue one bounded repair and fresh review.
    AdoptInstruction {
        /// Full retained run ID; must still be its task's latest execution.
        run: String,
        /// Unique request ID; repeat the same ID and arguments after interruption.
        #[arg(long)]
        request: String,
        /// Full 40-character HEAD SHA verified on the retained worktree, public branch and open PR.
        #[arg(long)]
        head: String,
    },
    /// Queue a stopped, blocked or parked run (does not recover exhausted base movement).
    Resume {
        /// Full run id.
        run: String,
        /// Synchronize the retained winner to the fetched base, then hold without verification.
        #[arg(long)]
        sync_base_only: bool,
    },
    /// Hold a task for the owner.
    Hold {
        /// Task id or unambiguous prefix.
        id: String,
        /// Why.
        #[arg(trailing_var_arg = true)]
        reason: Vec<String>,
    },
    /// Release a held task back into the queue.
    Release {
        /// Task id or unambiguous prefix.
        id: String,
    },
    /// Replace a queued or held task's instruction and queue it again.
    Retry {
        /// Task id or unambiguous prefix.
        id: String,
        /// New one-line title. Defaults to the first line of the instruction.
        #[arg(long)]
        title: Option<String>,
        /// Read the new instruction from a file instead of the arguments.
        #[arg(long)]
        file: Option<PathBuf>,
        /// The new instruction.
        #[arg(trailing_var_arg = true)]
        instruction: Vec<String>,
    },
    /// Rerun the failed checks of the pull request a run opened, once per request.
    RerunChecks {
        /// Full run id.
        run: String,
        /// Unique request id; reuse it when delivery is uncertain.
        #[arg(long)]
        request: String,
        /// Observed pull request head commit.
        #[arg(long)]
        head: String,
        /// Failed workflow run ids (repeatable, at most twenty).
        #[arg(long = "workflow", required = true)]
        workflows: Vec<String>,
    },
    /// Record a decision routed to this chat.
    Decide {
        /// Question id from the automatic message.
        question: String,
        /// Operation to record from the owner’s free-text request.
        choice: String,
        /// Literal replacement title for a publication decision's `use my text` choice.
        #[arg(long)]
        title: Option<String>,
    },
    /// Plan or apply retention reconciliation for a task.
    ReconcileRetention {
        id: String,
        #[arg(long)]
        authority_run: String,
        #[arg(long)]
        apply: Option<String>,
    },
    /// Abandon a run whose driver is proven gone.
    Abandon {
        /// Full run id.
        run: String,
    },
}

#[derive(Debug, Default, clap::Args)]
struct StandingArgs {
    /// Recover only this reported task under machine-layer standing authorization.
    #[arg(long, requires = "evidence")]
    standing_task: Option<String>,
    /// What the chat verified and why it justifies this recovery.
    #[arg(long, requires = "standing_task")]
    evidence: Option<String>,
}

impl StandingArgs {
    fn wrap(self, operation: magi::chat_control::Operation) -> magi::chat_control::Operation {
        match (self.standing_task, self.evidence) {
            (Some(task), Some(evidence)) => magi::chat_control::Operation::Standing {
                task,
                evidence,
                command: Box::new(operation),
            },
            _ => operation,
        }
    }
}

/// Operations on the queue.
#[derive(Debug, Subcommand)]
enum TaskCmd {
    /// Reassign an idle task; keep history and start future work in the selected repository.
    Reassign {
        /// Task id or unambiguous prefix.
        id: String,
        /// Path, owner/repo, or unique short name (same selectors as task add).
        #[arg(long)]
        repo: PathBuf,
    },

    /// Reconcile an unimported receipt without issuing another repair grant.
    ReconcileRepairGrant {
        #[command(flatten)]
        request: magi::repair_budget::reconcile::Request,
    },
    /// Inspect stopped base evidence and current retained Git state without mutation.
    InspectBaseStop {
        /// Owning task id or unambiguous prefix.
        task: String,
        /// Exact retained run id.
        #[arg(long)]
        run: String,
    },
    /// Queue bounded repair of the exact stopped run. No release is needed for an automatic recovery-budget hold.
    GrantRepair {
        #[command(flatten)]
        request: magi::repair_budget::Request,
    },
    /// Reassign, resume, hold, release, retry, rerun checks, decide or abandon tasks
    /// and runs. Only the standing chat seat (`MAGI_NODE=chat`, `MAGI_RUN` =
    /// an open conversation) may use it.
    /// Direct PR merges require the current forge head SHA.
    Control {
        /// Link this effect to an inquiry in the task's Pending decisions list.
        #[arg(long)]
        decision: Option<String>,
        #[command(flatten)]
        standing: StandingArgs,
        /// What to do.
        #[command(subcommand)]
        op: ControlCmd,
    },
    /// File a task. Text as arguments, or --file, or --issue, or on stdin.
    Add {
        #[command(flatten)]
        standing: StandingArgs,
        #[command(flatten)]
        sources: SourceArgs,
        /// The task text.
        #[arg(value_name = "TASK", trailing_var_arg = true)]
        instruction: Vec<String>,
        /// Read the task from a file.
        #[arg(long, conflicts_with_all = ["instruction", "issue"])]
        file: Option<PathBuf>,
        /// Read the task from a GitHub issue via `gh`.
        #[arg(long, conflicts_with_all = ["instruction", "file"])]
        issue: Option<u64>,
        /// One-line summary. Defaults to the first meaningful line.
        #[arg(long)]
        title: Option<String>,
        /// Higher runs first.
        #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
        priority: i32,
        /// Repository the task applies to.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Investigation only: completion requires recorded findings, not a merge.
        #[arg(long)]
        investigation: bool,
        /// File the task already held, with this reason, so it cannot run
        /// before someone releases it - for work that waits on something (a
        /// pull request that has not merged yet). Held by hand, so only
        /// `magi task release` lets it run.
        #[arg(long, value_name = "REASON")]
        hold: Option<String>,
        /// Parallel implementations (`--candidates` is a deprecated alias).
        #[arg(long, alias = "candidates")]
        implementers: Option<usize>,
        /// Cargo build output policy. Without an override, immediate and urgent tasks isolate.
        #[arg(long, value_enum)]
        build_cache: Option<BuildCache>,
        /// Run this task alone: one implementer, straight into review, rather
        /// than the usual multi-candidate competition. For work whose design
        /// is already settled and only needs building - the shape a standing
        /// chat's `magi task add --solo` files.
        #[arg(long)]
        solo: bool,
        /// Dispatch this task on the next poll through an extra, one-shot
        /// concurrency slot, alongside whatever `magi serve` is already
        /// running - never instead of it, and without pausing or otherwise
        /// touching the run already in flight. For work that genuinely
        /// cannot wait for `[daemon] max_concurrent_runs` to free up, not a
        /// way to raise that setting: a second `--urgent` task queues behind
        /// the first on this same one-shot slot rather than opening a third
        /// run.
        #[arg(long)]
        urgent: bool,
        /// Owner-only: dispatch this task on the next scheduler poll even when
        /// both ordinary and urgent lanes are full, without parking or
        /// cancelling existing workers. Stronger than `--urgent` and has no
        /// concurrency cap (may increase CPU, disk, and quota usage);
        /// non-concurrency gates (dependencies, holds, interrupt gate, quota
        /// cooldown, disk admission, repository coordination, resource waits,
        /// and merge approvals) still apply. Independent of `--urgent`.
        #[arg(long)]
        immediate: bool,
        /// Durable idempotency key required when filing `--immediate` from an
        /// explicit owner chat turn over the authenticated control channel.
        /// Reuse the exact same ID and arguments after an uncertain result;
        /// never reuse with changed arguments or repository.
        #[arg(long, requires = "immediate")]
        request: Option<String>,
        /// Attach a file (typically a screenshot). Repeatable. Copied into the
        /// task's own storage, so it outlives the original; the implementer is
        /// handed its absolute path and told to open images first.
        #[arg(long = "attach", value_name = "PATH")]
        attach: Vec<PathBuf>,
        /// File even though the text names a branch, commit or pull request
        /// that an unfinished task, run or open PR already owns.
        #[arg(long)]
        force: bool,
        /// Print the filed task as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Replace source inputs on a queued/held task before implementation starts.
    Sources {
        id: String,
        #[command(flatten)]
        sources: SourceArgs,
        /// Explicitly select no source imports (also disables legacy inferred imports).
        #[arg(long, conflicts_with_all = ["start_from", "pick_commit"])]
        clear: bool,
    },
    /// List the queue.
    List {
        /// Include finished and held tasks.
        #[arg(long)]
        all: bool,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Show one task in full.
    Show {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Print the raw task file instead.
        #[arg(long)]
        json: bool,
    },
    /// Wait until a task is over or needs somebody, then report it. Read-only.
    ///
    /// Ends when the task is `done`, `held` (and magi will not resume it by
    /// itself), `blocked` behind tasks nothing will run, `removed`, or when the
    /// owner has an open `decision` to make about it. Retries magi makes by
    /// itself do not end the wait. `outdated` means magi was updated during the
    /// wait: wait again. Every reported status, `timeout` included,
    /// exits 0: read `status`, not the exit code.
    Wait {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Give up after this many seconds and report `timeout`; zero reports
        /// the current state at once. Without it the wait has no limit.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Print machine-readable JSON on one line.
        #[arg(long)]
        json: bool,
    },
    /// Take a task out of the loop's reach, keeping it on disk.
    Hold {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// What this is waiting on. The queue cannot express a dependency
        /// between two tasks, so when a hold is really "wait for that other
        /// task first", this is the only place that reason survives.
        #[arg(value_name = "REASON", trailing_var_arg = true)]
        reason: Vec<String>,
    },
    /// Stop a task and leave it held ("stopped by the owner"), never retried
    /// automatically. A running task finishes the node it is on and parks at
    /// the next boundary; nothing is killed and its work stays on disk.
    /// `magi task release` resumes it.
    Stop {
        /// Task id or unambiguous prefix/suffix.
        id: String,
    },
    /// Put a held or finished task back in line, attempts reset.
    Release {
        /// Task id or unambiguous prefix/suffix.
        id: String,
    },
    /// Plan or explicitly approve bounded retirement of provably empty retained attempts.
    ReconcileRetention {
        id: String,
        #[arg(long)]
        authority_run: String,
        /// Apply exactly this saved plan; omit to save a plan without retiring anything.
        #[arg(long)]
        apply: Option<String>,
    },
    /// Recover an existing task PR with an explicit source and delivery disposition.
    RecoverPr {
        id: String,
        #[arg(long, required_unless_present = "retire_closed_run")]
        pr: Option<String>,
        #[arg(long, required_unless_present = "retire_closed_run")]
        head: Option<String>,
        /// Explicit delivery or local-review contract (replaces inherited merge mode).
        #[arg(long, value_enum, required_unless_present = "retire_closed_run")]
        disposition: Option<magi::pr_recovery::Disposition>,
        /// Retire the obsolete closed delivery owner of an already selected PR.
        #[arg(long, requires = "cancelled_decision", conflicts_with_all = ["pr", "head", "disposition", "source_head", "source_run", "config"])]
        retire_closed_run: Option<String>,
        /// Exact native inquiry explicitly cancelled with settle-decision.
        #[arg(long, requires = "retire_closed_run")]
        cancelled_decision: Option<String>,
        /// Full source commit containing the selected public implementation and reviewed fixes.
        #[arg(long)]
        source_head: Option<String>,
        /// Retained run proving the selected source's launcher-generated rebase.
        #[arg(long, requires = "source_head")]
        source_run: Option<String>,
        /// Complete configuration replacement, following the usual --config semantics.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Change a queued or held task's implementers (1 = Solo; old work may restart).
    Implementers {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Number of implementers (1..=3).
        count: u8,
    },
    /// Change a queued or held task's build cache policy for new runs.
    BuildCache {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Use shared or isolated outputs, or clear the task override.
        #[arg(value_enum)]
        mode: BuildCacheArg,
    },
    /// Enable the single additional urgent slot for a queued or held task.
    Urgent {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Disable urgent instead of enabling it.
        #[arg(long)]
        clear: bool,
    },
    /// Owner-only: enable immediate execution (stronger than urgent; no concurrency cap)
    /// for an unclaimed queued or held task.
    Immediate {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Disable immediate instead of enabling it (preserves any saved urgent setting).
        #[arg(long)]
        clear: bool,
        /// Durable idempotency key; required (and only accepted) inside an owner chat turn.
        #[arg(long)]
        request: Option<String>,
    },
    /// Mark a task as an investigation: its result is a finding, not a change
    /// to land, so it may be `done` with nonblank findings and is exempt from
    /// the landing audit.
    Investigation {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Return the task to an ordinary change task.
        #[arg(long)]
        clear: bool,
    },
    /// Change how urgently a queued or held task should run next.
    ///
    /// Refused once the task is running: priority only affects which task the
    /// loop claims next, and a running task has already been claimed.
    Priority {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Higher runs first.
        #[arg(allow_negative_numbers = true)]
        priority: i32,
    },
    /// Ask `magi serve` to run this task ahead of whatever it already has in
    /// flight, once `[daemon] pause_for_interrupts` is on in that machine's
    /// config - off does nothing.
    ///
    /// Restricted to a queued or failed task, the same as `priority`: a
    /// running task has already been claimed, and nothing else waits for the
    /// loop's attention. The run already in flight is not killed - it is
    /// asked to park at its next safe boundary, so its own work is never
    /// thrown away - and resumes automatically once this task's own run
    /// finishes.
    Interrupt {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Clear the mark instead of setting it.
        #[arg(long)]
        clear: bool,
    },
    /// Replace a queued or held task's title and instruction wholesale.
    ///
    /// This is the alternative to deleting the task and filing it again: the
    /// id, `created_at`, who asked, and the run history all stay. Refused
    /// once the task is running or finished, so a run's recorded instruction
    /// can never end up disagreeing with what it actually read.
    Edit {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// The new task text. Text as arguments, or --file, or on stdin.
        #[arg(value_name = "TASK", trailing_var_arg = true)]
        instruction: Vec<String>,
        /// Read the new task text from a file.
        #[arg(long, conflicts_with = "instruction")]
        file: Option<PathBuf>,
        /// One-line summary. Defaults to the first meaningful line of the
        /// new instruction.
        #[arg(long)]
        title: Option<String>,
        /// Attach a file (typically a screenshot) to the task, keeping the
        /// ones it already has. Repeatable. With no new text given, only the
        /// attachments change: stdin is not read and the text and title stay.
        #[arg(long = "attach", value_name = "PATH")]
        attach: Vec<PathBuf>,
    },
    /// Mark a task finished, without running anything.
    ///
    /// For work that landed by a route the loop did not see: merged by hand,
    /// or a run whose merge succeeded while the run recorded a failure. The
    /// alternative was `release`, which puts the task back in line and pays
    /// for the whole competition again to redo something already in `main`.
    Done {
        /// Task id or unambiguous prefix/suffix.
        id: String,
        /// Explain why the task is being closed.
        #[arg(long)]
        reason: Option<String>,
        /// Nonblank findings required to complete an investigation.
        #[arg(long)]
        result: Option<String>,
        /// Explicitly close unmerged work; preserves runs and branches.
        #[arg(long)]
        discard: bool,
    },
    /// Delete a task.
    Rm {
        /// Task id or unambiguous prefix/suffix.
        id: String,
    },
    /// Walk every held task and act on `hold_source`: a machine hold whose
    /// cause has resolved is put back in line automatically, and anything
    /// else - an undecidable machine hold, a legacy record with no recorded
    /// source, or a manual hold sitting stale - gets a question filed for the
    /// operator instead. `magi serve` already runs this on every idle poll;
    /// this is the same pass, on demand, for a queue with no daemon watching
    /// it right now.
    Triage {
        /// Config file, applied to every task's own repository. Defaults to
        /// each task's own `magi.toml` discovery.
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

/// Operations on build outputs.
#[derive(Debug, Subcommand)]
enum CacheCmd {
    /// Print the repository's build cache mode and configured shared cache.
    Show {
        /// Repository, for the config that names the cache.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Config file; defaults to <repo>/magi.toml.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Clear a build cache and print how many bytes were freed.
    ///
    /// Clearing a cache removes derived outputs, not source code.
    /// Use `--path` for an isolated target. Its directory is retained.
    Clear {
        /// Repository, for the config that names the cache. Ignored when
        /// `--path` is given.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Config file; defaults to <repo>/magi.toml. Ignored when `--path`
        /// is given.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Clear a specific cache directory instead of the one the given
        /// repository's config currently names - a path `magi cache list`
        /// reports, for a cache no repository's `CARGO_TARGET_DIR` still
        /// points at (an old run's abandoned cache, or one from a config
        /// that has since changed). This is how an orphaned cache like an
        /// old run's `Temp\magi-land6` gets cleared without a repository to
        /// resolve it through.
        ///
        /// Refused unless the catalog actually registered this exact path:
        /// acting on whatever a human names here is fine, but falling back
        /// to guessing from a directory's name or place in `Temp` is exactly
        /// what this whole module exists to never do.
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// List every cache directory magi has ever leased, whether or not
    /// anything holds it right now.
    ///
    /// Unlike `show`/`clear`, this does not read a repository's `magi.toml` -
    /// it reads the durable catalog under the magi home, which is where a
    /// cache like an old run's abandoned `Temp\magi-land6` still shows up
    /// after its last borrower let go of it. Its own status line names why:
    /// `active` (a live owner still holds it), `reclaimable` (nobody does,
    /// safe to prune), or `unknown` (a lease file is present but unreadable -
    /// never assumed safe).
    List,
    /// Preview or apply pruning the configured cache down to its
    /// `[disk] cache_limit_bytes` cap.
    Prune {
        /// Repository, for the config that names the cache and its cap.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Config file; defaults to <repo>/magi.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Show what would be deleted without deleting it.
        ///
        /// A preview never takes the cache's lease - it only reads - so it
        /// cannot make a build in flight wait on it, and it cannot conflict
        /// with one either: a build finishing between a preview and a real
        /// prune can change what the real prune actually removes, and the
        /// preview says so.
        #[arg(long)]
        dry_run: bool,
    },
}

/// The OS default stack for a process's real main thread is small (about
/// 1 MiB on Windows) and fixed at link time, while this binary's `async fn`
/// call graph is not: `Runner::execute` alone walks a dozen graph nodes, and
/// `land`'s own watch loop nests several `.await`s deeper still. In a debug
/// build - no frame reuse across suspend points - the generator `dispatch`
/// compiles down to is sized for the largest path through all of it, and
/// that size sits close enough to the OS default that a change as small as
/// one more `Option<String>` field on an unrelated `Command` variant was
/// once enough to cross it and crash `magi run --resume` on a real run with
/// a native stack overflow - not a panic, nothing on stdout or stderr, just
/// gone (see `graph_cached_gate::a_cached_failed_gate_stays_blocked_and_does_not_run_again`,
/// which exercises exactly that resume path). Rather than keep the whole
/// call graph under whatever headroom happens to be left, the real work runs
/// on a thread whose stack size is set explicitly.
const STACK_SIZE: usize = 32 * 1024 * 1024;

fn main() -> Result<std::process::ExitCode> {
    if let Some(code) = magi::build_target::command::shim() {
        return Ok(code);
    }
    debug_assert_eq!(env!("MAGI_BUILD_ID"), magi::build_id::BUILD_ID);
    if magi::build_id::handle_probe_arg() {
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if let Err(error) = magi::build_id::verify_expected_env() {
        eprintln!("{error}");
        return Ok(std::process::ExitCode::FAILURE);
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|s| s == "__magi_incremental")
    {
        std::process::exit(
            magi::incremental::wrapper(std::env::args_os().skip(2).collect())
                .context(magi::incremental::BLOCKED)?,
        );
    }
    std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(run)
        .expect("spawn the thread this binary actually runs on")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        .map(|()| std::process::ExitCode::SUCCESS)
}

/// Build the async runtime and run the CLI on it. Kept separate from `main`
/// so `main` itself stays the small, fixed piece of work - spawn a thread,
/// join it - that is safe to run on the OS's own small stack; see
/// [`STACK_SIZE`] for why that split exists at all.
fn run() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build the tokio runtime")?;
    let result = runtime.block_on(async_main());
    if !IS_WEB.load(std::sync::atomic::Ordering::Relaxed) {
        // `finalize` bounds the async wait, but the release check may still be
        // blocked in synchronous authentication or blocking-pool DNS. Runtime
        // Drop would wait forever; bound shutdown too (this kills no children).
        runtime.shutdown_timeout(std::time::Duration::from_millis(100));
        return result;
    }
    // `magi web` hands itself over by returning from `serve` and exiting.
    // Dropping a runtime waits for blocking tasks forever, so a process that
    // returned but never exited would look exactly like a stuck handover;
    // say so, and bound the wait (this ends our own process, it kills nothing).
    let home = magi::run::home();
    updater::log_step(&home, "main: serve returned; shutting the runtime down");
    runtime.shutdown_timeout(std::time::Duration::from_secs(10));
    updater::log_step(&home, "main: the runtime is down; exiting");
    result
}

/// Set once the command is known to be `magi web`.
static IS_WEB: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn async_main() -> Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let mut matches = Cli::command()
        .color(clap_color(&args))
        .get_matches_from(args.clone());
    let cli = <Cli as clap::FromArgMatches>::from_arg_matches_mut(&mut matches)
        .unwrap_or_else(|e| e.exit());
    let is_web = matches!(cli.command, Some(Command::Web { .. }));
    IS_WEB.store(is_web, std::sync::atomic::Ordering::Relaxed);
    init_logging(cli.verbose, is_web);
    let interactive = std::io::stdout().is_terminal();
    if cli.no_color || std::env::var_os("NO_COLOR").is_some() || !interactive {
        report::set_color(false);
    }

    // Bare `magi` opens the observation deck — but only on a terminal. Piped or
    // in CI it must not raise an alternate screen and block on input, so it
    // degrades to the report the pipe was almost certainly after.
    let command = cli.command.unwrap_or(if interactive {
        Command::Tui
    } else {
        Command::Show {
            id: None,
            json: false,
        }
    });
    guard_external_chat_command(&command)?;
    guard_standing_chat_command(&command)?;

    // Overlap the release check with the command: a run spends minutes waiting
    // on agent latency, so this is free, and it is drained with a bounded wait
    // before runtime shutdown imposes its own bound on lingering work.
    let pending = spawn_update_check(&command);
    let result = dispatch(command).await;
    updater::finalize(pending, std::time::Duration::from_millis(1500)).await;
    result
}

/// External conversation turns are not owner instructions. Keep this before
/// update checks and dispatch so refused commands never reach mutating code.
fn guard_external_chat_command(command: &Command) -> Result<()> {
    if std::env::var("MAGI_NODE").as_deref() == Ok("external-chat")
        && !external_chat_read_only(command)
    {
        bail!(
            "external-chat turns have no owner authority; only read-only inspection commands are allowed"
        );
    }
    Ok(())
}

fn guard_standing_chat_command(command: &Command) -> Result<()> {
    if !magi::chat_control::standing_turn() {
        return Ok(());
    }
    ensure!(
        external_chat_read_only(command)
            || matches!(
                command,
                Command::Task {
                    command: TaskCmd::InspectBaseStop { .. }
                        | TaskCmd::Control {
                            standing: StandingArgs {
                                standing_task: Some(_),
                                ..
                            },
                            decision: None,
                            ..
                        }
                        | TaskCmd::Add {
                            standing: StandingArgs {
                                standing_task: Some(_),
                                ..
                            },
                            force: false,
                            issue: None,
                            build_cache: None,
                            immediate: false,
                            request: None,
                            ..
                        }
                }
            ),
        "automatic recovery allows read-only inspection or a typed standing request; this command requires fresh owner input"
    );
    Ok(())
}

fn external_chat_read_only(command: &Command) -> bool {
    matches!(
        command,
        Command::List { .. }
            | Command::Show { .. }
            | Command::Stats { .. }
            | Command::Repos { .. }
            | Command::Doctor { .. }
            | Command::Completion { .. }
            | Command::SourceEvidence { restore: None, .. }
            | Command::SelfUpdate {
                check_only: true,
                ..
            }
            | Command::Task {
                command: TaskCmd::List { .. } | TaskCmd::Show { .. } | TaskCmd::Wait { .. },
            }
            | Command::Talk {
                command: TalkCmd::List { .. } | TalkCmd::History { .. } | TalkCmd::Reply { .. },
            }
    )
}

/// Start the background release check, unless this command is about updating,
/// printing static text, or holding the whole screen.
fn spawn_update_check(command: &Command) -> Option<updater::Pending> {
    // Helpers launched by a worker must stay on its immutable generation.
    // An external turn must not trigger automatic installation as a side effect.
    if std::env::var_os("MAGI_WORKER_GENERATION").is_some()
        || std::env::var("MAGI_NODE").as_deref() == Ok("external-chat")
        || magi::chat_control::standing_turn()
    {
        return None;
    }
    if matches!(
        command,
        Command::SelfUpdate { .. }
            | Command::Completion { .. }
            | Command::Tui
            | Command::Worker { .. }
            // Read-only, and long enough to replace the binary under others.
            | Command::Task {
                command: TaskCmd::Wait { .. },
            }
            | Command::Talk {
                command: TalkCmd::SendOwner { .. } | TalkCmd::GoalStop { .. },
            }
    ) {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    // A broken config must not stop the command, let alone the update check.
    let cfg = Config::discover(&cwd, None)
        .map(|(c, _)| c)
        .unwrap_or_default();
    updater::spawn(&cfg.update, &tokio::runtime::Handle::current())
}

/// Every word clap accepts as a subcommand, at any depth, including aliases.
///
/// Read off the parser rather than listed by hand: a hand-written copy would
/// be one refactor away from disagreeing with the command it is meant to
/// describe, and a guard that silently stops guarding is worse than none.
fn subcommand_words() -> &'static std::collections::BTreeSet<String> {
    // Building the clap command tree needs roughly 2 MiB of stack in a debug
    // build: the derived builder for the whole command set keeps every
    // subcommand's temporaries in one frame. Every added subcommand or flag
    // grows it, and callers (a test thread, an async poll already some frames
    // deep) must not be the ones to pay for that. It is read once, on a thread
    // sized for exactly this, instead of on whatever stack the caller has.
    static WORDS: std::sync::OnceLock<std::collections::BTreeSet<String>> =
        std::sync::OnceLock::new();
    WORDS.get_or_init(build_subcommand_words)
}

fn build_subcommand_words() -> std::collections::BTreeSet<String> {
    fn walk(cmd: &clap::Command, into: &mut std::collections::BTreeSet<String>) {
        for sub in cmd.get_subcommands() {
            into.insert(sub.get_name().to_owned());
            for alias in sub.get_all_aliases() {
                into.insert(alias.to_owned());
            }
            walk(sub, into);
        }
    }
    on_command_tree_stack(|| {
        let mut words = std::collections::BTreeSet::new();
        walk(&<Cli as clap::CommandFactory>::command(), &mut words);
        words
    })
}

fn on_command_tree_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("command-tree".into())
            .stack_size(COMMAND_TREE_STACK)
            .spawn_scoped(scope, f)
            .expect("spawn the command-tree thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// Stack for the thread that builds the clap command tree (see [`subcommand_words`]).
const COMMAND_TREE_STACK: usize = 8 * 1024 * 1024;

/// Refuse an instruction that is really a mistyped command, and say how to
/// insist.
///
/// `magi run show 3cbf` reads like a query and is not one: there is no `run
/// show`, so every word becomes the task, and magi opens worktrees and starts
/// paying agents to implement the sentence "show 3cbf". That happened twice in
/// one morning - once to an agent verifying its own change to this very
/// argument parsing, which is how a run nobody asked for came to exist, and
/// once to the operator. The same shape bit `magi task add` too: a standing
/// talk's agent, asked something answerable by looking around, ran
/// `magi task add --solo` with the operator's own query-like words as the
/// instruction instead of just answering - filing `list` and
/// `info 20260912-114326-d3b8` as tasks, each burning a full competition on
/// a sentence that was never work to begin with.
///
/// Three rules, all deliberately blunt:
///
/// - A first word that names any subcommand is a typo unless the caller wrote
///   `--`. It costs a legitimate instruction like "add retries to the client"
///   one extra token, and it costs a mistyped command nothing at all instead
///   of a full competition.
/// - A leading literal `magi` is stripped before that check runs. `magi list`
///   is exactly as mistyped as `list` alone, and clap's own subcommand tree
///   never spells the binary's own name as one of its subcommands, so
///   `subcommand_words()` would never catch it otherwise.
/// - An instruction no longer than two words (after stripping a leading
///   `magi`), one of which is shaped exactly like a run or task id
///   (`is_run_id` - the two share a generator), is the argument list of a
///   query someone meant to run, not a task someone meant to implement:
///   nobody hand-writes a real instruction that is just a verb and an id.
///
/// `command` is the literal prefix to echo back in the escape hatch
/// (`"magi run"`, `"magi task add"`, `"magi task edit <id>"`), so the message
/// stays copy-pasteable for whichever caller hit the guard.
fn mistyped_command(
    command: &str,
    instruction: &[String],
    separator: bool,
    words: &std::collections::BTreeSet<String>,
) -> Option<String> {
    if separator {
        return None;
    }
    let joined = instruction.join(" ");
    let rest = strip_magi_prefix(instruction);
    let first = rest.first()?;
    if words.contains(first.as_str()) {
        return Some(format!(
            "`{first}` names a magi subcommand, so `{command} {joined}` looks \
             like a mistyped command rather than a task, and it would end up \
             spending real agent calls on a competition nobody meant to \
             start. Write `{command} -- {joined}` to mean it literally."
        ));
    }
    if rest.len() <= 2 && rest.iter().any(|w| is_run_id(w)) {
        return Some(format!(
            "`{joined}` looks like the arguments to a magi query command (a \
             run or task id), not a task description, so `{command} {joined}` \
             would end up spending real agent calls on a competition nobody \
             meant to start. Write `{command} -- {joined}` to mean it \
             literally."
        ));
    }
    None
}

/// Strip a leading literal `magi`, if present.
///
/// `subcommand_words()` reads clap's own tree, which never spells the
/// binary's own name as one of its subcommands, so a caller comparing
/// against it has to remove a copy-pasted `magi` by hand first - otherwise
/// `magi list` sails past a check that already catches `list` alone.
fn strip_magi_prefix(instruction: &[String]) -> &[String] {
    match instruction.first() {
        Some(w) if w == "magi" => &instruction[1..],
        _ => instruction,
    }
}

/// Guard a task body that did not arrive as CLI positional words - the
/// `task_text` fallback to stdin, for `magi task add`/`magi task edit` with
/// no instruction and no `--file`/`--issue`.
///
/// Rule 1 of [`mistyped_command`] has no length limit of its own: a first
/// word that names a subcommand refuses the instruction whatever comes
/// after it, which is the right trade for text typed as CLI arguments (the
/// fix is one more token, `--`). A body read from stdin exists for the
/// opposite reason - `task_text` takes stdin specifically so a
/// multi-paragraph task does not have to survive shell quoting as argv - so
/// running that same unbounded rule against it would refuse real work the
/// moment it opened with a word like "add", and the guard's own suggested
/// fix ("write `{command} -- {joined}`") would then be telling the caller
/// to redo exactly the argv quoting stdin was there to avoid. Gating the
/// check to a body this short keeps it aimed at what it was written for -
/// `list`, `info <id>` - where moving the words to argv really is a
/// one-token fix, and exempts anything long enough to be an actual
/// document.
fn guard_free_form_text(
    command: &str,
    text: &str,
    separator: bool,
    words: &std::collections::BTreeSet<String>,
) -> Result<()> {
    const MAX_WORDS: usize = 2;
    let text_words: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
    if strip_magi_prefix(&text_words).len() > MAX_WORDS {
        return Ok(());
    }
    if let Some(why) = mistyped_command(command, &text_words, separator, words) {
        bail!(why);
    }
    Ok(())
}

/// Whether the caller wrote a literal `--` separator.
///
/// clap consumes it and `ArgMatches` cannot be asked about it afterwards, so
/// the raw argv is the only place the answer still exists.
fn had_separator() -> bool {
    std::env::args_os().any(|arg| arg == "--")
}

/// Fold a run's terminal status into the process exit code.
///
/// `execute()` returns `Ok(())` whenever the graph walks to completion —
/// `Blocked` and `Stalled` included: findings still open after the round
/// budget, a reviewer panel that never fully answered, or a judging quorum
/// lost to rate limits. A caller scripting on exit code alone (CI, a gate)
/// must not read either as success just because nothing panicked, so a run
/// that finished in one of them turns into an error here, after the report
/// has already been printed. An earlier `Err` from `execute()` itself is
/// left untouched.
///
/// One `Blocked` shape is deliberately exempted: `left_pr` (a pull request
/// is open — `runner.state.pr.is_some()`) means the run handed off to a
/// human rather than failing, mirroring `daemon::settle`'s own
/// `Blocked if left_pr => handed_off` row. Treating that as an error would
/// contradict the very distinction this repo relies on elsewhere between a
/// stopped-but-delivered PR and a run that never converged.
///
/// `VerifiedNoop` is exempted the same way, and for the same reason: it also
/// settles through `Task::handed_off`, not `Task::fail` — see that status's
/// own doc. It falls into the wildcard below rather than `Blocked`'s error
/// arm, which is correct on its own, but is named explicitly here so a
/// reader does not have to rediscover that this status was deliberately
/// excluded from the error path rather than merely never added to it.
fn exit_status(result: Result<()>, status: RunStatus, left_pr: bool) -> Result<()> {
    result.and_then(|()| match status {
        RunStatus::Blocked if left_pr => Ok(()),
        RunStatus::Blocked | RunStatus::Stalled => {
            bail!("run ended {} — see the report above", status.as_str())
        }
        RunStatus::VerifiedNoop => Ok(()),
        _ => Ok(()),
    })
}

async fn dispatch(command: Command) -> Result<()> {
    match command {
        Command::SourceEvidence { evidence, restore } => {
            let evidence = evidence
                .canonicalize()
                .context("resolve source evidence directory")?;
            if let Some(destination) = restore {
                magi::retention::restore_source(&evidence, &destination).await
            } else {
                let patch = magi::retention::source_diff(&evidence).await?;
                std::io::Write::write_all(&mut std::io::stdout(), &patch)?;
                Ok(())
            }
        }
        Command::Worker { home, id } => magi::worker::run(&home, &id).await,
        Command::Run {
            command,
            instruction,
            file,
            issue,
            resume,
            sync_base_only,
            opts,
        } => {
            // A single trailing word is a run id: `magi run rm <id>`. More
            // than one means clap only grabbed "rm" because it matches the
            // subcommand name — this is really an instruction that starts
            // with "rm" (`magi run rm the dead code in auth.rs`), so put the
            // word back and fall through to the normal instruction path,
            // taking along whatever flags clap parsed after "rm" merged with
            // whatever it parsed before.
            let (instruction, opts) = match command {
                Some(RunCmd::Rm { id, opts: rm_opts }) if id.len() == 1 => {
                    anyhow::ensure!(
                        !opts.sources.supplied() && !rm_opts.sources.supplied(),
                        "source options cannot be used with run rm"
                    );
                    return run_rm_cmd(&id[0]);
                }
                Some(RunCmd::Rm { id, opts: rm_opts }) => {
                    let mut full = vec!["rm".to_owned()];
                    full.extend(id);
                    (full, rm_opts.merge(opts)?)
                }
                None => (instruction, opts),
            };
            if let Some(why) = mistyped_command(
                "magi run",
                &instruction,
                had_separator(),
                subcommand_words(),
            ) {
                bail!(why);
            }
            let repo = opts.repo.clone().unwrap_or_else(|| PathBuf::from("."));
            if (resume.is_some() || opts.task.is_some()) && opts.sources.supplied() {
                bail!(
                    "source options only apply to new tasks; use `magi task sources` for an existing task"
                );
            }
            if let Some(id) = resume {
                return resume_run(&id, opts.dry_run, sync_base_only).await;
            }
            let queue = Queue::open();
            if let Some(task_id) = opts.task.as_deref() {
                // An existing task: nothing is filed, it is the one that runs.
                if !instruction.is_empty() || file.is_some() || issue.is_some() {
                    bail!(
                        "--task runs the task as stored; drop the instruction (edit the task \
                         with `magi task edit` to change it)"
                    );
                }
                if opts.dry_run {
                    bail!("--dry-run cannot be combined with --task");
                }
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let patch = magi::queue::RunOverrides {
                    merge: opts.merge.map(|m| merge_arg_name(m).to_owned()),
                    candidates: opts.implementers,
                    judges: opts.judges,
                    reviewers: None,
                    review_rounds: opts.review_rounds,
                    seed: opts.seed,
                    config: opts.config.as_deref().map(|c| absolute_path(c, &cwd)),
                    build_cache: opts.build_cache,
                    inherit_daemon_options: false,
                };
                return run_existing_task(&queue, task_id, patch, None).await;
            }
            let text = task_text(&instruction, file.as_deref(), issue).await?;
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let overrides = magi::queue::RunOverrides {
                merge: opts.merge.map(|m| merge_arg_name(m).to_owned()),
                candidates: opts.implementers,
                judges: opts.judges,
                reviewers: None,
                review_rounds: opts.review_rounds,
                seed: opts.seed,
                config: opts.config.as_deref().map(|c| absolute_path(c, &cwd)),
                build_cache: opts.build_cache,
                inherit_daemon_options: false,
            };
            let repo = resolve_repo(&repo, &cwd, Some(&text)).await?;
            let (mut cfg, from) =
                Config::discover_fetched(&repo, overrides.config.as_deref()).await?;
            overrides.apply(&mut cfg);
            let sources = opts.sources.resolve(&repo, &cfg).await?;
            println!("config: {}", describe_layers(&from));
            if !opts.force {
                refuse_duplicates(
                    &queue,
                    &magi::run::runs_root(),
                    &repo,
                    &text,
                    None,
                    None,
                    Some(&cfg),
                    &[],
                )
                .await?;
            }
            // The same free-space gate the daemon obeys: a run that cannot
            // finish must not start, and a held task must not spend an
            // attempt on the way in.
            disk_precheck(&repo, &cfg)?;
            let source = task_source();
            let issue = task_issue(issue).await;
            let filing = magi::direct::Filing {
                title: queue::title_from(&text, 72),
                instruction: text,
                repo,
                source,
                issue,
                solo: false,
                overrides,
                review_of: None,
                sources,
            };
            run_as_task(&queue, filing, opts.dry_run).await
        }

        Command::Review {
            branch,
            repo,
            config,
            implementers,
            reviewers,
            review_rounds,
            merge,
            build_cache,
            force,
            task,
        } => {
            let queue = Queue::open();
            if let Some(task_id) = task.as_deref() {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let patch = magi::queue::RunOverrides {
                    merge: merge.map(|m| merge_arg_name(m).to_owned()),
                    candidates: implementers,
                    judges: None,
                    reviewers,
                    review_rounds,
                    seed: None,
                    config: config.as_deref().map(|c| absolute_path(c, &cwd)),
                    build_cache,
                    inherit_daemon_options: false,
                };
                return run_existing_task(&queue, task_id, patch, Some(branch)).await;
            }
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let overrides = magi::queue::RunOverrides {
                merge: merge.map(|m| merge_arg_name(m).to_owned()),
                candidates: implementers,
                judges: None,
                reviewers,
                review_rounds,
                seed: None,
                config: config.as_deref().map(|c| absolute_path(c, &cwd)),
                build_cache,
                inherit_daemon_options: false,
            };
            let repo = resolve_repo(&repo, &cwd, None).await?;
            let (mut cfg, from) =
                Config::discover_fetched(&repo, overrides.config.as_deref()).await?;
            let mut superseded = Vec::new();
            if !force {
                // The tip this review would take: an older review of the same
                // branch on another head is replaced, not a duplicate.
                let _ = magi::git::fetch(&repo, &cfg.merge.remote, &branch).await;
                superseded = magi::dupes::superseded_reviews(
                    &queue,
                    &magi::run::runs_root(),
                    &repo,
                    &branch,
                    &cfg.merge.remote,
                );
                refuse_duplicates(
                    &queue,
                    &magi::run::runs_root(),
                    &repo,
                    "",
                    Some(&branch),
                    None,
                    Some(&cfg),
                    &superseded,
                )
                .await?;
            }
            overrides.apply(&mut cfg);
            println!("config: {}", describe_layers(&from));
            // The same free-space gate `magi run` and the daemon obey: a
            // review-only run still drives worktrees and the shared verify
            // cache through this repository, so it must not start blind on a
            // disk that is already too full to finish it.
            disk_precheck(&repo, &cfg)?;
            magi::handover::preflight_review(&repo, &branch, &magi::run::home(), &cfg.merge.remote)
                .await?;
            let filing = magi::direct::Filing {
                title: format!("review {branch}"),
                instruction: format!(
                    "Review the branch `{branch}` (review-only: no implementation, no judging)."
                ),
                repo,
                source: task_source(),
                issue: None,
                solo: false,
                overrides,
                sources: Default::default(),
                review_of: Some(branch),
            };
            if superseded.is_empty() {
                run_as_task(&queue, filing, false).await
            } else {
                run_superseding(&queue, filing, &superseded).await
            }
        }

        Command::Fix {
            run,
            finding,
            reason,
            allow_stale,
        } => {
            let mut runner = Runner::resume(&run)?;
            runner.fix_selected(&finding, &reason, allow_stale).await?;
            print!("{}", report::run(&runner.state));
            // `fix_selected` returning `Ok` only means the operator-fix step
            // itself ran to completion, exactly like `execute()` returning
            // `Ok` for a run that ended `Blocked` — it says nothing about
            // whether the follow-up review it opened actually came out
            // clean. A caller scripting on exit code alone must not read
            // this as success just because nothing panicked, so the
            // follow-up run's own outcome is checked here, the same as
            // `exit_status` already does for `Command::Run`/`Command::Review`.
            let last = runner.state.operator_fixes.last();
            let follow_up = last.and_then(|r| r.follow_up_review_run.clone());
            match follow_up {
                Some(id) => {
                    let follow_up_state = RunState::load(&id)
                        .with_context(|| format!("load follow-up review run {id}"))?;
                    if !follow_up_state.status.done() {
                        bail!(
                            "the fix committed, but the follow-up review run {id} did not \
                             finish cleanly (status `{}`); see `magi show {id}`",
                            follow_up_state.status.as_str()
                        );
                    }
                    exit_status(Ok(()), follow_up_state.status, follow_up_state.pr.is_some())
                        .with_context(|| {
                            format!("see `magi show {id}` for what the follow-up review found")
                        })
                }
                // `result_head` is only set once the fixer actually
                // committed something (see `fix_selected`), so a `None`
                // here has two different meanings that must not collapse
                // into one exit code: nothing changed, so there was
                // nothing to re-verify (fine) — or something changed and
                // `Runner::review` itself could not even be opened for it
                // (a real, unverified change sitting on the branch, not
                // fine).
                None if last.is_some_and(|r| r.result_head.is_some()) => {
                    let id = &runner.state.id;
                    bail!(
                        "the fix committed a real change, but the follow-up review could not \
                         be opened; the change is on the branch, unverified — see `magi show {id}`"
                    );
                }
                None => Ok(()),
            }
        }

        Command::List { limit } => {
            let ids = list_ids();
            if ids.is_empty() {
                println!("no runs yet");
                return Ok(());
            }
            for id in ids.into_iter().take(limit) {
                match RunState::load(&id) {
                    Ok(s) => {
                        let daemon_claims = magi::daemon::is_working_on(
                            &magi::run::home(),
                            &s.id,
                            jiff::Timestamp::now(),
                        );
                        println!(
                            "{}",
                            report::line_with_liveness(&s, s.liveness(daemon_claims))
                        );
                    }
                    Err(e) => println!("{id}  <unreadable: {e}>"),
                }
            }
            Ok(())
        }

        Command::Show { id, json } => {
            let id = match id {
                Some(i) => resolve_id(&i)?,
                None => latest_id().context("no runs yet")?,
            };
            if json {
                let path = magi::run::run_dir(&id).join("run.json");
                print!(
                    "{}",
                    std::fs::read_to_string(&path)
                        .with_context(|| format!("read {}", path.display()))?
                );
            } else {
                let state = RunState::load(&id)?;
                print!("{}", render_show(&magi::run::home(), &state));
            }
            Ok(())
        }

        // Colour is already decided in `main`: bare `magi` only reaches here on
        // a terminal, and `--no-color` / NO_COLOR turned it off there. The
        // report pane parses those same ANSI codes back into ratatui spans.
        Command::Tui => tui::run(),

        Command::Stats { repo, all } => {
            let states = stats::load_all();
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            match repo {
                Some(repo) => {
                    let resolved = resolve_stats_repo(&repo, &cwd, &states).await?;
                    let filtered = stats::filter_repo(&states, &resolved);
                    let mut st = stats::collect_refs(filtered);
                    if !all {
                        stats::retain_current_roster(&mut st, &resolved);
                    }
                    print!("{}", report::stats(&st));
                }
                None => {
                    let by_repo = stats::by_repo(&states);
                    if by_repo.len() > 1 {
                        print!("{}", report::repo_summary(&by_repo));
                        println!();
                    }
                    let mut st = stats::collect(&states);
                    if !all {
                        stats::retain_current_roster(&mut st, &cwd);
                    }
                    print!("{}", report::stats(&st));
                }
            }
            Ok(())
        }

        Command::ReconcileStartup { evidence, apply } => {
            let evidence: magi::startup_reconcile::Evidence =
                serde_json::from_slice(&std::fs::read(evidence)?)?;
            println!(
                "{}",
                magi::startup_reconcile::reconcile(&magi::run::home(), &evidence, apply)?
            );
            Ok(())
        }

        Command::Fold {
            repair_prs: true, ..
        } => {
            let (fixed, failed) = land::repair_stale_pr_states(&magi::run::home(), 200).await;
            println!("rewrote {fixed} run record(s) to the pull request's real state");
            if failed > 0 {
                println!(
                    "{failed} pull request(s) could not be read from the forge; left as recorded"
                );
            }
            Ok(())
        }

        Command::Fold {
            id: Some(id),
            show_seats: true,
            ..
        } => {
            let id = resolve_id(&id)?;
            for observation in magi::retention::seat_inspections(&magi::run::home(), &id)? {
                println!("{observation}");
            }
            for record in magi::retention::seat_evidence(&magi::run::home(), &id).await? {
                println!("{record}");
            }
            Ok(())
        }

        Command::Fold {
            id: Some(id),
            restore_seat: Some(head),
            dest: Some(dest),
            ..
        } => {
            let id = resolve_id(&id)?;
            magi::retention::restore_seat(&magi::run::home(), &id, &head, &dest).await?;
            println!("restored {head} of run {id} at {}", dest.display());
            Ok(())
        }

        Command::Fold {
            id,
            all,
            merged,
            override_recovery_retention,
            ..
        } => {
            // clap's own `requires = "id"` on `--merged` rejects this at parse
            // time already; this is the belt to that suspenders for any
            // caller that builds a `Command::Fold` directly rather than
            // through `Cli::parse` (a test, or a future embedding). Falling
            // back to "the most recent run on this machine" is fine for a
            // plain worktree cleanup, but `--merged` rewrites a run's
            // recorded status - guessing which run that is is exactly how an
            // unrelated, still-`implementing` run gets its status clobbered.
            if override_recovery_retention && id.is_none() {
                bail!("`--override-recovery-retention` requires an explicit run id");
            }
            if merged.is_some() && id.is_none() {
                bail!(
                    "`--merged` requires an explicit run id; pass the id of the run to correct \
                     rather than letting it default to the most recent run"
                );
            }
            let id = match id {
                Some(i) => resolve_id(&i)?,
                None => latest_id().context("no runs yet")?,
            };
            // A run whose state file is unreadable (missing, garbage, or an
            // unknown schema) cannot be folded through the graph path: loading
            // it fails. It is still occupying its run directory and worktree,
            // so fold it wholesale instead. `--merged` has nothing to correct
            // in that case - there is no `status` or `merge` field to write -
            // so it refuses instead of silently skipping the correction.
            // Before the migrating loader: a record that names another run is an
            // identity error even when its schema is one this build refuses.
            magi::clean::ensure_record_identity(&magi::run::runs_root(), &id)?;
            let removed = match RunState::load(&id) {
                Ok(mut state) => {
                    // A record that is another run's is not folded on this one's say.
                    state.ensure_directory(&id)?;
                    if let Some(url) = merged {
                        // Boxed defensively: `land::correct_manual_merge` calls
                        // into `land::land`, whose own loop nests
                        // `observe`/`approval_gate`/`fix_round` several layers
                        // deep, and awaiting that inline would fold the whole
                        // nested future into `dispatch`'s own generated state
                        // machine - one `async fn` covering every branch of
                        // this `match`, sized for whichever branch needs the
                        // most room. (The stack overflow this was first
                        // suspected of causing turned out to come from the
                        // OS's small default main-thread stack instead - see
                        // `main`'s own comment for the actual fix - but
                        // there is no reason to keep spending an already-tight
                        // budget when `Box::pin` moves this one to the heap
                        // for free.)
                        let (before, after) =
                            Box::pin(land::correct_manual_merge(&mut state, &url)).await?;
                        println!(
                            "{}: corrected status {} -> {} from {url}",
                            state.id,
                            before.as_str(),
                            after.as_str()
                        );
                    }
                    let removed = if override_recovery_retention {
                        magi::graph::fold_run_overriding_recovery_retention(
                            &mut state,
                            all,
                            &magi::run::home(),
                        )
                        .await?
                    } else {
                        fold_run(&mut state, all, &magi::run::home()).await?
                    };
                    // Nothing left for `fold_run` to remove is not the same
                    // thing as nothing left to do: a run whose worktrees are
                    // already gone can still be stuck `implementing` (or
                    // whichever node) forever if a killed process left active
                    // seats nobody will ever answer for. See
                    // `clean::clear_abandoned_active`'s own doc.
                    if removed.is_empty()
                        && magi::clean::clear_abandoned_active(
                            &mut state,
                            &magi::run::home(),
                            jiff::Timestamp::now(),
                        )?
                    {
                        println!(
                            "{id}: no live daemon claims this run; cleared its abandoned active seats"
                        );
                    }
                    removed
                }
                Err(e) => {
                    if override_recovery_retention {
                        bail!("{id}: state unreadable ({e}); cannot override recovery retention");
                    }
                    if merged.is_some() {
                        bail!("{id}: state unreadable ({e}); cannot correct its merge record");
                    }
                    println!(
                        "{id}: state unreadable ({e}); removing the run and its worktree wholesale"
                    );
                    magi::clean::fold_unreadable(
                        &magi::run::runs_root(),
                        &magi::run::default_worktree_root(),
                        &id,
                    )
                    .await?
                }
            };
            if removed.is_empty() {
                println!("{id}: nothing left to fold");
            } else {
                for r in removed {
                    println!("removed {r}");
                }
            }
            Ok(())
        }

        Command::Cache { command } => cache(command),

        Command::Serve {
            repo,
            config,
            poll,
            max_attempts,
            once,
            merge,
        } => {
            daemon::serve(daemon::Opts {
                repo,
                config,
                poll: std::time::Duration::from_secs(poll),
                max_attempts,
                once,
                merge: merge.map(|m| m.as_str().to_owned()),
                worktrees_root: None,
            })
            .await
        }

        Command::Web {
            bind,
            port,
            repo,
            merge,
        } => {
            web::serve(web::Opts {
                bind,
                port,
                repo,
                open: false,
                merge: merge.map(|m| m.as_str().to_owned()),
            })
            .await
        }

        Command::Repos { refresh: _ } => repos_cmd(),

        Command::Ask {
            summary,
            detail,
            request,
            choices,
            actions,
            timeout,
            panel,
            assets,
            repo,
            thread,
            wait,
            settle,
            note,
        } => {
            ask_cmd(AskArgs {
                summary,
                detail,
                request,
                choices,
                actions,
                timeout,
                panel,
                assets,
                repo,
                thread,
                wait,
                settle,
                note,
            })
            .await
        }

        Command::Answer {
            id,
            reply,
            title,
            say,
            ask_chat,
            list,
            reply_other,
        } => {
            answer_cmd(AnswerArgs {
                id,
                reply,
                title,
                say,
                ask_chat,
                list,
                reply_other,
            })
            .await
        }

        Command::Task { command } => task_cmd(command).await,

        Command::Talk { command } => match command {
            TalkCmd::List { json } => {
                let value = magi::talk::external::list(&magi::talk::Talks::open())?;
                print_external_talk_result(&value, json)
            }
            TalkCmd::History {
                id,
                after,
                limit,
                json,
            } => {
                let value = magi::talk::external::history(
                    &magi::talk::Talks::open(),
                    &id,
                    after.as_deref(),
                    limit,
                )?;
                print_external_talk_result(&value, json)
            }
            TalkCmd::Send {
                id,
                request,
                sender,
                text,
                json,
            } => {
                let text = talk_message(text)?;
                let value = magi::talk::external::send(
                    &magi::talk::Talks::open(),
                    &id,
                    &request,
                    &sender,
                    &text,
                )
                .await?;
                print_external_talk_result(&value, json)
            }
            TalkCmd::SendOwner {
                id,
                request,
                text,
                json,
            } => {
                let value = magi::talk::external::send_owner(
                    &magi::talk::Talks::open(),
                    &id,
                    &request,
                    &talk_message(text)?,
                )
                .await?;
                print_external_talk_result(&value, json)
            }
            TalkCmd::Reply {
                id,
                request,
                wait,
                json,
            } => {
                let value =
                    magi::talk::external::reply(&magi::talk::Talks::open(), &id, &request, wait)
                        .await?;
                print_external_talk_result(&value, json)
            }
            TalkCmd::GoalStop { id, goal, reason } => {
                println!(
                    "{}",
                    magi::chat_goal::stop_from_terminal(
                        &magi::talk::Talks::open(),
                        &id,
                        &goal,
                        &reason
                    )?
                );
                Ok(())
            }
            TalkCmd::Post { talk_id, message } => talk_post(&talk_id, &message),
        },

        Command::Doctor { repo, config } => doctor(&repo, config.as_deref()).await,

        Command::Init { repo, force } => {
            let path = repo.join("magi.toml");
            if path.exists() && !force {
                bail!(
                    "{} already exists; pass --force to overwrite",
                    path.display()
                );
            }
            std::fs::write(&path, Config::starter_toml())
                .with_context(|| format!("write {}", path.display()))?;
            println!("wrote {}", path.display());
            Ok(())
        }

        Command::Completion { shell } => {
            let mut cmd = Cli::command();
            let name = cmd.get_name().to_owned();
            clap_complete::generate(shell, &mut cmd, name, &mut std::io::stdout());
            Ok(())
        }

        Command::SelfUpdate { check_only, yes } => {
            updater::run_self_update(yes, check_only, !std::io::stdin().is_terminal()).await
        }
    }
}

fn talk_message(text: String) -> Result<String> {
    if text == "-" {
        use std::io::Read as _;
        let mut body = String::new();
        std::io::stdin()
            .read_to_string(&mut body)
            .context("read the chat message from stdin")?;
        Ok(body)
    } else {
        Ok(text)
    }
}

fn print_external_talk_result(value: &serde_json::Value, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(value)?);
    } else if let Some(talks) = value["talks"].as_array() {
        for talk in talks {
            println!(
                "{}  {}  {}  {}",
                talk["id"].as_str().unwrap_or(""),
                talk["status"].as_str().unwrap_or(""),
                talk["agent"].as_str().unwrap_or(""),
                talk["title"]["text"].as_str().unwrap_or("")
            );
        }
        if let Some(count) = value["unreadable"].as_u64().filter(|count| *count > 0) {
            println!("{count} unreadable conversation(s)");
        }
    } else if let Some(messages) = value["messages"].as_array() {
        for message in messages {
            let sender = if message["ingress"] == "owner" {
                "operator (local CLI)"
            } else {
                message["sender"].as_str().unwrap_or("")
            };
            println!(
                "{}  {}  {}\n{}\n",
                message["id"].as_str().unwrap_or(""),
                sender,
                message["at"].as_str().unwrap_or(""),
                message["body"].as_str().unwrap_or("")
            );
        }
        if let Some(cursor) = value["cursor"].as_str() {
            println!("cursor: {cursor}");
        }
        if value["more"] == true {
            println!("続きあり: --after <cursor> で次のページを取得できます");
        }
    } else {
        println!(
            "{}  {}  {}",
            value["status"].as_str().unwrap_or("unknown"),
            value["talk"].as_str().unwrap_or(""),
            value["request"].as_str().unwrap_or("")
        );
        for field in [
            "state", "ingress", "input_id", "reply_id", "worker", "error",
        ] {
            if let Some(text) = value[field].as_str() {
                println!("{field}: {text}");
            }
        }
        if let Some(candidates) = value["candidates"].as_array() {
            for candidate in candidates.iter().filter_map(serde_json::Value::as_str) {
                println!("candidate: {candidate}");
            }
        }
        if let Some(goals) = value["goal_authorizations"].as_array() {
            for goal in goals {
                println!("goal authorization: {goal}");
            }
        }
        if let Some(reply) = value["reply"].as_str() {
            println!("\n{reply}");
        }
    }
    Ok(())
}

/// One line describing an [`magi::cache::EntryStatus`] for `magi cache list`:
/// the three-way vocabulary the operator actually decides on (`active`,
/// `reclaimable`, `unknown`), and a detail clause naming who or what made it
/// so. `Stale` and `Idle` both read as `reclaimable` - a live owner is
/// confirmed gone either way, whether the lease file said so itself or was
/// released and only the catalog remembers - and `unknown` is never folded
/// into either, because an unreadable lease is not evidence of anything.
fn cache_status_line(status: &magi::cache::EntryStatus) -> (&'static str, String) {
    use magi::cache::EntryStatus;
    match status {
        EntryStatus::Active(o) => (
            "active",
            format!(
                "held by run {} node {} seat {} (pid {})",
                o.run, o.node, o.seat, o.pid
            ),
        ),
        EntryStatus::Stale(o) => (
            "reclaimable",
            format!(
                "last held by run {} node {} seat {} (pid {}, now gone)",
                o.run, o.node, o.seat, o.pid
            ),
        ),
        EntryStatus::Idle(o) => (
            "reclaimable",
            format!(
                "released; last used by run {} node {} seat {}",
                o.run, o.node, o.seat
            ),
        ),
        EntryStatus::Outputs(o) => (
            "active",
            format!(
                "tools or process cleanup still own outputs; last borrower run {} node {} seat {}",
                o.run, o.node, o.seat
            ),
        ),
        EntryStatus::Unknown => (
            "unknown",
            "an unreadable lease is present; refusing to guess who holds it".to_owned(),
        ),
    }
}

/// `magi cache show`, `magi cache clear`, `magi cache list`, `magi cache prune`.
///
/// `show`/`clear`/`prune` are all whatever `[verify]` renders as
/// `CARGO_TARGET_DIR` in one repository's config; a config that sets none has
/// nothing for them to act on. `list` is different on purpose - it reads the
/// durable catalog under the magi home instead, which is not scoped to any
/// one repository's config at all (see [`CacheCmd::List`]'s doc).
fn cache(command: CacheCmd) -> Result<()> {
    if let CacheCmd::List = command {
        let home = magi::run::home();
        let entries = magi::cache::inventory(&home);
        if entries.is_empty() {
            println!("no cache directories registered under {}", home.display());
            return Ok(());
        }
        for e in &entries {
            let path = PathBuf::from(&e.cache_dir);
            let (state, detail) = cache_status_line(&e.status);
            println!("{}", path.display());
            if matches!(magi::build_target::check_prune(&home, &path), Ok(true)) {
                println!("  mode    isolated");
            }
            println!("  status  {state} ({detail})");
            println!("  size    {}", bytes(magi::disk::dir_size(&path)));
            match magi::disk::free_bytes(&path) {
                Ok(free) => println!("  free    {} on that volume", bytes(free)),
                Err(e) => println!("  free    could not measure ({e:#})"),
            }
        }
        return Ok(());
    }
    if let CacheCmd::Prune {
        repo,
        config,
        dry_run,
    } = &command
    {
        let (cfg, _from) = Config::discover(repo, config.as_deref())?;
        let Some(dir) = cfg.cache_dir() else {
            println!("no shared build cache configured (no CARGO_TARGET_DIR in `[verify]`)");
            return Ok(());
        };
        let limit = cfg.disk.cache_limit_bytes;
        if limit == 0 {
            println!(
                "pruning is off (`[disk] cache_limit_bytes = 0`); nothing to do for {}",
                dir.display()
            );
            return Ok(());
        }
        let home = magi::run::home();
        if *dry_run {
            // A preview must not take the lease (see the flag's own doc), but
            // showing a plan a real prune would immediately refuse as busy is
            // its own kind of wrong answer - the whole point of a preview is
            // to say what would actually happen. `inventory` is a read of the
            // same registered lease state `try_acquire` itself would consult,
            // just without taking it, so this agrees with the real path
            // below without racing it.
            let key = dir.display().to_string();
            let busy = magi::cache::inventory(&home)
                .into_iter()
                .find(|e| e.cache_dir == key)
                .and_then(|e| {
                    let (state, detail) = cache_status_line(&e.status);
                    (state != "reclaimable").then_some(detail)
                });
            if let Some(reason) = busy {
                println!(
                    "{} is in use right now, so a real prune would skip it entirely: {}",
                    dir.display(),
                    reason
                );
                return Ok(());
            }
            let plan = magi::disk::plan_prune(&dir, limit);
            if plan.files.is_empty() {
                println!(
                    "{} is at or under its {} cap right now; nothing would be pruned",
                    dir.display(),
                    bytes(limit)
                );
            } else {
                println!(
                    "would free {} across {} file(s) from {} (cap {}), oldest first:",
                    bytes(plan.freed),
                    plan.files.len(),
                    dir.display(),
                    bytes(limit)
                );
                for (path, size) in &plan.files {
                    println!("  {} ({})", path.display(), bytes(*size));
                }
                println!(
                    "this is a preview only, read without taking the cache's lease: a build \
                     starting before a real prune can change what it actually removes"
                );
            }
        } else {
            let owner = magi::cache::Owner::here("(operator)", "cache-prune", "prune", &dir, "");
            match magi::cache::try_acquire_maintenance(&home, &dir, &owner)
                .with_context(|| format!("check whether {} is in use", dir.display()))?
            {
                magi::cache::AcquireOutcome::Busy(busy) => {
                    println!(
                        "cache is in use right now, not pruning: {} ({})",
                        dir.display(),
                        busy.describe()
                    );
                }
                magi::cache::AcquireOutcome::Acquired(guard) => {
                    // A deleted file's own length is not necessarily what the
                    // volume gets back (NTFS compression, sparse files, and
                    // the like can make the two disagree) - measure the
                    // volume's free space before and after rather than
                    // assume they match.
                    let free_before = magi::disk::free_bytes(&dir).ok();
                    let pruned = magi::disk::prune_dir(&dir, limit);
                    guard.release();
                    let pruned = pruned?;
                    let free_after = magi::disk::free_bytes(&dir).ok();
                    println!(
                        "pruned {} file(s) from {}: {}; {} remaining (cap {})",
                        pruned.files,
                        dir.display(),
                        reclaim_report(pruned.freed, free_before, free_after),
                        bytes(pruned.remaining),
                        bytes(limit)
                    );
                }
            }
        }
        return Ok(());
    }
    if let CacheCmd::Clear {
        path: Some(path), ..
    } = &command
    {
        let home = magi::run::home();
        let key = path.display().to_string();
        let registered = magi::cache::inventory(&home)
            .iter()
            .any(|e| e.cache_dir == key);
        if !registered {
            println!(
                "{} is not a cache directory magi has ever registered; refusing to guess from \
                 its name or location (see `magi cache list` for the paths it knows about)",
                path.display()
            );
            return Ok(());
        }
        return clear_cache_dir(&home, path);
    }
    let (repo, config) = match &command {
        CacheCmd::Show { repo, config } => (repo, config.as_deref()),
        CacheCmd::Clear { repo, config, .. } => (repo, config.as_deref()),
        CacheCmd::List | CacheCmd::Prune { .. } => unreachable!("handled above"),
    };
    let (cfg, _from) = Config::discover(repo, config)?;
    if matches!(command, CacheCmd::Show { .. }) {
        println!("build cache  {}", cfg.verify.build_cache);
        if cfg.verify.build_cache == BuildCache::Isolated {
            println!("see `magi cache list` for isolated target paths");
        }
        if let Ok(body) = std::fs::read(magi::run::home().join("retention.json")) {
            println!(
                "retained worktree cleanup\n{}",
                String::from_utf8_lossy(&body)
            );
            if let Ok(report) = serde_json::from_slice::<serde_json::Value>(&body) {
                let quantity = |key: &str| {
                    report
                        .get(key)
                        .and_then(serde_json::Value::as_u64)
                        .map(bytes)
                        .unwrap_or_else(|| "unavailable".to_owned())
                };
                println!(
                    "inventory   logical {} / deduplicated allocated {}",
                    quantity("measured_bytes"),
                    quantity("measured_allocated_file_bytes")
                );
                println!(
                    "authority   proven reclaimable logical {} / estimated allocated {} / protected or unproven logical {}",
                    quantity("proven_reclaimable_bytes"),
                    quantity("proven_reclaimable_allocated_bytes"),
                    quantity("protected_or_unproven_bytes")
                );
                println!(
                    "reclaimed   unlinked logical {} / estimated released allocated {}",
                    quantity("freed_bytes"),
                    quantity("estimated_released_allocated_bytes")
                );
            }
        }
        println!(
            "worktree cap {} / per-pass reclamation {}",
            bytes(cfg.disk.worktree_limit_bytes),
            bytes(cfg.disk.worktree_reclaim_bytes)
        );
    }

    let Some(dir) = cfg.cache_dir() else {
        println!("no shared build cache configured (no CARGO_TARGET_DIR in `[verify]`)");
        return Ok(());
    };
    match command {
        CacheCmd::Show { .. } => {
            println!("cache       {}", dir.display());
            println!("configured  {}", bytes(cfg.disk.cache_limit_bytes));
            // A cache that is not there reads as an empty one, and "0 bytes"
            // for a 30 GB directory is how a full disk stays invisible: on
            // Windows the `[verify]` command runs under a shell that resolves
            // `/tmp` to its own temp directory, while magi measures the path
            // literally. Say which of the two happened.
            if dir.exists() {
                println!("on disk     {}", bytes(magi::disk::dir_size(&dir)));
            } else {
                println!(
                    "on disk     nothing at that path — the verification \
                     commands are building somewhere else, so nothing here \
                     is pruned or measured"
                );
            }
        }
        CacheCmd::Clear { .. } => {
            let home = magi::run::home();
            return clear_cache_dir(&home, &dir);
        }
        CacheCmd::List | CacheCmd::Prune { .. } => unreachable!("handled above"),
    }
    Ok(())
}

/// The shared body of `magi cache clear`, whether the directory came from a
/// repository's config or was named directly with `--path`.
fn clear_cache_dir(home: &Path, dir: &Path) -> Result<()> {
    if !dir.exists() {
        println!("cache not present on disk: {}", dir.display());
        return Ok(());
    }
    if magi::build_target::check_prune(home, dir)? {
        let free_before = magi::disk::free_bytes(dir).ok();
        match magi::cache::maintenance_prune(home, dir, 0)? {
            Some(pruned) => {
                let free_after = magi::disk::free_bytes(dir).ok();
                println!(
                    "cleared {} file(s) from {}: {} (isolated target directory retained)",
                    pruned.files,
                    dir.display(),
                    reclaim_report(pruned.freed, free_before, free_after)
                );
            }
            None => println!("cache is in use right now, not clearing: {}", dir.display()),
        }
        return Ok(());
    }
    // A live borrower - this run's own build, another run's, or a human's
    // `magi review` sharing the same `CARGO_TARGET_DIR` - must never have its
    // compile deleted out from under it. Taking the lease ourselves rather
    // than only checking `cache::in_use` first closes the gap between
    // checking and deleting: a build that starts in between would otherwise
    // still lose its compile. An unreadable lease refuses the clear too,
    // exactly as conservatively as it refuses the automatic janitor.
    let owner = magi::cache::Owner::here("(operator)", "cache-clear", "clear", dir, "");
    match magi::cache::try_acquire_maintenance(home, dir, &owner)
        .with_context(|| format!("check whether {} is in use", dir.display()))?
    {
        magi::cache::AcquireOutcome::Busy(busy) => {
            println!(
                "cache is in use right now, not clearing: {} ({})\n\
                 (wait for it to finish, or check `magi show` for what is still running)",
                dir.display(),
                busy.describe()
            );
        }
        magi::cache::AcquireOutcome::Acquired(guard) => {
            let logical = magi::disk::dir_size(dir);
            // Same reasoning as `magi cache prune`: the sum of the files'
            // own lengths is a description of what was deleted, not a
            // measurement of what the volume actually got back. Measure the
            // volume's free space on either side of the removal instead of
            // reporting the logical size as though it were the same number
            // - from the parent, since `dir` itself is about to stop
            // existing and a measurement has to name a path that is there
            // both before and after.
            let volume_probe = dir
                .parent()
                .map_or_else(|| dir.to_path_buf(), Path::to_path_buf);
            let free_before = magi::disk::free_bytes(&volume_probe).ok();
            let removed =
                std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()));
            guard.release();
            removed?;
            let free_after = magi::disk::free_bytes(&volume_probe).ok();
            println!(
                "removed {} ({})",
                dir.display(),
                reclaim_report(logical, free_before, free_after)
            );
        }
    }
    Ok(())
}

/// Describe a deletion honestly: the logical size of what was deleted, and -
/// when the volume's free space could be measured on both sides of the
/// deletion - how much actually came back. The two can disagree (NTFS
/// compression, sparse files, another process claiming space on the same
/// volume in the meantime), so this never presents the logical count as a
/// measurement of the volume's free space, only as what it is.
fn reclaim_report(logical: u64, free_before: Option<u64>, free_after: Option<u64>) -> String {
    match (free_before, free_after) {
        (Some(before), Some(after)) => format!(
            "{} of logical file size; {} actually returned to the volume",
            bytes(logical),
            bytes(after.saturating_sub(before))
        ),
        _ => format!(
            "{} of logical file size (could not measure the volume's free space to confirm how \
             much was actually returned)",
            bytes(logical)
        ),
    }
}

/// A byte count as the operator reads it.
fn bytes(n: u64) -> String {
    let gib = 1024.0 * 1024.0 * 1024.0;
    if n >= gib as u64 {
        format!("{:.1} GiB", n as f64 / gib)
    } else {
        format!("{n} bytes")
    }
}

/// Human-readable list of the config layers in effect.
fn describe_layers(layers: &[PathBuf]) -> String {
    if layers.is_empty() {
        return "built-in defaults (run `magi init`)".to_owned();
    }
    layers
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(" < ")
}

/// `with_time` is for the long-lived web process, whose log has to be
/// readable after the fact; the one-shot commands stay terse.
fn init_logging(verbose: u8, with_time: bool) {
    let default = match verbose {
        0 => "magi=info",
        1 => "magi=debug",
        _ => "magi=trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("MAGI_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr);
    if with_time {
        builder.init();
    } else {
        builder.without_time().init();
    }
}

/// Resolve the task text from argv, a file, or a GitHub issue.
async fn task_text(words: &[String], file: Option<&Path>, issue: Option<u64>) -> Result<String> {
    if let Some(path) = file {
        let body =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if body.trim().is_empty() {
            bail!("{} is empty", path.display());
        }
        return Ok(body);
    }
    if let Some(number) = issue {
        let out = magi::proc::async_output(
            tokio::process::Command::new("gh")
                .args([
                    "issue",
                    "view",
                    &number.to_string(),
                    "--json",
                    "title,body",
                    "--template",
                    "{{.title}}\n\n{{.body}}",
                ])
                .quiet(),
        )
        .await
        .context("spawn gh (is the GitHub CLI installed?)")?;
        if !out.status.success() {
            bail!(
                "gh issue view {number}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let body = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if body.is_empty() {
            bail!("issue #{number} has no title or body");
        }
        return Ok(format!("Resolve GitHub issue #{number}.\n\n{body}"));
    }
    let joined = words.join(" ");
    if !joined.trim().is_empty() {
        return Ok(joined);
    }
    // Stdin, when it is not a terminal. An agent filing a task has a body, not
    // a tidy argv, and quoting a multi-paragraph markdown task through a shell
    // is how task text gets mangled. On a terminal we must not do this: it
    // would hang waiting for input the operator has no reason to expect.
    if !std::io::stdin().is_terminal() {
        use std::io::Read as _;
        let mut body = String::new();
        std::io::stdin()
            .read_to_string(&mut body)
            .context("read the task from stdin")?;
        if !body.trim().is_empty() {
            return Ok(body);
        }
    }
    bail!("give a task: as arguments, --file, --issue, or on stdin");
}

/// `magi ask`: task decisions post to the chat outbox and exit successfully.
/// Non-task questions retain the legacy foreground wait and thread workflow.
///
/// This is the command an agent runs, so its exit status carries the outcome:
/// zero whenever a run can go on (an answer, or the owner talking back rather
/// than deciding), non-zero when nobody answered in time. An agent that cannot
/// tell "the owner said Redis" from "the owner never came back" would happily
/// implement a guess.
/// Everything `magi ask` was given, kept together because clap's arms and this
/// function would otherwise drift apart one argument at a time.
struct AskArgs {
    summary: Option<String>,
    detail: Option<String>,
    request: Option<String>,
    choices: Vec<String>,
    actions: Vec<String>,
    timeout: Option<u64>,
    panel: Option<PathBuf>,
    assets: Vec<PathBuf>,
    repo: PathBuf,
    thread: Option<String>,
    wait: Option<String>,
    settle: Option<String>,
    note: Option<String>,
}

/// The one message `--summary`/`--detail` make, whether that is a fresh
/// question or an agent's reply on `--thread`. A reply has no separate
/// "reasoning" field the way a question does - [`ask::Turn::body`] is one
/// string - so the two are joined the same way the phone would read them
/// stacked: the one-liner first, the longer explanation under it.
fn thread_message(summary: &str, detail: &str) -> String {
    if detail.trim().is_empty() {
        summary.to_owned()
    } else {
        format!("{summary}\n\n{detail}")
    }
}

async fn ask_cmd(args: AskArgs) -> Result<()> {
    let AskArgs {
        summary,
        detail,
        request,
        choices,
        actions,
        timeout,
        panel,
        assets,
        repo,
        thread,
        wait,
        settle,
        note,
    } = args;

    let (cfg, _) = Config::discover(&repo, None).unwrap_or_default();
    let store = ask::Questions::open();

    // `--wait` resumes a still-open question with nothing new to say, so it
    // skips every step below that files something: no summary to read, no
    // detail to fall back to stdin for, no turn to append.
    if let Some(id) = wait {
        return ask_wait_cmd(&store, &cfg, timeout, &id).await;
    }
    if let Some(id) = settle {
        return ask_settle_cmd(&store, &id, &choices, note.as_deref());
    }
    let summary = summary.context("give --summary, or resume a wait with --wait <question-id>")?;

    let detail = match detail {
        Some(d) => d,
        // Long explanations arrive on stdin for the same reason task bodies do:
        // quoting markdown through a shell is how it gets mangled.
        None if !std::io::stdin().is_terminal() => {
            use std::io::Read as _;
            let mut body = String::new();
            std::io::stdin()
                .read_to_string(&mut body)
                .context("read the question detail from stdin")?;
            body
        }
        None => String::new(),
    };

    // The run and seat come from the environment the graph set, so a question
    // is attributed to the seat that asked it rather than to whoever is at the
    // terminal. Outside a run those are empty and the question still works.
    let run = std::env::var("MAGI_RUN").unwrap_or_default();
    let node_env = std::env::var("MAGI_NODE").ok();
    let seat_env = std::env::var("MAGI_SEAT").ok();
    // Release-watch deputies have no run id. Invocation identity comes from
    // the node and seat, both exported by agent::invoke even for those seats.
    let agent_thread = node_env.as_ref().is_some_and(|s| !s.trim().is_empty())
        && seat_env.as_ref().is_some_and(|s| !s.trim().is_empty());
    let node = node_env.unwrap_or_else(|| "ask".to_owned());
    let seat = seat_env.unwrap_or_else(|| "operator".to_owned());

    if let Some(why) = asking_is_not_this_seat_s_job(&node) {
        bail!(why);
    }

    // Agent inquiries about tasks are native durable chat records. There is no
    // waiting process or compatibility envelope to resume after this command.
    if thread.is_none() {
        let home = magi::run::home();
        let queue = Queue::at(home.join("queue"));
        let owners: Vec<_> = queue
            .list()
            .into_iter()
            .filter(|task| task.id == run || task.runs.contains(&run))
            .collect();
        if owners.len() > 1 {
            bail!("more than one task owns this run; repair ownership before asking");
        }
        if let Some(task) = owners.first() {
            anyhow::ensure!(
                panel.is_none() && assets.is_empty(),
                "task inquiries use free-text chat; include evidence in --detail"
            );
            let request = request
                .unwrap_or_else(|| magi::rng::SplitMix64::new(magi::rng::entropy()).uuid_v4());
            let inquiry = magi::task_inquiry::Outbox::at(&home).file_for_occurrence(
                task,
                (task.id != run).then(|| run.clone()),
                format!("{node}:{seat}:{run}"),
                &request,
                &summary,
                &detail,
            )?;
            println!(
                "Posted decision {} to the task chat outbox; finish this turn without waiting.",
                inquiry.id
            );
            return Ok(());
        }
    }

    let budget = std::time::Duration::from_secs(timeout.unwrap_or(cfg.graph.answer_timeout));
    // Refused here, at filing time, so a typo cannot become a question whose
    // chosen answer silently does nothing.
    let actions = ask::parse_actions(&actions, &choices, &run)?;

    let mut q = match thread {
        Some(id) => {
            let resolved = store.resolve_id(&id)?;
            if !agent_thread {
                store.update(&resolved, |q| {
                    magi::question_delivery::require(&store, q, Some(&cfg))?;
                    q.say(thread_message(&summary, &detail))
                })?;
                println!("sent to {}", ask::short_id(&resolved));
                return Ok(());
            }
            let html = match &panel {
                Some(path) => Some(
                    std::fs::read_to_string(path)
                        .with_context(|| format!("read {}", path.display()))?,
                ),
                None => None,
            };
            // Read-modify-write under the store's lock, so an answer or say
            // the owner records while this reply is being built is kept.
            let (q, ()) = store.update(&resolved, |q| {
                // A question belongs to the run that asked it; a different run
                // replying would be a stranger continuing someone else's
                // conversation, and the owner has no way to tell the two apart
                // on the card.
                question_belongs_to_this_run(q, &run, "reply to")?;
                q.reply(thread_message(&summary, &detail), choices)?;
                q.actions = actions;
                if q.node == magi::conduct::NODE {
                    anyhow::ensure!(
                        q.choices.iter().all(|c| q.actions.contains_key(c)),
                        "every conductor choice needs an executable typed action"
                    );
                }
                // Re-attached the same way a fresh ask's panel is: before the
                // question is filed, so the owner never sees the reply a moment
                // before the evidence for it.
                if let Some(html) = &html {
                    store.put_panel(q, html, &assets)?;
                }
                Ok(())
            })?;
            if q.routed_task.is_none() {
                eprintln!("replied on {} — waiting for the owner again", q.short());
            }
            q
        }
        None => {
            let mut q = ask::Question::new(run, node, seat, summary, detail, choices);
            q.legacy_foreground = true;
            q.actions = actions;
            // Recorded once, here, so a later `magi ask --wait` enforces the
            // deadline this call actually asked with, not whatever `--timeout`
            // or the config default happens to say when it is called.
            q.answer_timeout = budget.as_secs();
            // Where the seat stood, so the daemon waiter can resume it from
            // there if this process is gone by the time the owner speaks.
            q.cwd = std::env::current_dir()
                .ok()
                .map(|d| d.to_string_lossy().into_owned());
            // The panel is attached before the question is filed: a question
            // that appears on the phone a moment before its evidence does is a
            // question the owner answers without the evidence.
            if let Some(path) = &panel {
                let html = std::fs::read_to_string(path)
                    .with_context(|| format!("read {}", path.display()))?;
                store.put_panel(&mut q, &html, &assets)?;
            }
            store.put(&mut q)?;
            if q.routed_task.is_none() {
                eprintln!("asked {} — waiting for the owner", q.short());
            }
            q
        }
    };

    if q.routed_task.is_some() {
        println!(
            "Posted decision {} to the task chat outbox; finish this turn without waiting.",
            q.id
        );
        return Ok(());
    }

    // A merge approval's or release-watch question's deadline is fixed at
    // `asked_at + answer_timeout` (the instant land / the watcher abandons it),
    // whatever this process's config or a reply says.
    let budget = if magi::deputy::fixed_clock(&q) && q.answer_timeout > 0 {
        remaining_answer_budget(q.asked_at, q.answer_timeout)
    } else {
        budget
    };
    match ask::ask_and_wait(&mut q, &store, budget).await? {
        ask::Wait::Answered(answer) => {
            ask::deliver_answer(&store, &mut q, &answer, &mut std::io::stdout())?;
            Ok(())
        }
        // Not an answer: the run can go on, but the decision the caller was
        // waiting for has not been made. Exit zero, so the agent CLIs that
        // invoke this do not read a stopped conversation as a failed command
        // and retry it, and print both what the owner said and the exact way
        // to keep talking.
        ask::Wait::Replied(said) => {
            println!(
                "the owner replied without deciding yet:\n\n{said}\n\n\
                 continue the conversation with:\n  magi ask --thread {} \
                 --summary \"...\"",
                q.id
            );
            ask::hand_over(&store, &mut q);
            Ok(())
        }
        // Also not an answer, and also not a failure: this call's own slice
        // ran out, not the owner's patience, and the question is still open
        // on disk. Exit zero for the same reason `Replied` does - a shell
        // tool must not read this as a failed command - and say exactly how
        // to pick the same wait back up.
        ask::Wait::Pending => {
            println!(
                "no answer yet — this call's wait slice ran out, not the \
                 question's answer_timeout. Pick the same wait back up with:\n  \
                 magi ask --wait {}",
                q.short()
            );
            Ok(())
        }
        ask::Wait::Abandoned => bail!(
            "question {} went unanswered for {}s; it is recorded as abandoned",
            q.short(),
            budget.as_secs()
        ),
    }
}

/// `magi ask --settle <id> --choice <label>`: a question's deputy recording
/// the option the owner's own words decided.
///
/// The seat is `MAGI_SEAT`, set only by `agent::invoke`, so it cannot be
/// claimed from a shell; [`ask::Question::settle_by_deputy`] compares it with
/// the seat recorded on the question.
fn ask_settle_cmd(
    store: &ask::Questions,
    id: &str,
    choices: &[String],
    note: Option<&str>,
) -> Result<()> {
    let [label] = choices else {
        bail!("give exactly one --choice: the option the owner's words decided");
    };
    if std::env::var("MAGI_NODE").as_deref() != Ok(magi::deputy::NODE) {
        bail!("only a question's deputy may settle a question");
    }
    let seat = std::env::var("MAGI_SEAT").unwrap_or_default();
    let resolved = store.resolve_id(id)?;
    store.update(&resolved, |q| q.settle_by_deputy(&seat, label, note))?;
    println!("settled on `{label}`; the daemon applies it from here");
    if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
        println!("note recorded for the owner: {note}");
    }
    Ok(())
}

/// `magi ask --wait <id>`: resume waiting on a question this run already
/// asked, with nothing new to say.
///
/// Mirrors `--thread`'s ownership check for the same reason - the record on
/// disk says which run may still act on this question - but files no reply:
/// the previous wait's slice simply ran out.
///
/// The deadline enforced here is anchored on [`ask::Question::asked_at`],
/// never on when this call happens to start - see [`ask::resume_wait`] for
/// why stacking `--wait` calls must not be a way to buy a question a longer
/// `answer_timeout` than the first ask set.
async fn ask_wait_cmd(
    store: &ask::Questions,
    cfg: &Config,
    timeout: Option<u64>,
    id: &str,
) -> Result<()> {
    let run = std::env::var("MAGI_RUN").unwrap_or_default();
    let node = std::env::var("MAGI_NODE").unwrap_or_else(|_| "ask".to_owned());
    if let Some(why) = asking_is_not_this_seat_s_job(&node) {
        bail!(why);
    }

    let resolved = store.resolve_id(id)?;
    let mut q = store.get_for_effects(&resolved)?;
    question_belongs_to_this_run(&q, &run, "wait on")?;
    if q.routed_task.is_some() {
        println!(
            "Decision {} is routed to the task chat; finish without waiting.",
            q.id
        );
        return Ok(());
    }
    // The owner may have answered - or the question may have been abandoned
    // out from under it - in the gap between an earlier call reporting
    // `Wait::Pending` and this one being run. Either is a real outcome, not
    // an error, and the answer must come out exactly as it would have if
    // this call's own wait had found it.
    if let Some(answer) = resolved_before_the_wait_even_starts(&q)? {
        ask::deliver_answer(store, &mut q, &answer, &mut std::io::stdout())?;
        return Ok(());
    }

    let total = answer_timeout_for_wait(&q, timeout.unwrap_or(cfg.graph.answer_timeout));
    // A merge approval's clock never restarts on a reply (see `deputy::deadline`).
    let from = if magi::deputy::fixed_clock(&q) {
        q.asked_at
    } else {
        jiff::Timestamp::from_second(q.last_activity()).unwrap_or(q.asked_at)
    };
    let remaining = remaining_answer_budget(from, total);

    eprintln!("resuming the wait on {} — waiting for the owner", q.short());
    match ask::resume_wait(&mut q, store, remaining).await? {
        ask::Wait::Answered(answer) => {
            ask::deliver_answer(store, &mut q, &answer, &mut std::io::stdout())?;
            Ok(())
        }
        ask::Wait::Replied(said) => {
            println!(
                "the owner replied without deciding yet:\n\n{said}\n\n\
                 continue the conversation with:\n  magi ask --thread {} \
                 --summary \"...\"",
                q.id
            );
            ask::hand_over(store, &mut q);
            Ok(())
        }
        ask::Wait::Pending => {
            println!(
                "no answer yet — this call's wait slice ran out, not the \
                 question's answer_timeout. Pick the same wait back up with:\n  \
                 magi ask --wait {}",
                q.short()
            );
            Ok(())
        }
        ask::Wait::Abandoned => bail!(
            "question {} went unanswered for {total}s since it was first \
             asked; it is recorded as abandoned",
            q.short(),
        ),
    }
}

/// Refuse `--thread` or `--wait` on a question a different run asked.
///
/// A question belongs to the run that asked it: a different run replying or
/// resuming its wait would be a stranger continuing someone else's
/// conversation, and the owner has no way to tell the two apart on the card.
/// An empty `run` is never refused - outside a graph node (a human at a
/// terminal, `magi doctor`, a test) there is no run to compare against, and
/// the check exists to protect one run's conversation from another, not to
/// lock the terminal out.
fn question_belongs_to_this_run(q: &ask::Question, run: &str, verb: &str) -> Result<()> {
    if !run.is_empty() && run != q.run {
        bail!(
            "question {} belongs to run {}, not this one ({run}); only the \
             run that asked can {verb} it",
            q.short(),
            q.run
        );
    }
    Ok(())
}

/// How much of a question's `answer_timeout` is left, anchored on
/// [`ask::Question::asked_at`] rather than on when this call happens to
/// start.
///
/// This is what keeps `--wait` from being a way to extend a question's life
/// one slice at a time: each call recomputes the remaining budget from the
/// same fixed point, so ten stacked calls spend the same total wait as one
/// unsliced call would have. Saturates at zero rather than going negative -
/// a call made after the deadline already passed hands `resume_wait` a
/// budget of nothing, which lands on the abandon path on its very first
/// check rather than panicking on an underflowed duration.
fn remaining_answer_budget(asked_at: jiff::Timestamp, answer_timeout: u64) -> std::time::Duration {
    let elapsed = (jiff::Timestamp::now().as_second() - asked_at.as_second()).max(0) as u64;
    std::time::Duration::from_secs(answer_timeout.saturating_sub(elapsed))
}

/// The `answer_timeout` a resumed wait must enforce: the value the question
/// was actually first asked with, never whatever `--timeout` or the config
/// happens to say at the moment `--wait` is called.
///
/// Without this, a question filed with an explicit `--timeout` shorter (or
/// longer) than the config's `answer_timeout` would silently pick up the
/// config's number the moment a later `--wait` omitted `--timeout` itself -
/// stretching or shrinking the deadline the first ask actually set, exactly
/// what stacking `--wait` calls must never do. `fallback` only applies to a
/// question with nothing recorded (`answer_timeout == 0`): one written
/// before this field existed, or filed by a flow - land's merge-approval
/// gate - that never resumes a sliced wait and so never sets it.
fn answer_timeout_for_wait(q: &ask::Question, fallback: u64) -> u64 {
    if q.answer_timeout > 0 {
        q.answer_timeout
    } else {
        fallback
    }
}

/// What to do about a question that is no longer open, before a resumed wait
/// ever polls anything: `Ok(Some(answer))` is what to print and exit on,
/// `Ok(None)` means still open, keep going, and `Err` names why there is
/// nothing left to wait for.
///
/// The owner can answer (or the question can be abandoned by something else
/// entirely - a deleted run, most often) in the gap between one call
/// reporting [`ask::Wait::Pending`] and the next `--wait` picking the
/// question back up. That answer is not an error to report - it is exactly
/// what a wait that never got interrupted would have returned - so it has to
/// be checked before `resume_wait` ever starts polling, not folded into "the
/// question must still be open" as a blanket refusal.
fn resolved_before_the_wait_even_starts(q: &ask::Question) -> Result<Option<String>> {
    if q.status.open() {
        return Ok(None);
    }
    match q.resolution() {
        Some(answer) => Ok(Some(answer)),
        None => bail!(
            "question {} is already {}; there is nothing left to wait for",
            q.short(),
            q.status.as_str()
        ),
    }
}

/// `magi answer`: reply or ask back from the terminal, so the phone is a
/// convenience and never the only way to unblock a run.
struct AnswerArgs {
    id: Option<String>,
    reply: Option<String>,
    title: Option<String>,
    say: Option<String>,
    ask_chat: bool,
    list: bool,
    reply_other: Option<String>,
}

async fn answer_cmd(args: AnswerArgs) -> Result<()> {
    let AnswerArgs {
        id,
        reply,
        title,
        say,
        ask_chat,
        list,
        reply_other,
    } = args;
    let store = ask::Questions::open();
    let open: Vec<ask::Question> = store
        .list()
        .into_iter()
        .filter(|q| q.status.open())
        .collect();

    if list
        || (id.is_none() && reply.is_none() && reply_other.is_none() && say.is_none() && !ask_chat)
    {
        if open.is_empty() {
            println!("nothing is waiting on you");
            return Ok(());
        }
        for q in &open {
            println!("{}  {}", q.short(), q.summary);
            if q.free_text() {
                println!("      free text");
            } else {
                println!("{}", q.reply_guidance());
            }
        }
        return Ok(());
    }

    let q = match id {
        Some(id) => store.get(&id)?,
        // Oldest first: the question that has been blocking longest.
        None => open
            .into_iter()
            .next_back()
            .context("nothing is waiting on you")?,
    };

    // The owner's request, typed in a terminal or carried out by a chat agent,
    // is recorded as an ordinary answer; existing consumers act on it. A chat
    // turn's sandbox may not reach magi's stores, so a chat seat sends it over
    // its inherited control bridge exactly like `magi task control`, and the
    // launcher records it; every other caller writes the store directly.
    let node = agent_env().map(|(_, node)| node);
    let chat = node.as_deref() == Some(magi::queue::CHAT_NODE);

    if let Some(text) = reply_other {
        let report = if chat {
            control_from_chat(magi::chat_control::Operation::ReplyOther {
                question: q.id.clone(),
                text,
            })
            .await?
        } else {
            magi::consult::reply_other(&store, &q.id, &text)?
        };
        println!("{report}");
        return Ok(());
    }

    if ask_chat {
        let talks = magi::talk::Talks::open();
        let tasks = Queue::open().list();
        let talk = magi::consult::origin_talk(&tasks, &talks.list(), &q)
            .context("this question has no chat to ask")?;
        // Read before anything is saved: a failure here leaves no record.
        let cfg = talk.config()?;
        match magi::consult::start_turn(&store, &talks, &q, &talk, &cfg).await? {
            magi::consult::Started::Answered => println!(
                "handed {} to chat {} — the chat's turn has run",
                q.short(),
                talk.short()
            ),
            magi::consult::Started::Busy => bail!(
                "chat {}: a turn is already running in another process; nothing was changed, try again later",
                talk.short()
            ),
            magi::consult::Started::Nothing => {
                println!("{} was already handed to the chat", q.short())
            }
        }
        return Ok(());
    }

    if let Some(body) = say {
        // Not a decision: the question stays open and the run stays parked,
        // waiting on the agent's `magi ask --thread` rather than on the owner.
        let repo = std::env::current_dir()?;
        let cfg = Config::discover(&repo, None).ok().map(|(cfg, _)| cfg);
        store.update(&q.id, |r| {
            magi::question_delivery::require(&store, r, cfg.as_ref())?;
            r.say(body)
        })?;
        println!("sent to {} — waiting for the agent's reply", q.short());
        return Ok(());
    }

    if reply.is_none() && (!q.status.open() || q.consult_outcome.is_some()) {
        // Nothing left to answer: show what was decided and what the deputy
        // reported beside it.
        print_question_record(&q);
        return Ok(());
    }

    let reply = reply.context("give the answer with --reply, or ask back with --say")?;
    // Routing, not consent: a routed decision belongs to the task chat. The
    // owner may answer it from a terminal and any chat may record it, but an
    // unattended agent seat (implementer, reviewer, ...) may not.
    anyhow::ensure!(
        q.routed_task.is_none() || q.merge_target.is_some() || node.is_none() || chat,
        "task decisions are free text in the task chat; its agent records them with `magi task control decide`"
    );
    let report = if chat {
        control_from_chat(magi::chat_control::Operation::Answer {
            question: q.id.clone(),
            reply,
            title,
        })
        .await?
    } else {
        ask::record_answer(&store, &q.id, &reply, title.as_deref())?
    };
    println!("{report}");
    Ok(())
}

/// Only launched chats need the bridge; agent environment variables alone
/// are also used as provenance by ordinary terminal commands.
fn set_task_immediate(q: &Queue, id: &str, clear: bool) -> Result<Task> {
    let resolved = q.resolve_id(id)?;
    let _claim = q.claim(&resolved).with_context(|| {
        format!("task {resolved} is claimed; wait until the daemon releases it, then retry while queued or held")
    })?;
    let mut t = q.get(&resolved)?;
    t.set_immediate(!clear)?;
    q.put(&mut t)?;
    Ok(t)
}

fn chat_has_control_channel() -> bool {
    std::env::var("MAGI_NODE").as_deref() == Ok(queue::CHAT_NODE)
        && magi::chat_control::has_channel()
}

/// Send a chat seat's task filing or answer through [`magi::chat_control::dispatch`]:
/// the turn's inherited bridge when it has one, the same authorized local
/// route otherwise. Only an open standing chat may.
fn control_from_chat(
    operation: magi::chat_control::Operation,
) -> std::pin::Pin<Box<dyn Future<Output = Result<String>> + Send>> {
    Box::pin(async move {
        let talks = magi::talk::Talks::open();
        let talk = magi::chat_control::authorize(
            &talks,
            &std::env::var("MAGI_RUN").unwrap_or_default(),
            magi::queue::CHAT_NODE,
        )?;
        magi::chat_control::dispatch(
            &Queue::open(),
            &magi::run::home(),
            &talks,
            &talk.id,
            operation,
        )
        .await
    })
}

/// The record of a question that is no longer open: its status, answer and
/// thread, a deputy's note indented under the turn it belongs to.
fn print_question_record(q: &ask::Question) {
    println!("{}  {}", q.short(), q.summary);
    println!("      status: {}", q.status.as_str());
    if let Some(outcome) = &q.consult_outcome {
        println!("      consultation ended: {}", outcome.text);
        println!("      note only: question and waiter unchanged; no choice action executed");
    }
    if let Some(answer) = &q.answer {
        let (kind, text) = match answer {
            ask::Answer::Choice(text) => ("chosen", text),
            ask::Answer::Text(text) => ("answer", text),
        };
        println!("      {kind}: {}", text.trim().replace('\n', "\n        "));
    }
    for t in &q.thread {
        let who = if t.who == ask::Who::Operator {
            "owner"
        } else {
            "agent"
        };
        println!("      {who}: {}", t.body.trim().replace('\n', "\n        "));
        if let Some(note) = &t.note {
            println!(
                "          note: {}",
                note.replace('\n', "\n                ")
            );
        }
    }
}

/// The `magi task` verbs.
/// Refuse to start or file work that names a branch, commit or pull request
/// unfinished work already owns. Runs before anything is written, so a refusal
/// leaves no trace; `--force` skips it. The claims of `superseded` reviews
/// (see [`magi::dupes::superseded_reviews`]) do not count.
#[allow(clippy::too_many_arguments)]
async fn refuse_duplicates(
    q: &Queue,
    runs: &Path,
    repo: &Path,
    text: &str,
    review_branch: Option<&str>,
    ignore_task: Option<&str>,
    cfg: Option<&Config>,
    superseded: &[magi::dupes::Superseded],
) -> Result<()> {
    let hits = magi::dupes::without_superseded(
        q,
        magi::dupes::check(q, runs, repo, text, review_branch, ignore_task),
        superseded,
    );
    let screened = magi::dupes::screen_with_config(hits, text, review_branch, repo, cfg)
        .await
        .map_err(|dup| {
            anyhow::anyhow!(
                "{}",
                dup.render(
                    "Nothing was filed. If it is not a duplicate, repeat the command with --force; \
                     an agent should tell the operator about this instead of forcing it."
                )
            )
        })?;
    if let magi::dupes::Screened::Unjudged(why) = screened {
        eprintln!("note: duplicate-work judgement unavailable ({why}); filed anyway");
    }
    Ok(())
}

fn print_task_wait(report: &magi::task_wait::Report) {
    use magi::task_wait::Outcome;
    let status = match report.status {
        Outcome::Done => "done",
        Outcome::Held => "held",
        Outcome::Decision => "decision needed",
        Outcome::Blocked => "blocked",
        Outcome::Removed => "removed",
        Outcome::Outdated => "outdated (magi was updated; wait again)",
        Outcome::Timeout => "timeout",
    };
    println!("{status}  {}", report.task);
    let pr = report.pr.as_ref().map(|url| match &report.pr_state {
        Some(state) => format!("{url} ({state})"),
        None => url.clone(),
    });
    for (label, value) in [
        ("title", report.title.as_deref()),
        ("state", report.state),
        ("reason", report.reason.as_deref()),
        ("run", report.run.as_deref()),
        ("pr", pr.as_deref()),
        ("summary", report.summary.as_deref()),
        ("result", report.result.as_deref()),
    ] {
        if let Some(value) = value {
            println!("{label:<9} {value}");
        }
    }
    for decision in &report.decisions {
        println!("decision  {} - {}", decision.id, decision.reason);
    }
}

async fn task_cmd(command: TaskCmd) -> Result<()> {
    task_cmd_on(command, Queue::open()).await
}

/// [`task_cmd`], against an explicit queue rather than the operator's own -
/// what makes `--solo` testable without pinning the process-global home
/// `Queue::open` reads, which only the first caller in the binary may do (see
/// `run::set_home`'s doc and `run_rm_cmd_guards_and_removes`, the test that
/// already claims that spot).
fn task_cmd_on(
    command: TaskCmd,
    q: Queue,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
    // Select ordinary file writes before constructing the shared dispatcher.
    // Its debug poll frame reserves locals for every command, including cold
    // run-recovery paths; boxing that frame alone does not bound its stack use.
    match command {
        TaskCmd::Add {
            standing,
            sources,
            instruction,
            file,
            issue,
            title,
            priority,
            repo,
            investigation,
            hold,
            solo,
            urgent,
            immediate,
            request,
            attach,
            force,
            json,
            implementers,
            build_cache,
        } => Box::pin(async move {
            let recovery = standing.standing_task.is_some();
            let has_channel = chat_has_control_channel();
            let chat_immediate = immediate
                && !recovery
                && !magi::chat_control::standing_turn()
                && has_channel
                && std::env::var("MAGI_RUN")
                    .ok()
                    .is_some_and(|v| !v.is_empty());
            let terminal_owner = !recovery
                && !has_channel
                && !magi::chat_control::standing_turn()
                && !magi::chat_control::has_channel()
                && std::env::var_os("MAGI_RUN").is_none()
                && std::env::var_os("MAGI_NODE").is_none()
                && std::env::var_os("MAGI_SEAT").is_none()
                && !magi::worker::INVOCATION_ENV
                    .iter()
                    .any(|key| std::env::var_os(key).is_some());
            let immediate_request = if immediate {
                if chat_immediate {
                    let req = request.context(
                        "immediate task filing from an owner chat requires --request <id> over the authenticated chat control channel; reuse the exact same ID and arguments after an uncertain result",
                    )?;
                    ensure!(
                        magi::ask::valid_asset_name(&req),
                        "immediate filing --request must be a safe filename of at most 64 bytes"
                    );
                    Some(req)
                } else {
                    ensure!(
                        terminal_owner,
                        "--immediate is owner-only and cannot be enabled by agent seats, chats, or standing recovery"
                    );
                    ensure!(
                        request.is_none(),
                        "--request is only supported for immediate task filing over an authenticated chat control channel"
                    );
                    None
                }
            } else {
                ensure!(
                    request.is_none(),
                    "--request requires --immediate in an authenticated owner chat turn"
                );
                None
            };
            ensure!(
                !recovery
                    || (!force
                        && issue.is_none()
                        && build_cache.is_none()
                        && !immediate
                        && immediate_request.is_none()
                        && std::env::var("MAGI_NODE").as_deref() == Ok(queue::CHAT_NODE)),
                "standing fix filing requires a chat turn and cannot use --force, --issue, --build-cache, or --immediate"
            );
            if let Some(why) = mistyped_command(
                "magi task add",
                &instruction,
                had_separator(),
                subcommand_words(),
            ) {
                bail!(why);
            }
            let text = task_text(&instruction, file.as_deref(), issue).await?;
            if instruction.is_empty() && file.is_none() && issue.is_none() {
                // The guard above never saw this: no positional words were
                // given, so `task_text` fell back to stdin, and the same
                // command-shaped mistake reaches here just as easily piped in
                // (`echo list | magi task add --solo`) as typed on the argv.
                guard_free_form_text("magi task add", &text, had_separator(), subcommand_words())?;
            }
            let title = title.unwrap_or_else(|| queue::title_from(&text, 72));
            let source = task_source();
            let issue = task_issue(issue).await;
            // Checked and stored as an absolute path here, not left for
            // `serve` to discover: the daemon that runs this task has its
            // own working directory, so a bad `--repo` must fail while a
            // human is still looking at the terminal, not two attempts and
            // a `held` later as an opaque OS error from a failed git spawn.
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let repo = if recovery {
                resolve_repo_with_clone(&repo, &cwd, Some(&text), false).await?
            } else {
                resolve_repo(&repo, &cwd, Some(&text)).await?
            };
            let mut chat_cfg = None;
            if !force && !recovery && !chat_immediate {
                let home = q
                    .root()
                    .parent()
                    .map_or_else(PathBuf::new, Path::to_path_buf);
                chat_cfg = Config::discover(&repo, None).ok().map(|(c, _)| c);
                // A merge approval's deputy files follow-ups of the very run
                // that approval is about: that run's own claims are not a rival.
                let own = deputy_own_task(&q, &source);
                refuse_duplicates(
                    &q,
                    &home.join("runs"),
                    &repo,
                    &text,
                    None,
                    own.as_deref(),
                    chat_cfg.as_ref(),
                    &[],
                )
                .await?;
            }
            let selected = if sources.supplied() {
                if chat_cfg.is_none() {
                    chat_cfg = Some(Config::discover(&repo, None)?.0);
                }
                sources.resolve(&repo, chat_cfg.as_ref().unwrap()).await?
            } else {
                Default::default()
            };
            let task = if recovery || has_channel {
                let filing = Box::new(magi::chat_control::Filing {
                    title,
                    instruction: text,
                    repo,
                    investigation,
                    source,
                    issue,
                    sources: selected,
                    hold,
                    priority,
                    solo,
                    urgent,
                    implementers,
                    build_cache,
                    attach: absolute_paths(&attach, &cwd),
                });
                let operation = if let Some(request) = immediate_request {
                    magi::chat_control::Operation::AddImmediate {
                        request,
                        filing,
                        force,
                    }
                } else {
                    standing.wrap(magi::chat_control::Operation::Add { filing })
                };
                let response = Box::pin(control_from_chat(operation)).await?;
                serde_json::from_str::<Task>(&response)?
            } else {
                let mut task = Task::new(title, text, repo, source);
                task.issue = issue;
                task.investigation = investigation;
                task.sources = selected;
                if let Some(reason) = hold {
                    task.hold_manual(Some(reason));
                }
                task.priority = priority;
                task.solo = solo;
                task.urgent = urgent;
                task.immediate = immediate;
                if implementers.is_some() || build_cache.is_some() {
                    task.overrides = Some(magi::queue::RunOverrides {
                        inherit_daemon_options: implementers.is_none(),
                        candidates: implementers,
                        build_cache,
                        ..Default::default()
                    });
                }
                let chat_cfg = magi::task_chat::prepare_filing_with_config(&q, &mut task, chat_cfg);
                if !attach.is_empty() {
                    let attach = absolute_paths(&attach, &cwd);
                    q.attach_and_put(&mut task, &attach)?;
                } else {
                    q.put(&mut task)?;
                }
                magi::task_chat::finish_filing(&q, &mut task, chat_cfg.as_ref());
                task
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&task)?);
            } else {
                let mode_tag = match (task.immediate, task.urgent) {
                    (true, true) => " immediate urgent",
                    (true, false) => " immediate",
                    (false, true) => " urgent",
                    (false, false) => "",
                };
                println!(
                    "filed {} [{}]{} {}",
                    task.short(),
                    task.source_label(),
                    mode_tag,
                    task.title
                );
            }
            Ok(())
        }),
        TaskCmd::Edit {
            id,
            instruction,
            file,
            title,
            attach,
        } => Box::pin(async move {
            if let Some(why) = mistyped_command(
                &format!("magi task edit {id}"),
                &instruction,
                had_separator(),
                subcommand_words(),
            ) {
                bail!(why);
            }
            let resolved = q.resolve_id(&id)?;
            let _claim = q
                .claim(&resolved)
                .with_context(|| format!("task {resolved} is claimed by a running daemon"))?;
            let mut t = q.get(&resolved)?;
            if !attach.is_empty() && instruction.is_empty() && file.is_none() && title.is_none() {
                if !matches!(t.status, TaskStatus::Queued | TaskStatus::Held) {
                    bail!(
                        "task {} is {}; only a queued or held task can be edited",
                        t.short(),
                        t.status.as_str()
                    );
                }
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                q.attach_and_put(&mut t, &absolute_paths(&attach, &cwd))?;
                println!("edited {} {}", t.short(), t.title);
                return Ok(());
            }
            let text = task_text(&instruction, file.as_deref(), None).await?;
            if instruction.is_empty() && file.is_none() {
                // Same stdin gap as `task add`: no positional words means
                // `task_text` read the new instruction from stdin, and the
                // guard above never saw it.
                guard_free_form_text(
                    &format!("magi task edit {id}"),
                    &text,
                    had_separator(),
                    subcommand_words(),
                )?;
            }
            let title = title.unwrap_or_else(|| queue::title_from(&text, 72));
            t.edit(title, text)?;
            if !attach.is_empty() {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                q.attach_and_put(&mut t, &absolute_paths(&attach, &cwd))?;
            } else {
                q.put(&mut t)?;
            }
            println!("edited {} {}", t.short(), t.title);
            Ok(())
        }),
        command => Box::pin(task_cmd_inner(command, q)),
    }
}

async fn task_cmd_inner(command: TaskCmd, q: Queue) -> Result<()> {
    match command {
        TaskCmd::Add { .. } | TaskCmd::Edit { .. } => {
            unreachable!("file writes are dispatched before the shared command future")
        }
        TaskCmd::Reassign { id, repo } => {
            if std::env::var("MAGI_NODE").as_deref() == Ok("chat") {
                println!(
                    "{}",
                    control_from_chat(magi::chat_control::Operation::Reassign { task: id, repo })
                        .await?
                );
            } else {
                magi::repair_budget::authorize_terminal()?;
                let task = magi::task_reassign::reassign(
                    &q,
                    &magi::run::home(),
                    &std::env::current_dir()?,
                    &id,
                    &repo,
                    "terminal",
                )
                .await?;
                println!("{} -> {}", task.short(), task.repo.display());
                for note in magi::task_reassign::advisory_notes(&task, &magi::run::home()) {
                    println!("  {note}");
                }
            }
            Ok(())
        }
        TaskCmd::Sources { id, sources, clear } => {
            anyhow::ensure!(
                clear || sources.supplied(),
                "specify --clear, --start-from or --pick-commit"
            );
            let id = q.resolve_id(&id)?;
            let _claim = q
                .claim(&id)
                .context("task is claimed by a running process")?;
            let mut task = q.get(&id)?;
            anyhow::ensure!(
                matches!(task.status, TaskStatus::Queued | TaskStatus::Held),
                "hold the task before changing sources"
            );
            anyhow::ensure!(
                task.review_of.is_none()
                    && task.review_branch.is_none()
                    && task.pr_recovery.is_none()
                    && task.replacement.is_none(),
                "use the existing review/recover-pr workflow for this task"
            );
            // Inspect every attempt: no source edit may silently replace useful work.
            for run in &task.runs {
                let state = RunState::load(run)?;
                anyhow::ensure!(
                    state.prep_complete == Some(false) && state.candidates.is_empty(),
                    "run {run} may contain useful work; use explicit review/recover-pr instead"
                );
            }
            let selected = if clear {
                Default::default()
            } else {
                let explicit = task.overrides.as_ref().and_then(|o| o.config.as_deref());
                let (cfg, _) = Config::discover(&task.repo, explicit)?;
                sources.resolve(&task.repo, &cfg).await?
            };
            task.sources = selected;
            q.put(&mut task)?;
            println!(
                "updated sources for {}; release the held task to retry preparation",
                task.short()
            );
            Ok(())
        }

        TaskCmd::List { all, json } => {
            let tasks: Vec<Task> = q
                .list()
                .into_iter()
                .filter(|t| all || t.status != TaskStatus::Done)
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&tasks)?);
                return Ok(());
            }
            if tasks.is_empty() {
                println!("queue empty");
                return Ok(());
            }
            // Only queried once, and only for the human-readable listing:
            // `--json` stays a faithful dump of `Task` itself, with nothing
            // triage-specific spliced in that is not on the task's own record.
            let home = q
                .root()
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map_or_else(magi::run::home, Path::to_path_buf);
            let questions_store = ask::Questions::at(home.join("questions"));
            let waiting_on_triage = triage::open_task_ids(&questions_store);
            // Built from the full listing, not the filtered one: a `done`
            // dependency must still read as resolved rather than missing.
            let inventory = magi::blockers::Inventory::load(&q, &questions_store);
            let admission_snapshot =
                magi::daemon::AdmissionSnapshot::capture(&home, jiff::Timestamp::now());
            for t in &tasks {
                let attempts = if t.attempts > 0 {
                    format!(" x{}", t.attempts)
                } else {
                    String::new()
                };
                let question = if waiting_on_triage.contains(&t.id) {
                    "  [triage question open, see `magi answer --list`]"
                } else {
                    ""
                };
                let immediate = if t.immediate { " [immediate]" } else { "" };
                let urgent = if t.urgent { " [urgent]" } else { "" };
                let admission = admission_snapshot.evaluate(t, &q, Some(&inventory), &home);
                let admission_tag = if t.immediate || admission.reservation_lane.is_some() {
                    format!("  [{}]", admission.label)
                } else {
                    String::new()
                };
                let waits = inventory.waits_on(t);
                let waits = if waits.is_empty() {
                    String::new()
                } else if inventory.stuck_roots(t).is_empty() {
                    format!("  [blocked on {}]", waits.join(", "))
                } else {
                    format!("  [blocked on {} - STUCK]", waits.join(", "))
                };
                let landing = magi::landing::annotation(t)
                    .map(|n| format!("  [{n}]"))
                    .unwrap_or_default();
                println!(
                    "{}  {:<9}{:<4} {:<14} {}{immediate}{urgent}{admission_tag}{question}{waits}{landing}",
                    t.short(),
                    t.status.as_str(),
                    attempts,
                    t.source_label(),
                    t.title
                );
            }
            Ok(())
        }

        TaskCmd::Show { id, json } => {
            let t = q.get(&id)?;
            let home = q
                .root()
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map_or_else(magi::run::home, Path::to_path_buf);
            let inv = (t.status == TaskStatus::Blocked).then(|| {
                let questions = ask::Questions::at(home.join("questions"));
                magi::blockers::Inventory::load_for(&q, &questions, &t)
            });
            let admission = magi::daemon::AdmissionSnapshot::capture(&home, jiff::Timestamp::now())
                .evaluate(&t, &q, inv.as_ref(), &home);
            let (mode, source) = task_build_cache(&t);
            let stale_pr_attention = t.stale_pr_attention(&home);
            if json {
                let mut view = serde_json::to_value(&t)?;
                view["effective_build_cache"] =
                    serde_json::json!({ "mode": mode, "source": source });
                view["admission"] = serde_json::to_value(&admission)?;
                if let Some(detail) = &stale_pr_attention {
                    view["attention"] = serde_json::Value::String(detail.clone());
                }
                println!("{}", serde_json::to_string_pretty(&view)?);
                return Ok(());
            }
            println!("{}  {}", t.id, t.title);
            println!("status    {}", t.status.as_str());
            if let Some(detail) = stale_pr_attention {
                println!("attention {detail}");
            }
            println!("source    {}", t.source_label());
            println!("repo      {}", t.repo.display());
            println!("priority  {}", t.priority);
            if let Some(start) = &t.sources.start_from {
                println!("start from  {} ({})", start.token, start.sha);
            }
            for pick in &t.sources.pick_commits {
                println!("pick commit {} ({})", pick.token, pick.sha);
            }
            println!(
                "immediate {}",
                if t.immediate { "enabled" } else { "disabled" }
            );
            println!(
                "urgent    {}",
                if t.urgent { "enabled" } else { "disabled" }
            );
            println!("admission {}", admission.label);
            if let Some(lane) = admission.reservation_lane {
                println!(
                    "lane      {}{}",
                    lane,
                    if admission.standalone {
                        " (standalone)"
                    } else {
                        ""
                    }
                );
            }
            if let Some(mode) = mode {
                println!("build cache (new run)  {mode} ({source})");
            } else {
                println!("build cache (new run)  unknown (configuration unavailable)");
            }
            println!("attempts  {}", t.attempts);
            if t.investigation {
                println!("kind      investigation (no landing required)");
            }
            if let Some(result) = t.current_investigation_result() {
                println!("result    {result}");
            }
            if let Some(note) = magi::landing::annotation(&t) {
                println!("landing   {note}");
            }
            let attachments = q.attachment_paths(&t);
            if !attachments.is_empty() {
                println!("attachments:");
                for p in &attachments {
                    println!("  {}", p.display());
                }
            }
            for failure in &t.startup_failures {
                println!(
                    "startup failed {} at {} (not execution history)",
                    failure.run, failure.stage
                );
            }
            if !t.runs.is_empty() {
                println!("runs      {}", t.runs.join(", "));
            }
            if t.completion_history.is_empty() && t.status == queue::TaskStatus::Done {
                println!("completion audit: unavailable (legacy task)");
            }
            for event in &t.completion_history {
                println!(
                    "completion audit: {} {:?} by {:?} from {} ({})",
                    event.at,
                    event.action,
                    event.actor,
                    event.prior_status.as_str(),
                    event.occurrence,
                );
                if let Some(reason) = &event.reason {
                    println!("  reason: {reason}");
                }
                if let Some(run) = &event.run {
                    println!(
                        "  run {}: {:?}, PR {:?} {:?}",
                        run.id, run.status, run.pr_url, run.pr_state
                    );
                }
                for error in &event.unavailable_runs {
                    println!("  unavailable retained evidence: {error}");
                }
            }
            if let Some(e) = &t.last_error {
                println!("last      {e}");
            }
            if let Some(r) = &t.park_reason {
                println!("parked    {r}");
            }
            if let Some(r) = &t.hold_reason {
                println!("held for  {r}");
            }
            if let Some(source) = t.hold_source {
                println!("hold source  {}", source.label());
            }
            if !t.blocked_by.is_empty() {
                let questions_store = ask::Questions::open();
                let missing = queue::missing_blockers(&q, &questions_store, &t.blocked_by);
                let annotated: Vec<String> = t
                    .blocked_by
                    .iter()
                    .map(|id| {
                        if missing.contains(id) {
                            format!("{id} (no longer exists)")
                        } else {
                            id.clone()
                        }
                    })
                    .collect();
                println!("blocked on {}", annotated.join(", "));
                let inventory = magi::blockers::Inventory::load(&q, &questions_store);
                let chain = inventory.waits_on(&t);
                if !chain.is_empty() {
                    println!("chain     {}", chain.join(", "));
                }
                let roots = inventory.stuck_roots(&t);
                if !roots.is_empty() {
                    let names: Vec<&str> = roots
                        .iter()
                        .map(|r| r.rsplit('-').next().unwrap_or(r))
                        .collect();
                    println!(
                        "stuck     nothing in the loop will run {} - see `magi task triage`",
                        names.join(", ")
                    );
                }
                if let Some(r) = &t.block_reason {
                    println!("why       {r}");
                }
            }
            for a in &t.answers {
                println!("answered  {}: {}", a.question, a.answer);
            }
            if t.status == TaskStatus::Held
                && let Some(question) = triage::open_question_for(&ask::Questions::open(), &t.id)
            {
                println!(
                    "question  {} ({}) - {}",
                    question.short(),
                    question.choices.join(" / "),
                    question.summary
                );
            } else if t.status == TaskStatus::Held
                && triage::pending_for(&ask::Questions::open(), &t)
            {
                println!(
                    "triage    decision application or confirmation pending; see Pending decisions"
                );
            }
            if t.status == TaskStatus::Held
                && t.hold_reason
                    .as_deref()
                    .is_some_and(|r| r.contains("[triage:"))
            {
                println!(
                    "actions   `magi task release {}` to resume; `magi task rm {}` to discard (existing safety checks apply)",
                    t.short(),
                    t.short()
                );
            }
            if let Some(d) = &t.diagnostic {
                println!("\ndiagnostic\n{d}");
            }
            println!("\n{}", t.instruction.trim_end());
            Ok(())
        }

        TaskCmd::Wait { id, timeout, json } => {
            // A seat holds the very slot the task it waits for may need.
            if let Ok(node) = std::env::var("MAGI_NODE")
                && !matches!(node.as_str(), queue::CHAT_NODE | "external-chat")
            {
                bail!("`magi task wait` is unavailable inside a magi run (seat node `{node}`)");
            }
            let scheduler = magi::daemon::read_status(&magi::run::home())
                .is_some_and(|reading| reading.running(jiff::Timestamp::now()));
            if !scheduler {
                eprintln!("note: no `magi serve` is running; queued work will not progress");
            }
            let timeout = timeout.map(std::time::Duration::from_secs);
            let report = Box::pin(magi::task_wait::wait(&q, &id, timeout)).await?;
            if json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                print_task_wait(&report);
            }
            Ok(())
        }

        TaskCmd::ReconcileRepairGrant { request } => {
            if std::env::var("MAGI_NODE").as_deref() == Ok("chat") {
                println!(
                    "{}",
                    control_from_chat(magi::chat_control::Operation::ReconcileRepairGrant {
                        request
                    })
                    .await?
                );
            } else {
                magi::repair_budget::authorize_terminal()?;
                let receipt = Box::pin(magi::repair_budget::reconcile::apply(
                    &q,
                    &magi::run::home(),
                    request,
                ))
                .await?;
                println!("{}", serde_json::to_string_pretty(&receipt)?);
            }
            Ok(())
        }
        TaskCmd::InspectBaseStop { task, run } => {
            let result = Box::pin(magi::repair_budget::legacy::inspect(
                &q,
                &magi::run::home(),
                &task,
                &run,
            ))
            .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        TaskCmd::GrantRepair { request } => {
            if std::env::var("MAGI_NODE").as_deref() == Ok("chat") {
                println!(
                    "{}",
                    control_from_chat(magi::chat_control::Operation::GrantRepair { request })
                        .await?
                );
            } else {
                magi::repair_budget::authorize_terminal()?;
                // Run-state admission is large; do not embed it in every task
                // command's future, including simple queue-only operations.
                let receipt =
                    Box::pin(magi::repair_budget::grant(&q, &magi::run::home(), request)).await?;
                println!("{}", serde_json::to_string_pretty(&receipt)?);
            }
            Ok(())
        }
        TaskCmd::Control {
            op,
            decision,
            standing,
        } => {
            ensure!(
                decision.is_none() || standing.standing_task.is_none(),
                "standing authorization cannot settle an owner decision"
            );
            ensure!(
                !matches!(&op, ControlCmd::RetireClosedPr { .. }) || decision.is_none(),
                "retire-closed-pr is an independent owner operation, not an inquiry effect"
            );
            if let ControlCmd::RetireClosedPr {
                id,
                run,
                pr,
                head,
                decision_id,
                agent,
            } = &op
                && std::env::var("MAGI_NODE").as_deref() != Ok("chat")
            {
                ensure!(
                    decision.is_none()
                        && standing.standing_task.is_none()
                        && std::env::var_os("MAGI_RUN").is_none()
                        && std::env::var_os("MAGI_NODE").is_none(),
                    "retire-closed-pr requires the owner terminal"
                );
                magi::pr_recovery::replace_closed(
                    &q,
                    &magi::run::home(),
                    magi::pr_recovery::ClosedRequest {
                        task: id,
                        run,
                        pr,
                        head,
                        inquiry: decision_id,
                        agent,
                        actor: "cli",
                    },
                )
                .await?;
                println!("closed PR retirement recorded for {run}");
                return Ok(());
            }
            // Reopening is also a supported terminal operation. Other controls
            // retain their existing standing-chat authorization.
            if let ControlCmd::AdoptInstruction { run, request, head } = &op
                && std::env::var("MAGI_NODE").as_deref() != Ok("chat")
            {
                ensure!(
                    decision.is_none() && standing.standing_task.is_none(),
                    "--decision and standing authorization require a chat"
                );
                ensure!(
                    std::env::var_os("MAGI_RUN").is_none()
                        && std::env::var_os("MAGI_NODE").is_none(),
                    "adopt-instruction requires the operator terminal or authenticated chat control channel"
                );
                let result = magi::instruction_revision_control::adopt(
                    &q,
                    &magi::run::home(),
                    magi::instruction_revision_control::Request {
                        run: run.clone(),
                        head: head.clone(),
                        actor: "cli".into(),
                        request: request.clone(),
                    },
                )
                .await?;
                if result.repeated {
                    println!(
                        "This instruction adoption request was already applied to task {}; inspect its current status before continuing",
                        result.task.id
                    );
                } else {
                    println!(
                        "instruction adoption queued for {} {}; one bounded repair and fresh review will run on the existing PR",
                        result.task.short(),
                        result.task.title
                    );
                }
                return Ok(());
            }
            if let ControlCmd::Reopen { id, reason } = &op
                && std::env::var("MAGI_NODE").as_deref() != Ok("chat")
            {
                ensure!(
                    decision.is_none() && standing.standing_task.is_none(),
                    "--decision and standing authorization require a chat"
                );
                let task = magi::task_completion::reopen(
                    &q,
                    &magi::run::home(),
                    id,
                    magi::queue::CompletionActor::Cli,
                    reason,
                )
                .await?;
                println!("reopened on hold {} {}", task.short(), task.title);
                return Ok(());
            }
            let home = magi::run::home();
            let talks = magi::talk::Talks::open();
            let talk = magi::chat_control::authorize(
                &talks,
                &std::env::var("MAGI_RUN").unwrap_or_default(),
                &std::env::var("MAGI_NODE").unwrap_or_default(),
            )?;
            let talk_id = talk.id.as_str();
            use magi::chat_control as cc;
            let operation = match op {
                ControlCmd::RetireClosedPr {
                    id,
                    run,
                    pr,
                    head,
                    decision_id,
                    agent,
                } => cc::Operation::RetireClosedPr {
                    task: id,
                    run,
                    pr,
                    head,
                    inquiry: decision_id,
                    agent,
                },
                ControlCmd::Goal { command } => cc::Operation::Goal { command },
                ControlCmd::Reopen { id, reason } => cc::Operation::Reopen { task: id, reason },
                ControlCmd::Reassign { id, repo } => cc::Operation::Reassign { task: id, repo },
                ControlCmd::ReconcileRepairGrant { request } => {
                    cc::Operation::ReconcileRepairGrant { request }
                }
                ControlCmd::GrantRepair { request } => cc::Operation::GrantRepair { request },
                ControlCmd::ReconcileDecision { inquiry } => {
                    cc::Operation::ReconcileDecision { inquiry }
                }
                ControlCmd::SettleDecision {
                    inquiry,
                    reason,
                    replacement,
                } => cc::Operation::SettleDecision {
                    inquiry,
                    reason,
                    replacement,
                },
                ControlCmd::SettleStaleDecisions { reason } => {
                    cc::Operation::SettleStaleDecisions { reason }
                }
                ControlCmd::MergePr {
                    repo,
                    number,
                    head,
                    request,
                } => cc::Operation::MergePr {
                    repo,
                    number,
                    head,
                    request,
                },
                ControlCmd::Resume {
                    run,
                    sync_base_only,
                } => {
                    if sync_base_only {
                        cc::Operation::SyncBaseOnly { run }
                    } else {
                        cc::Operation::Resume { run }
                    }
                }
                ControlCmd::AdoptInstruction { run, head, request } => {
                    cc::Operation::AdoptInstruction { run, head, request }
                }
                ControlCmd::Hold { id, reason } => cc::Operation::Hold {
                    task: id,
                    reason: reason.join(" "),
                },
                ControlCmd::Release { id } => cc::Operation::Release { task: id },
                ControlCmd::Retry {
                    id,
                    title,
                    file,
                    instruction,
                } => {
                    let instruction = task_text(&instruction, file.as_deref(), None).await?;
                    cc::Operation::Retry {
                        task: id,
                        title,
                        instruction,
                    }
                }
                ControlCmd::RerunChecks {
                    run,
                    request,
                    head,
                    workflows,
                } => cc::Operation::RerunChecks {
                    run,
                    request,
                    head,
                    workflows,
                },
                ControlCmd::Decide {
                    question,
                    choice,
                    title,
                } => cc::Operation::Decide {
                    question,
                    choice,
                    title,
                },
                ControlCmd::ReconcileRetention {
                    id,
                    authority_run,
                    apply,
                } => cc::Operation::ReconcileRetention {
                    task: id,
                    authority: authority_run,
                    apply,
                },
                ControlCmd::Abandon { run } => cc::Operation::Abandon { run },
            };
            let operation = if let Some(inquiry) = decision {
                cc::Operation::ForDecision {
                    inquiry,
                    command: Box::new(operation),
                }
            } else {
                operation
            };
            println!(
                "{}",
                cc::dispatch(&q, &home, &talks, talk_id, standing.wrap(operation)).await?
            );
            Ok(())
        }

        TaskCmd::Hold { id, reason } => {
            let resolved = q.resolve_id(&id)?;
            let _claim = q
                .claim(&resolved)
                .with_context(|| format!("task {resolved} is claimed by a running daemon"))?;
            let mut t = q.get(&resolved)?;
            let reason = reason.join(" ");
            t.hold_manual((!reason.is_empty()).then_some(reason));
            q.put(&mut t)?;
            println!("held {} {}", t.short(), t.title);
            Ok(())
        }

        TaskCmd::Stop { id } => {
            match magi::daemon::stop_task(&q, &magi::run::home(), &id, None).await? {
                magi::daemon::Stopped::Settled(t) => {
                    println!(
                        "held {} {} ({})",
                        t.short(),
                        t.title,
                        queue::STOPPED_BY_OWNER
                    );
                }
                magi::daemon::Stopped::Requested(t) => println!(
                    "asked {} {} to stop at its next node boundary; it is then held ({}), \
                     not retried. Follow it with `magi task show {}`",
                    t.short(),
                    t.title,
                    queue::STOPPED_BY_OWNER,
                    t.short()
                ),
            }
            Ok(())
        }

        TaskCmd::Implementers { id, count } => {
            let resolved = q.resolve_id(&id)?;
            let _claim = q
                .claim(&resolved)
                .with_context(|| format!("task {resolved} is claimed by a running daemon"))?;
            let mut t = q.get(&resolved)?;
            t.change_implementers(count)?;
            q.put(&mut t)?;
            println!("{} implementers now {count} - {}", t.short(), t.title);
            Ok(())
        }
        TaskCmd::BuildCache { id, mode } => {
            let resolved = q.resolve_id(&id)?;
            let _claim = q
                .claim(&resolved)
                .with_context(|| format!("task {resolved} is claimed by a running daemon"))?;
            let mut t = q.get(&resolved)?;
            let mode = match mode {
                BuildCacheArg::Shared => Some(BuildCache::Shared),
                BuildCacheArg::Isolated => Some(BuildCache::Isolated),
                BuildCacheArg::Default => None,
            };
            t.change_build_cache(mode)?;
            q.put(&mut t)?;
            if let Some(mode) = mode {
                println!("{} build cache now {mode} - {}", t.short(), t.title);
            } else {
                println!("{} build cache override cleared - {}", t.short(), t.title);
            }
            Ok(())
        }
        TaskCmd::Urgent { id, clear } => {
            let resolved = q.resolve_id(&id)?;
            let _claim = q.claim(&resolved).with_context(|| {
                format!("task {resolved} is claimed; wait until the daemon releases it, then retry while queued or held")
            })?;
            let mut t = q.get(&resolved)?;
            t.set_urgent(!clear)?;
            q.put(&mut t)?;
            println!(
                "{} urgent now {} - {}",
                t.short(),
                if t.urgent { "enabled" } else { "disabled" },
                t.title
            );
            Ok(())
        }
        TaskCmd::Immediate { id, clear, request } => {
            let owner_chat = chat_has_control_channel()
                && !magi::chat_control::standing_turn()
                && std::env::var("MAGI_RUN")
                    .ok()
                    .is_some_and(|v| !v.is_empty());
            let t = if owner_chat {
                let request = request.context(
                    "changing immediate from an owner chat requires --request <id> over the authenticated chat control channel; reuse the exact same ID and arguments after an uncertain result",
                )?;
                ensure!(
                    magi::ask::valid_asset_name(&request),
                    "immediate --request must be a safe filename of at most 64 bytes"
                );
                let response = Box::pin(control_from_chat(
                    magi::chat_control::Operation::SetImmediate {
                        request,
                        task: id,
                        clear,
                    },
                ))
                .await?;
                serde_json::from_str::<Task>(&response)?
            } else {
                anyhow::ensure!(
                    request.is_none(),
                    "--request is only supported for immediate changes over an authenticated chat control channel"
                );
                anyhow::ensure!(
                    !magi::chat_control::has_channel()
                        && !magi::chat_control::standing_turn()
                        && std::env::var_os("MAGI_RUN").is_none()
                        && std::env::var_os("MAGI_NODE").is_none()
                        && std::env::var_os("MAGI_SEAT").is_none()
                        && !magi::worker::INVOCATION_ENV
                            .iter()
                            .any(|key| std::env::var_os(key).is_some()),
                    "magi task immediate is owner-only and can be used only from the terminal or an authenticated owner chat turn"
                );
                set_task_immediate(&q, &id, clear)?
            };
            println!(
                "{} immediate now {} - {}",
                t.short(),
                if t.immediate { "enabled" } else { "disabled" },
                t.title
            );
            Ok(())
        }

        TaskCmd::Investigation { id, clear } => {
            let resolved = q.resolve_id(&id)?;
            let _claim = q.claim(&resolved).with_context(|| {
                format!("task {resolved} is claimed; wait until the daemon releases it, then retry")
            })?;
            q.modify(&resolved, |t| {
                t.investigation = !clear;
                t.landing = None;
                if t.investigation
                    && t.status == queue::TaskStatus::Done
                    && t.current_investigation_result().is_none()
                {
                    let context = queue::CompletionContext::new(
                        queue::CompletionActor::Cli,
                        Some("Investigation requires findings for the current instruction".into()),
                        &magi::run::home(),
                        t,
                    );
                    t.reopen(context).expect("done task with a nonblank reason");
                }
                if t.investigation && t.has_awaiting_landing_cause() {
                    t.hold_manual(t.hold_reason.clone());
                }
                true
            })?;
            let t = q.get(&resolved)?;
            println!(
                "{} is now {} - {}",
                t.short(),
                if t.investigation {
                    "an investigation (no landing required)"
                } else {
                    "a change task (landing is audited)"
                },
                t.title
            );
            Ok(())
        }

        TaskCmd::Priority { id, priority } => {
            if chat_has_control_channel() {
                println!(
                    "{}",
                    control_from_chat(magi::chat_control::Operation::Priority {
                        task: id,
                        priority,
                    })
                    .await?
                );
                return Ok(());
            }
            let t = magi::chat_control::set_priority(&q, &id, priority)?;
            println!("{} priority now {} - {}", t.short(), t.priority, t.title);
            Ok(())
        }

        TaskCmd::Interrupt { id, clear } => {
            let resolved = q.resolve_id(&id)?;
            let _claim = q
                .claim(&resolved)
                .with_context(|| format!("task {resolved} is claimed by a running daemon"))?;
            let mut t = q.get(&resolved)?;
            t.set_interrupt(!clear)?;
            q.put(&mut t)?;
            if clear {
                println!("{} no longer set to interrupt - {}", t.short(), t.title);
            } else {
                println!("{} marked to interrupt - {}", t.short(), t.title);
            }
            Ok(())
        }

        TaskCmd::Done {
            id,
            reason,
            result,
            discard,
        } => {
            if chat_has_control_channel() {
                println!(
                    "{}",
                    control_from_chat(magi::chat_control::Operation::Done {
                        task: id,
                        reason,
                        result,
                        discard,
                    })
                    .await?
                );
                return Ok(());
            }
            let actor = match agent_env() {
                Some((chat, node)) if node == queue::CHAT_NODE => {
                    magi::queue::CompletionActor::Chat(chat)
                }
                _ => magi::queue::CompletionActor::Cli,
            };
            let t = magi::task_completion::close_with_result(
                &q,
                &magi::run::home(),
                &id,
                actor,
                reason,
                result,
                discard,
            )
            .await?;
            println!("{}", magi::task_completion::describe(&t));
            Ok(())
        }

        TaskCmd::Release { id } => {
            let resolved = q.resolve_id(&id)?;
            let _claim = q
                .claim(&resolved)
                .with_context(|| format!("task {resolved} is claimed by a running daemon"))?;
            let mut t = q.get(&resolved)?;
            magi::repair_budget::ensure_generic_release(&q, &t)?;
            let preserved = match t.execution_runs().last().cloned() {
                Some(run) => magi::repair_budget::queue_resumption(&q, &mut t, &run)?,
                None => false,
            };
            if !preserved {
                t.release_operator("cli", None);
            }
            q.put(&mut t)?;
            println!("queued {} {}", t.short(), t.title);
            Ok(())
        }

        TaskCmd::ReconcileRetention {
            id,
            authority_run,
            apply,
        } => {
            if std::env::var_os("MAGI_RUN").is_some() {
                let talks = magi::talk::Talks::open();
                let talk = magi::chat_control::authorize(
                    &talks,
                    &std::env::var("MAGI_RUN").unwrap_or_default(),
                    &std::env::var("MAGI_NODE").unwrap_or_default(),
                )?;
                println!(
                    "{}",
                    magi::chat_control::dispatch(
                        &q,
                        &magi::run::home(),
                        &talks,
                        &talk.id,
                        magi::chat_control::Operation::ReconcileRetention {
                            task: id,
                            authority: authority_run,
                            apply,
                        },
                    )
                    .await?
                );
                return Ok(());
            }
            // Keep the reconciliation proof future off every task command's
            // stack, including simple queue edits that never use this branch.
            let path = Box::pin(magi::retention::reconcile::run(
                &magi::run::home(),
                &id,
                &authority_run,
                apply.as_deref(),
            ))
            .await?;
            println!("{}", path.display());
            if apply.is_none() {
                println!(
                    "Inspect plan.json; approve with --apply <plan-id>. At most five attempts are selected."
                );
            }
            Ok(())
        }

        TaskCmd::RecoverPr {
            id,
            pr,
            head,
            disposition,
            source_head,
            source_run,
            config: config_path,
            retire_closed_run,
            cancelled_decision,
        } => {
            if let Some(run) = retire_closed_run {
                magi::pr_recovery::retire_closed(
                    &q,
                    &magi::run::home(),
                    &id,
                    &run,
                    &cancelled_decision.expect("required by clap"),
                )
                .await?;
                println!("retired obsolete closed PR ownership for {run}");
                return Ok(());
            }
            let pr = pr.expect("required by clap");
            let head = head.expect("required by clap");
            let disposition = disposition.expect("required by clap");
            let resolved = q.resolve_id(&id)?;
            let _claim = q
                .claim(&resolved)
                .context("task is claimed by a running daemon")?;
            let mut t = q.get(&resolved)?;
            anyhow::ensure!(
                t.status != TaskStatus::Running,
                "park the running task before selecting a public head"
            );
            let mut selected = magi::pr_recovery::Selection {
                url: pr.clone(),
                branch: magi::pr_recovery::recovery_branch(&t, &magi::run::home(), &pr),
                head,
                source_head,
                source_run,
                source_proof: None,
                disposition: Some(disposition),
                instruction: t.instruction.clone(),
                approved_at: jiff::Timestamp::now(),
            };
            selected.check_retained_task(&t, &magi::run::home())?;
            let overrides = t
                .overrides
                .get_or_insert_with(|| magi::queue::RunOverrides {
                    inherit_daemon_options: true,
                    ..Default::default()
                });
            if let Some(path) = config_path {
                overrides.config = Some(std::path::absolute(path)?);
                overrides.inherit_daemon_options = false;
            }
            let old_merge = overrides.merge.replace(
                match disposition {
                    magi::pr_recovery::Disposition::Land => "pr",
                    magi::pr_recovery::Disposition::Review => "none",
                }
                .into(),
            );
            let explicit = overrides.config.as_deref();
            let (mut config, _) = Config::discover_fetched(&t.repo, explicit).await?;
            if let Some(overrides) = &t.overrides {
                overrides.apply(&mut config);
            }
            selected.configure(&mut config)?;
            let base = magi::git::merge_base_branch(
                &t.repo,
                &config.merge.remote,
                config.merge.base.as_deref(),
            )
            .await?;
            selected
                .verify(&t.repo, &config.merge.remote, &base, &selected.head)
                .await?;
            if let Some(id) = &selected.source_run {
                anyhow::ensure!(
                    t.runs.contains(id),
                    "source-run is not part of this task's history"
                );
            }
            let current_base = magi::git::rev_parse(
                &t.repo,
                &format!("refs/remotes/{}/{}", config.merge.remote, base),
            )
            .await?;
            selected
                .prepare_source(&t.repo, &magi::run::home(), &current_base)
                .await?;
            refuse_duplicates(
                &q,
                &magi::run::home().join("runs"),
                &t.repo,
                &t.instruction,
                Some(&selected.branch),
                Some(&t.id),
                Some(&config),
                &[],
            )
            .await?;
            magi::pr_recovery::retain_sources(&t, &magi::run::home())?;
            t.release_operator("cli-recover-pr", None);
            t.pr_recovery = Some(selected);
            t.review_branch = None;
            t.review_instruction = None;
            t.resume_override = None;
            t.fresh_start = true;
            q.put(&mut t)?;
            println!(
                "queued selected source for {}; disposition={disposition:?}, inherited merge={old_merge:?} replaced explicitly",
                t.short()
            );
            Ok(())
        }

        TaskCmd::Triage { config } => {
            let questions = ask::Questions::open();
            let report =
                triage::run_once(&q, &questions, config.as_deref(), jiff::Timestamp::now());
            if report.is_empty() {
                println!("nothing to triage");
                return Ok(());
            }
            for id in &report.quarantined {
                println!("held     {id} (blocked on a task or question that no longer exists)");
            }
            for id in &report.resumed {
                println!("resumed  {id} (machine hold resolved)");
            }
            for id in &report.answered {
                println!("applied  {id} (operator's earlier answer)");
            }
            for id in &report.asked {
                println!("asked    {id} - see `magi answer --list`");
            }
            Ok(())
        }

        TaskCmd::Rm { id } => {
            let resolved = q.resolve_id(&id)?;
            let in_flight = magi::daemon::is_working_on_task(
                &magi::run::home(),
                &resolved,
                jiff::Timestamp::now(),
            );
            let removed = q.remove(&resolved, in_flight, &ask::Questions::open())?;
            println!("removed {}", removed.id);
            if !removed.released.is_empty() {
                println!(
                    "released {} task(s) that were only waiting on it: {}",
                    removed.released.len(),
                    removed.released.join(", ")
                );
            }
            if !removed.still_blocked.is_empty() {
                println!(
                    "{} task(s) still wait on other dependencies: {}",
                    removed.still_blocked.len(),
                    removed.still_blocked.join(", ")
                );
            }
            Ok(())
        }
    }
}

/// `paths` made absolute against `cwd`, so an attachment given relatively
/// resolves the same way whatever the process later does with its directory.
fn absolute_paths(paths: &[PathBuf], cwd: &Path) -> Vec<PathBuf> {
    paths.iter().map(|p| cwd.join(p)).collect()
}

/// `magi repos`: everything [`repos::scan`] finds under `[repos] roots`, one
/// per line as `owner/repo` and its path.
///
/// Reads config against the current directory - `[repos] roots` is a machine
/// fact, most often declared in the machine config layer, so which repository
/// this command happens to run inside rarely matters. No cache: a one-shot
/// process has nothing to keep one in, so every invocation already scans
/// fresh - `--refresh` on this command is accepted for symmetry with
/// `GET /api/repos?refresh=1` and changes nothing.
fn repos_cmd() -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (cfg, _) = Config::discover(&cwd, None)?;
    print!("{}", repos_text(&repos::scan(&cfg.repos.roots)));
    Ok(())
}

/// The text `magi repos` prints: one `owner/repo` and its path per line.
///
/// Separated from [`repos_cmd`] so the format is assertable without a real
/// `[repos] roots` scan - the same split [`doctor_queue_and_loop`] uses for
/// the same reason.
fn repos_text(found: &[repos::Repo]) -> String {
    if found.is_empty() {
        return "no repositories found under [repos] roots\n".to_owned();
    }
    let mut s = String::new();
    for r in found {
        let _ = writeln!(s, "{}  {}", r.name, r.path.display());
    }
    s
}

/// Delete a recorded run directory.
fn run_rm_cmd(id: &str) -> Result<()> {
    let resolved = resolve_id(id)?;
    // Under the run's owner lock and execution lease, like every writer of the
    // record: a fold in progress refuses the deletion instead of racing it.
    magi::clean::delete_run(&magi::run::home(), &resolved, jiff::Timestamp::now())?;
    // The agent that asked died with the run, so an open question would keep
    // asking for a decision nobody can deliver.
    let abandoned = ask::Questions::open().abandon_for_run(
        &resolved,
        &format!("run {resolved} was deleted, so nothing is waiting for this answer"),
    )?;
    println!("removed {resolved}");
    if abandoned > 0 {
        println!(
            "abandoned {abandoned} open question{}",
            if abandoned == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

/// Refuse a question from a seat whose answer could not change what it
/// produces, and say what to do instead.
///
/// `magi ask` blocks the node it is called from until the operator answers,
/// and wakes a phone to do it. That is worth it for a seat that is *making*
/// something and has hit a genuine ambiguity in the task - an implementer
/// that cannot find the file the instruction names, a planner working out
/// what to build. It is worth nothing from a reviewer:
///
/// > ラウンド 2 のレビュー結果を提出しますか？パッチに問題は見つかりませんでした。
/// > `run b455  node review  seat review-2`
///
/// A reviewer asking permission to submit its own findings cannot act on the
/// answer - its output is a verdict on a patch that is already written - and
/// while it waits, the round's clock runs and the operator is interrupted for
/// nothing. A judge asking anything is worse: the panel ranks blind, and an
/// operator's reply is a channel out of that.
///
/// So the making nodes may ask and the judging ones may not. `MAGI_NODE` is
/// set only by `agent::invoke`, which is what makes this un-forgeable rather
/// than a convention - the same property `MAGI_RUN` gives task attribution.
fn asking_is_not_this_seat_s_job(node: &str) -> Option<String> {
    const MUTE: &[&str] = &["review", "judge", "deliberate", "vote"];
    if !MUTE.contains(&node) {
        return None;
    }
    Some(format!(
        "a `{node}` seat cannot ask the operator anything: your answer is a \
         verdict on work that is already written, so nothing the operator \
         replies could change it, and asking blocks this node while it waits. \
         Return your findings in the reply format the prompt asked for. If the \
         task itself is ambiguous, say so as a finding - that reaches the \
         operator too, without stopping the run."
    ))
}

/// Check that `repo` is a real directory and a git working tree, returning
/// its canonical, absolute path.
///
/// `--repo` is taken on faith nowhere else downstream: `serve` spawns `git`
/// directly in whatever path the task carries, so a value that is merely
/// well-formed but wrong (a typo, a mangled Windows extended-path prefix)
/// would otherwise only surface once the daemon burns a task's attempts and
/// parks it `held`, as an OS-level error with no mention of `--repo` at all.
///
/// A `repo` that does not canonicalize to anything on disk is not
/// automatically a broken path, though - it is also the shape a short
/// `owner/repo` (or bare `repo`) name takes, the kind [`crate::talk`]'s
/// briefing now tells its agent it may use in place of a full path. That
/// case falls through to [`resolve_repo_by_name`] rather than failing here
/// outright; a path that *does* exist but turns out not to be a git working
/// tree is rejected immediately unless it is `--repo`'s own unmodified
/// default (`.`), in which case [`magi::repos::discover`] gets one try at
/// finding what the operator meant before this gives up and errors the same
/// way it always has - an operator who named a directory outright, git
/// checkout or not, still gets exactly that directory back, never a silent
/// substitute; scanning `[repos] roots` for a path that resolved would only
/// ever match a coincidence in that case regardless.
///
/// `cwd` is taken as a parameter rather than read from the process here, the
/// same split `repos_cmd` keeps between reading `std::env::current_dir()` and
/// calling `Config::discover` - it is what lets a test point this at a
/// fixture directory instead of the real process cwd (this repository's own
/// `magi.toml`, which has no `[repos]` section today but is not a fixture
/// anything here should depend on).
///
/// `hint` is free-form text - a task instruction, typically -
/// [`repos::discover_verified`] can match a repository's name against when
/// the default falls through to it; `None` when the caller has no such text
/// (most callers).
///
/// The fallback calls [`repos::discover_verified`], not `repos::discover`:
/// a candidate found by filesystem shape alone (a plausible-looking `.git`)
/// is not yet a confident match - a stale entry, or a git installation
/// broken in exactly the way that made the `git::toplevel` check just below
/// fail in the first place - so it is re-checked with `git::toplevel`
/// before ever replacing the operator's own directory.
async fn resolve_repo(repo: &Path, cwd: &Path, hint: Option<&str>) -> Result<PathBuf> {
    magi::repo_selector::resolve_repo(repo, cwd, hint).await
}

async fn resolve_repo_with_clone(
    repo: &Path,
    cwd: &Path,
    hint: Option<&str>,
    allow_clone: bool,
) -> Result<PathBuf> {
    magi::repo_selector::resolve_repo_with_clone(repo, cwd, hint, allow_clone).await
}

#[cfg(all(test, unix))]
async fn resolve_repo_with_gh(
    repo: &Path,
    cwd: &Path,
    hint: Option<&str>,
    allow_clone: bool,
    gh: &str,
) -> Result<PathBuf> {
    magi::repo_selector::resolve_repo_with_gh(repo, cwd, hint, allow_clone, gh).await
}

#[cfg(test)]
fn resolve_repo_by_name(repo: &Path, roots: &[PathBuf]) -> Result<PathBuf> {
    magi::repo_selector::resolve_repo_by_name(repo, roots)
}

/// Resolve `magi stats --repo <value>` the same way `--repo` is resolved
/// everywhere else ([`resolve_repo`]), with one extra fallback specific to
/// stats: a repository whose checkout has since moved or been deleted still
/// has run history, and that history should stay filterable by name.
///
/// The fallback only runs when [`resolve_repo`] itself fails, and matches
/// `value` against the distinct repository paths actually recorded in
/// `states` — full-name or last-segment match, same rule
/// [`resolve_repo_by_name`] uses against `[repos] roots`. A miss returns
/// `resolve_repo`'s own error rather than inventing one; an ambiguous match
/// is refused rather than guessed at, for the same reason
/// [`resolve_repo_by_name`] refuses one.
async fn resolve_stats_repo(value: &Path, cwd: &Path, states: &[RunState]) -> Result<PathBuf> {
    match resolve_repo_with_clone(value, cwd, None, false).await {
        Ok(p) => Ok(p),
        Err(e) => {
            let query = value.to_string_lossy().replace('\\', "/");
            let mut hits: Vec<&PathBuf> = states
                .iter()
                .map(|s| &s.repo)
                .filter(|p| {
                    let name = p.to_string_lossy().replace('\\', "/");
                    name == query || name.rsplit('/').next() == Some(query.as_str())
                })
                .collect();
            hits.sort();
            hits.dedup();
            match hits.len() {
                1 => Ok(hits[0].clone()),
                0 => Err(e),
                n => bail!(
                    "--repo `{query}` matches {n} repositories recorded in run history ({}); \
                     use a full path to disambiguate",
                    hits.iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        }
    }
}

/// Who is filing this task.
///
/// An agent inside a run is identified by the environment the graph gave it, so
/// no flag can be forgotten or forged by accident: `MAGI_RUN` is set only by
/// `agent::invoke`. That is what makes "86% of tasks were filed by agents" a
/// measurement rather than a claim.
fn task_source() -> Source {
    match agent_env() {
        Some((run, node)) => Source::Agent { run, node },
        None => Source::Human,
    }
}

async fn task_issue(issue: Option<u64>) -> Option<queue::IssueRef> {
    if let Some(number) = issue {
        let repo = magi::proc::async_output(
            tokio::process::Command::new("gh")
                .args([
                    "repo",
                    "view",
                    "--json",
                    "nameWithOwner",
                    "-q",
                    ".nameWithOwner",
                ])
                .quiet(),
        )
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
        return Some(queue::IssueRef { number, repo });
    }
    None
}

/// The task whose own claims a merge approval's deputy never collides with:
/// the one the approved run belongs to. `None` for anyone else, so every other
/// filer is checked against everything as before.
fn deputy_own_task(q: &Queue, source: &Source) -> Option<String> {
    match source {
        Source::Agent { run, node } if node == magi::deputy::NODE => q
            .list()
            .into_iter()
            .find(|t| t.runs.contains(run))
            .map(|t| t.id),
        _ => None,
    }
}

/// `magi talk post`: see [`TalkCmd::Post`]. Refuses unless `MAGI_RUN` traces
/// back to a task whose source is this very conversation.
fn talk_post(talk_id: &str, message: &str) -> Result<()> {
    let run = std::env::var("MAGI_RUN").unwrap_or_default();
    let node = std::env::var("MAGI_NODE").unwrap_or_default();
    let talks = magi::talk::Talks::open();
    let talk = talks
        .get(talk_id)
        .with_context(|| format!("no chat matches {talk_id}"))?;
    let id = talk.id.clone();
    magi::chat_notify::authorize_post(&Queue::open().list(), &run, &node, &id)?;
    magi::talk::post(&talks, &id, message, &run).with_context(
        || "the chat could not be written; a sandboxed seat may not reach the talks store",
    )?;
    println!("posted to chat {}", talk.short());
    Ok(())
}

/// The `(run, node)` an agent seat was spawned with: `MAGI_RUN` and
/// `MAGI_NODE`, which only `agent::invoke` sets. `None` for a person at a
/// terminal. A missing node reads as `agent`.
fn agent_env() -> Option<(String, String)> {
    let run = std::env::var("MAGI_RUN").ok()?;
    if run.trim().is_empty() {
        return None;
    }
    let node = std::env::var("MAGI_NODE").unwrap_or_else(|_| "agent".to_owned());
    Some((run, node))
}

/// The `--merge` value as it is stored on a task.
fn merge_arg_name(m: MergeArg) -> &'static str {
    match m {
        MergeArg::None => "none",
        MergeArg::Local => "local",
        MergeArg::Pr => "pr",
    }
}

fn absolute_path(p: &Path, cwd: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    std::path::absolute(&joined).unwrap_or(joined)
}

/// Refuse to start on a disk too full to finish a run; see the daemon's gate.
fn disk_precheck(repo: &Path, cfg: &Config) -> Result<()> {
    let min = cfg.disk.min_free_bytes;
    if min > 0 {
        let free = magi::disk::free_bytes(repo)
            .with_context(|| format!("measure free space on {}", repo.display()))?;
        if let Some(reason) = magi::disk::gate(free, min) {
            bail!("{reason}");
        }
    }
    Ok(())
}

/// The `daemon::Opts` a standalone run executes under: the task's own repo and
/// config, the loop's default attempt budget.
fn standalone_opts(task: &magi::queue::Task) -> magi::daemon::Opts {
    magi::daemon::Opts {
        repo: task.repo.clone(),
        config: task.overrides.as_ref().and_then(|o| o.config.clone()),
        ..magi::daemon::Opts::default()
    }
}

/// Every run is a task: file `filing`, then follow either the live scheduler's
/// urgent worker or a standalone worker with an acknowledged claim handoff.
/// See [`magi::direct`].
async fn run_as_task(queue: &Queue, filing: magi::direct::Filing, dry_run: bool) -> Result<()> {
    let home = magi::run::home();
    let filed = magi::direct::file(
        queue,
        &home,
        jiff::Timestamp::now(),
        std::process::id(),
        filing,
        dry_run,
    )?;
    run_filed(queue, &home, filed, dry_run).await
}

/// `magi review` of a branch an older review task is still on with another
/// head: stop each such task (`magi task stop`), closing it as superseded by
/// the new task once it has stopped, and run the new review after them. The
/// new task is filed blocked on the ones still running, so neither this
/// process nor a live scheduler starts it on top of a run that still has the
/// branch checked out.
async fn run_superseding(
    queue: &Queue,
    filing: magi::direct::Filing,
    superseded: &[magi::dupes::Superseded],
) -> Result<()> {
    let home = magi::run::home();
    let mut task = filing.into_task();
    let short_sha = |sha: &str| sha.chars().take(7).collect::<String>();
    let mut pending = Vec::new();
    for old in superseded {
        let stopped = magi::daemon::stop_task(queue, &home, &old.task, Some(&task.id))
            .await
            .with_context(|| {
                format!(
                    "could not supersede review task {} (reviewing {}); nothing was filed. \
                     Stop it with `magi task stop {}`, or repeat with --force",
                    queue::short(&old.task),
                    short_sha(&old.reviewed),
                    queue::short(&old.task)
                )
            })?;
        match stopped {
            magi::daemon::Stopped::Settled(t) => println!(
                "task {} reviewed {} and is closed: superseded by task {} for {}",
                t.short(),
                short_sha(&old.reviewed),
                task.short(),
                short_sha(&old.tip)
            ),
            magi::daemon::Stopped::Requested(t) => {
                println!(
                    "task {} is reviewing {}; asked it to stop at its next node boundary, \
                     then it is closed as superseded by task {} for {}",
                    t.short(),
                    short_sha(&old.reviewed),
                    task.short(),
                    short_sha(&old.tip)
                );
                pending.push(t.id);
            }
        }
    }
    if !pending.is_empty() {
        let names = pending
            .iter()
            .map(|id| queue::short(id))
            .collect::<Vec<_>>();
        task.block(
            pending.clone(),
            Some(format!(
                "waiting for superseded review task(s) {} to stop",
                names.join(", ")
            )),
        );
    }
    let mut filed = magi::direct::file_task(
        queue,
        &home,
        jiff::Timestamp::now(),
        std::process::id(),
        task,
        false,
    )?;
    if !pending.is_empty() {
        let (magi::direct::Filed::Daemon { task, .. }
        | magi::direct::Filed::Standalone { task, .. }) = &mut filed;
        println!(
            "task {} waits for them to stop (Ctrl-C leaves it blocked on them; it starts once they have)",
            task.short()
        );
        while pending.iter().any(|id| {
            queue
                .get(id)
                .is_ok_and(|t| !matches!(t.status, TaskStatus::Done | TaskStatus::Held))
        }) {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        queue.modify(&task.id, |t| {
            for id in &pending {
                t.unblock(id);
            }
            true
        })?;
        *task = queue.get(&task.id)?;
    }
    run_filed(queue, &home, filed, false).await
}

/// Run or follow a task [`magi::direct::file`] has filed.
async fn run_filed(
    queue: &Queue,
    home: &Path,
    filed: magi::direct::Filed,
    dry_run: bool,
) -> Result<()> {
    match filed {
        magi::direct::Filed::Daemon { task, pid } => {
            println!(
                "task {} filed (urgent) for the running magi loop{}; follow it with `magi task show {}`",
                task.short(),
                pid.map_or_else(String::new, |p| format!(" (pid {p})")),
                task.short()
            );
            follow_task(queue, home, &task.id).await
        }
        magi::direct::Filed::Standalone { mut task, claim } => {
            println!(
                "task {} filed; an independent worker will run it (open it with `magi task show {}`)",
                task.short(),
                task.short()
            );
            if dry_run {
                let cfg = magi::direct::config_for(&task, &task.repo)?;
                let origin = magi::run::Origin::queue(&task.id);
                let mut runner = Runner::start_naming(
                    &task.repo,
                    task.instruction.clone(),
                    &task.title,
                    cfg,
                    origin,
                )
                .await?;
                runner.state.sources = task.sources.clone();
                if let Some((mode, source)) = task.build_cache_override(&runner.state.config) {
                    runner
                        .state
                        .event("build-cache", format!("{mode} selected by {source}"));
                }
                runner.state.save()?;
                print!("{}", report::run(&runner.state));
                println!("build cache: {}", runner.state.config.verify.build_cache);
                println!("\ndry run: stopping before the first agent call");
                // Link the prepared run (not `start`: no attempt was spent) so
                // `task show` lists it and a release resumes it.
                task.link_run(&runner.state.id);
                task.hold_manual(Some(
                    "dry run: no agent was called; `magi task release` runs it".to_owned(),
                ));
                queue.put(&mut task)?;
                drop(claim);
                return Ok(());
            }
            let opts = standalone_opts(&task);
            magi::daemon::run_detached_claimed(&opts, queue, &mut task, claim).await?;
            report_task_outcome(&task)
        }
    }
}

/// Print the newest run of `task` and turn its outcome into this command's
/// exit status, exactly as `magi run` always did.
fn report_task_outcome(task: &magi::queue::Task) -> Result<()> {
    let Some(run) = task.execution_runs().last() else {
        bail!(
            "no run was started for task {}: {}",
            task.short(),
            task.last_error.as_deref().unwrap_or("see `magi task show`")
        );
    };
    let state = RunState::load(run)?;
    print!("{}", report::run(&state));
    // A created PR waiting for its owner is a delivered handoff, not a failed
    // execution and not a claim that the PR merged.
    let result = if state.status.done() && state.status != RunStatus::Failed
        || task.status == TaskStatus::Parked
            && state.status == RunStatus::Landing
            && state.parked
            && state.pr.is_some()
    {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "{}",
            task.last_error
                .clone()
                .unwrap_or_else(|| format!("run ended {}", state.status.as_str()))
        ))
    };
    exit_status(result, state.status, state.pr.is_some())
}

/// How long an agent seat follows the loop's run before handing control back:
/// the shell tool it runs in kills a longer wait, and a seat whose own run
/// holds the loop's urgent lane could otherwise wait for itself. Same slice
/// as `magi ask --wait`. Running out is reported as an error, never as exit 0.
const AGENT_FOLLOW: std::time::Duration = std::time::Duration::from_secs(240);

/// Follow a task the live loop runs until it finishes, then report its run.
/// An operator follows to the end; an agent seat stops after
/// [`AGENT_FOLLOW`] and exits non-zero: the outcome is unknown, so it must not
/// read as a success. The error names the task id and `magi task show`.
async fn follow_task(queue: &Queue, home: &Path, id: &str) -> Result<()> {
    report_task_outcome(&follow_task_record(queue, home, id).await?)
}

async fn follow_task_record(queue: &Queue, home: &Path, id: &str) -> Result<queue::Task> {
    let followed = magi::direct::follow(
        queue,
        home,
        id,
        std::time::Duration::from_secs(2),
        agent_env().map(|_| AGENT_FOLLOW),
        |run| println!("run {run}"),
        |line| println!("{line}"),
    )
    .await?;
    if let Some(err) = followed.unfinished() {
        return Err(err);
    }
    Ok(followed.task)
}

/// Is a loop in another process serving this machine's queue?
fn live_loop(home: &Path) -> bool {
    magi::daemon::foreign_loop(
        magi::daemon::read_status(home).as_ref(),
        jiff::Timestamp::now(),
        std::process::id(),
    )
    .is_some()
}

// Preview the policy for new runs. A resume reads the saved run's configuration.
fn task_build_cache(task: &Task) -> (Option<BuildCache>, &'static str) {
    if let Some(mode) = task.overrides.as_ref().and_then(|o| o.build_cache) {
        return (Some(mode), "task-override");
    }
    let overrides = task.overrides.as_ref();
    let home = magi::run::home();
    let daemon = if live_loop(&home) {
        std::fs::read(home.join("scheduler-options.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<magi::daemon::Opts>(&bytes).ok())
    } else {
        Some(magi::daemon::Opts::default())
    };
    let use_daemon_config = overrides.is_none_or(|o| o.inherit_daemon_options);
    let repo = if task.repo.as_os_str().is_empty() || task.repo == Path::new(".") {
        daemon.as_ref().map(|opts| opts.repo.as_path())
    } else {
        Some(task.repo.as_path())
    };
    let config = repo.and_then(|repo| {
        let explicit = if use_daemon_config {
            daemon.as_ref()?.config.as_deref()
        } else {
            overrides.and_then(|o| o.config.as_deref())
        };
        Config::discover(repo, explicit).ok().map(|(cfg, _)| cfg)
    });
    match config {
        Some(cfg) => match task.build_cache_override(&cfg) {
            Some((mode, source)) => (Some(mode), source),
            None => (Some(cfg.verify.build_cache), "config"),
        },
        None => (None, "config"),
    }
}

/// `--task <id>` on `run` / `review`: nothing new is filed; the named task is
/// the one that runs - on the live loop when there is one, here otherwise.
/// `patch` (the command line's choices) and `review` (the branch of `magi
/// review`) are laid onto the task first, so the flags given are the flags
/// that act. A held or finished task is released for the run: naming it is the
/// explicit request.
async fn run_existing_task(
    queue: &Queue,
    id: &str,
    patch: magi::queue::RunOverrides,
    review: Option<String>,
) -> Result<()> {
    let id = queue.resolve_id(id).context("--task")?;
    let home = magi::run::home();
    let live = live_loop(&home);
    // Under the claim when we run it ourselves, so the edit and the run see one
    // task; with a live loop the put is what hands it over.
    let claim = if live { None } else { Some(queue.claim(&id)?) };
    let mut task = queue.get(&id)?;
    match task.status {
        TaskStatus::Running | TaskStatus::Blocked => bail!(
            "task {} is {}; it cannot be run now",
            task.short(),
            task.status.as_str()
        ),
        TaskStatus::Held | TaskStatus::Done => task.release_operator("cli-run-task", None),
        TaskStatus::Queued | TaskStatus::Failed | TaskStatus::Parked => {}
    }
    let mut overrides = task.overrides.take().unwrap_or_default();
    overrides.merge_over(&patch);
    overrides.inherit_daemon_options = false;
    task.overrides = Some(overrides);
    if let Some(branch) = review {
        let (cfg, _) = Config::discover(
            &task.repo,
            task.overrides.as_ref().and_then(|o| o.config.as_deref()),
        )?;
        magi::handover::preflight_review(&task.repo, &branch, &home, &cfg.merge.remote).await?;
        task.review_of = Some(branch);
        // An explicit review is not a retry of earlier work: it must not be
        // swallowed by resuming an unfinished run of this task.
        task.fresh_start = true;
    }
    if live {
        task.urgent = true;
        queue.put(&mut task)?;
        println!(
            "task {} marked urgent for the running magi loop",
            task.short()
        );
        return follow_task(queue, &home, &id).await;
    }
    queue.put(&mut task)?;
    println!("task {} is run by an independent worker", task.short());
    let opts = standalone_opts(&task);
    magi::daemon::run_detached_claimed(
        &opts,
        queue,
        &mut task,
        claim.context("standalone task claim")?,
    )
    .await?;
    report_task_outcome(&task)
}

/// `magi run --resume <run>`: the run's owning task is claimed for the
/// duration (so no loop resumes it too), and filed first when the run never
/// had one. A live loop that would resume the run itself is handed the task.
async fn resume_run(id: &str, dry_run: bool, sync_base_only: bool) -> Result<()> {
    let runner = Runner::resume(id)?;
    println!(
        "{}",
        format_args!("resuming {} ({:?})", runner.state.id, runner.state.status)
    );
    let queue = Queue::open();
    let home = magi::run::home();
    let run_id = runner.state.id.clone();
    if dry_run {
        // A dry run writes nothing to the queue: filing a task for an ownerless
        // run would leave a Queued task a live loop then executes, and a
        // filed-then-held or filed-then-removed task would still race that
        // loop. (`run_as_task`'s dry run does file a Held task; this path
        // adopts an existing run, so it only reports what a real resume does.)
        match magi::direct::resume_owner(&queue, &run_id) {
            Some(t) => println!(
                "task {} owns this run ({})",
                t.short(),
                format!("{:?}", t.status).to_lowercase()
            ),
            None => println!("no task owns this run; a real `--resume` would file one"),
        }
        print!("{}", report::run(&runner.state));
        println!("build cache: {}", runner.state.config.verify.build_cache);
        println!("\ndry run: stopping before the first agent call");
        return Ok(());
    }
    ensure!(
        sync_base_only || runner.state.pending_sync_only().is_none(),
        "base-only synchronization has not succeeded; resume with --sync-base-only before verifying"
    );
    // Find-or-create of the owner is serialised per run: two `--resume` of an
    // ownerless run must not each file a task and then drive one run twice.
    let guard = queue.claim(&format!("resume-{run_id}")).with_context(|| {
        format!(
            "another `magi run --resume` of {} is starting",
            runner.state.short()
        )
    })?;
    ensure!(
        !sync_base_only || magi::direct::resume_owner(&queue, &run_id).is_some(),
        "sync-base-only requires a held task owning this run"
    );
    let (mut task, claim) = magi::direct::claim_resume_owner(
        &queue,
        &run_id,
        &runner.state.instruction,
        &runner.state.repo,
        task_source(),
        &runner.state.sources,
    )?;
    ensure!(
        sync_base_only || task.sync_only.is_none() || task.status == TaskStatus::Running,
        "the task has a pending base-only pass"
    );
    // The loop picks `task.execution_runs().last()`, so it only resumes *this* run when it
    // is that one and nothing else steers the attempt elsewhere.
    let loop_resumes = task.execution_runs().last() == Some(&run_id)
        && !task.fresh_start
        && task.review_branch.is_none()
        && magi::daemon::loop_would_resume(&run_id);
    let hand_to_loop = live_loop(&home) && (sync_base_only || loop_resumes);
    println!(
        "task {} (open it with `magi task show {}`)",
        task.short(),
        task.short()
    );
    if sync_base_only {
        magi::base_sync_only::queue(&mut task, &home, &run_id)?;
    } else {
        task.sync_only = None;
        if !magi::repair_budget::queue_resumption(&queue, &mut task, &run_id)? {
            task.release_operator("cli-run-resume", None);
        }
        task.resume_override = Some(queue::OperatorResume {
            question_id: String::new(),
            at: jiff::Timestamp::now(),
            conductor_rehold: None,
            forced: true,
            pinned_run: Some(run_id.clone()),
        });
    }
    let sync_request = task.sync_only.clone();
    if hand_to_loop {
        // The loop resumes it: an attempt at a task whose newest run is
        // unfinished resumes that run (`Runner::resume`), never competes again.
        // The same pinned request is used by the standalone worker below.
        task.urgent = true;
        queue.put(&mut task)?;
        drop(guard);
        drop(claim);
        println!(
            "task {} marked urgent for the running magi loop",
            task.short()
        );
        task = follow_task_record(&queue, &home, &task.id).await?;
    } else {
        queue.put(&mut task)?;
        drop(guard);
        let opts = standalone_opts(&task);
        drop(runner);
        magi::daemon::run_detached_claimed(&opts, &queue, &mut task, claim).await?;
    }
    if let Some(request) = sync_request {
        let state = RunState::load(&request.run)?;
        print!("{}", report::run(&state));
        ensure!(
            state
                .sync_only_passes
                .iter()
                .any(|pass| pass.request == request
                    && matches!(
                        pass.result,
                        magi::base_sync_only::Outcome::Synchronized
                            | magi::base_sync_only::Outcome::AlreadyCurrent
                            | magi::base_sync_only::Outcome::AlreadyInBase
                    )),
            "{}",
            task.last_error
                .as_deref()
                .unwrap_or("base synchronization did not complete")
        );
        return Ok(());
    }
    report_task_outcome(&task)
}

async fn doctor(repo: &Path, config: Option<&Path>) -> Result<()> {
    println!("git        {}", probe("git", &["--version"]).await);
    println!("gh         {}", probe("gh", &["--version"]).await);
    print!("{}", doctor_agents());

    let toplevel = magi::git::toplevel(repo).await;
    match &toplevel {
        Ok(p) => println!("\nrepo       {}", p.display()),
        Err(e) => println!("\nrepo       not a git repository: {e}"),
    }
    if let Ok(p) = &toplevel {
        println!(
            "clean      {}",
            match magi::git::is_clean(p).await {
                Ok(true) => "yes".to_owned(),
                // Not a blocker: a run branches off the base branch, so the
                // working copy's state cannot reach it either way.
                Ok(false) => "no — uncommitted work is not part of a run".to_owned(),
                Err(e) => format!("unknown: {e}"),
            }
        );
    }

    let (cfg, from) = Config::discover(repo, config)?;
    println!("config     {}", describe_layers(&from));
    let missing = agent::missing_programs(&cfg.agents);
    if !missing.is_empty() {
        println!("missing    {}", missing.join(", "));
    }
    match cfg.resolve_roles() {
        Ok(roles) => {
            println!("\nroster");
            for a in &cfg.agents {
                println!("  {}", a.display());
            }
            println!("\nseats");
            for (i, a) in roles.implementers.iter().enumerate() {
                println!("  implement {}  {}", i + 1, a.display());
            }
            for (i, a) in roles.judges.iter().enumerate() {
                println!("  judge     {}  {}", i + 1, a.display());
            }
            for (i, a) in roles.reviewers.iter().enumerate() {
                println!("  review    {}  {}", i + 1, a.display());
            }
            println!(
                "  fix          {}",
                roles
                    .fixer
                    .as_ref()
                    .map_or("the winner's own author".to_owned(), |chain| chain
                        .iter()
                        .map(|f| f.display())
                        .collect::<Vec<_>>()
                        .join(" -> "))
            );
            // The chat seat, resolved the same way `talk::begin` resolves it.
            // Shown because a setting an operator cannot confirm is a setting
            // they have to take on faith.
            println!(
                "  chat         {}",
                match magi::agent::pick(
                    &cfg.agents,
                    magi::config::primary(cfg.roles.chatter.as_ref()),
                    &magi::agent::installed,
                ) {
                    Ok(s) => s.display(),
                    Err(e) => format!("unusable: {e}"),
                }
            );
            // Resolve this availability diagnostic independently: a missing
            // conductor CLI must not hide the otherwise valid graph seats.
            println!(
                "  conduct      {}",
                match magi::agent::pick(
                    &cfg.agents,
                    magi::config::primary(cfg.roles.conductor.as_ref()),
                    &magi::agent::installed,
                ) {
                    Ok(s) => s.display(),
                    Err(e) => format!("unusable: {e}"),
                }
            );
        }
        Err(e) => println!("\nroster     unusable: {e}"),
    }
    println!(
        "\nverify.e2e   {}\nverify.gate  {}\nmerge        {:?}",
        Config::describe_composed(
            &from,
            &cfg.verify.e2e,
            "verify.e2e",
            "(none — the review loop has no real-machine leg)"
        ),
        Config::describe_composed(
            &from,
            &cfg.verify.gate,
            "verify.gate",
            "(none — nothing blocks a merge)"
        ),
        cfg.merge.mode
    );
    println!(
        "verify timeout {}s (review seat timeout {}s — inherited when [graph] \
         timeout_verify is omitted; an explicit timeout_verify is independent)",
        cfg.graph.verify_timeout(),
        cfg.graph.timeout_review
    );
    println!(
        "e2e schedule {}",
        if cfg.graph.e2e_every_round {
            "every round ([graph] e2e_every_round = true)"
        } else {
            "deferred while blocking findings remain and a round is left \
             (default; set [graph] e2e_every_round = true for the old \
             every-round diagnostic behaviour)"
        }
    );
    println!("runs         {}", magi::run::runs_root().display());
    print!("{}", doctor_queue_and_loop(&magi::run::home()));
    Ok(())
}

/// The agent-CLI section of `magi doctor`: one row per kind the roster can
/// name, saying whether its program is on `PATH`.
///
/// The list comes from [`magi::config::AgentKind::ALL`] rather than being typed
/// out here, which is what keeps a newly added kind from being silently absent
/// from the one command an operator runs to find out what is installed. A
/// `command` seat has no fixed program - its executable is whatever the config
/// names - so it is listed under `agent` and is never reported missing.
fn doctor_agents() -> String {
    let mut s = String::new();
    for kind in magi::config::AgentKind::ALL {
        match kind.program() {
            Some(program) => {
                let _ = writeln!(
                    s,
                    "{program:<10} {}",
                    if magi::config::which(program) {
                        "found"
                    } else {
                        "not on PATH"
                    }
                );
            }
            None => {
                let _ = writeln!(
                    s,
                    "{:<10} configured per repo (no fixed program)",
                    kind.as_str()
                );
            }
        }
    }
    s
}

/// The queue and loop section of `magi doctor`: how much work is backed up,
/// whether `magi serve` is the one moving it, and how far this build's view
/// of the runs directory can be trusted.
///
/// Separate from the async probes above and driven from an explicit `home`
/// rather than the process-global [`magi::run::home`], so a test can point it
/// at a temp directory instead of fighting the `OnceLock` every other caller
/// of that function shares. A fresh install has no queue directory and no
/// daemon file; both collapse to empty results rather than an error, so
/// `doctor` stays the first thing worth running on one.
fn doctor_queue_and_loop(home: &Path) -> String {
    let mut s = String::new();

    let tasks = Queue::at(home.join("queue")).list();
    let (mut queued, mut running, mut failed, mut held, mut done, mut blocked, mut parked) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    for t in &tasks {
        match t.status {
            TaskStatus::Queued => queued += 1,
            TaskStatus::Running => running += 1,
            TaskStatus::Failed => failed += 1,
            TaskStatus::Held => held += 1,
            TaskStatus::Done => done += 1,
            TaskStatus::Blocked => blocked += 1,
            TaskStatus::Parked => parked += 1,
        }
    }
    let _ = writeln!(
        s,
        "\nqueue      {}",
        if tasks.is_empty() {
            "empty".to_owned()
        } else {
            format!(
                "queued {queued}, running {running}, blocked {blocked}, failed {failed}, \
                 held {held}, done {done}{}",
                if parked > 0 {
                    format!(", parked {parked}")
                } else {
                    String::new()
                }
            )
        }
    );
    if held > 0 {
        // The one queue state nothing will move without a human, so it gets
        // its own line and the command that fixes it, rather than being
        // just one more number in the summary above.
        let _ = writeln!(
            s,
            "held       {held} task{} waiting on a human — release with `magi task release`",
            if held == 1 { "" } else { "s" }
        );
    }

    // Reuse daemon.rs's own staleness rule rather than re-deriving it: a
    // heartbeat this build calls fresh must never disagree with what the web
    // UI or the daemon's own log already said about the same file.
    let now = jiff::Timestamp::now();
    let status = daemon::read_status(home);
    let alive = status.as_ref().is_some_and(|s| s.running(now));

    if running > 0 && !alive {
        // Worse than held, and easier to miss: nothing will ever settle these.
        // The loop only offers itself runnable tasks, and `running` is not one
        // of them, so a task whose daemon was killed mid-competition sits
        // there forever while the summary above cheerfully counts it as work
        // in progress.
        let _ = writeln!(
            s,
            "orphaned   {running} task{} left running by a daemon that is gone — \
             `magi task release` to try again, `magi task rm` to drop",
            if running == 1 { "" } else { "s" }
        );
    }

    match &status {
        Some(status) if status.running(now) => {
            match status.pid {
                Some(pid) => {
                    let _ = writeln!(s, "loop       running (pid {pid})");
                }
                None => {
                    let _ = writeln!(s, "loop       running");
                }
            }
            for current in &status.current {
                let _ = writeln!(s, "  working  task {} (run {})", current.task, current.run);
            }
        }
        Some(_) => {
            let _ = writeln!(s, "loop       not running (last heartbeat is stale)");
        }
        None => {
            let _ = writeln!(s, "loop       not running");
        }
    }

    // Label kept inside the 11-column gutter the rest of `doctor` uses; at
    // "runs unreadable" the value hung four characters past every other row.
    let _ = writeln!(s, "unreadable {}", web::runs_unreadable(&home.join("runs")));

    s
}

async fn probe(program: &str, args: &[&str]) -> String {
    let resolved = magi::config::find_program(program)
        .map_or_else(|| program.into(), std::path::PathBuf::into_os_string);
    match magi::proc::async_output(
        tokio::process::Command::new(resolved)
            .args(args)
            // `magi doctor` probes every agent CLI in the roster; unquieted that is
            // one console window per kind blinking past on Windows.
            .quiet(),
    )
    .await
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("(no output)")
            .to_owned(),
        Err(e) => format!("not available: {e}"),
    }
}

fn render_show(home: &Path, state: &RunState) -> String {
    let now = jiff::Timestamp::now();
    let claim = magi::daemon::claim_for_run(home, &state.id, now);
    let assessment = state.assess_liveness_under(home, claim, now);
    let superseded_by = state
        .pr_taken_over_by
        .clone()
        .or_else(|| Queue::at(home.join("queue")).superseded_by(&state.id))
        .as_deref()
        .map(magi::run::short_of)
        .map(str::to_owned);
    format!(
        "{}{}{}{}",
        report::superseded_notice(superseded_by.as_deref()),
        report::liveness_notice(state, assessment.verdict),
        report::run_with_liveness(state, Some(&assessment)),
        report::active_seats(state, assessment.verdict)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_talk_cli_exposes_request_sender_stdin_cursor_and_wait() {
        on_cli_stack(external_talk_cli_exposes_request_sender_stdin_cursor_and_wait_case);
    }

    async fn external_talk_cli_exposes_request_sender_stdin_cursor_and_wait_case() {
        let parsed = Cli::try_parse_from([
            "magi",
            "talk",
            "send",
            "chat",
            "--request",
            "req-1",
            "--sender",
            "Claude CLI",
            "--json",
            "-",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Talk {
                command: TalkCmd::Send { id, request, sender, text, json: true },
            }) if id == "chat" && request == "req-1" && sender == "Claude CLI" && text == "-"
        ));
        let parsed = Cli::try_parse_from([
            "magi", "talk", "history", "chat", "--after", "cursor", "--json",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Talk {
                command: TalkCmd::History { after: Some(cursor), json: true, .. },
            }) if cursor == "cursor"
        ));
        let parsed = Cli::try_parse_from([
            "magi",
            "talk",
            "reply",
            "chat",
            "--request",
            "req-1",
            "--wait",
            "30",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Talk {
                command: TalkCmd::Reply { request, wait: 30, json: true, .. },
            }) if request == "req-1"
        ));
        assert!(Cli::try_parse_from(["magi", "talk", "list", "--json"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "magi",
                "talk",
                "send",
                "chat",
                "--sender",
                "Claude CLI",
                "hello",
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["magi", "talk", "reply", "chat"]).is_err());
        assert!(Cli::try_parse_from(["magi", "talk", "post", "chat", "hello"]).is_ok());
    }

    #[test]
    fn external_chat_cli_allows_inspection_but_not_owner_actions() {
        on_cli_stack(external_chat_cli_allows_inspection_but_not_owner_actions_case);
    }

    async fn external_chat_cli_allows_inspection_but_not_owner_actions_case() {
        for args in [
            vec!["task", "list", "--json"],
            vec!["task", "show", "task"],
            vec!["task", "wait", "task", "--timeout", "0", "--json"],
            vec!["talk", "list", "--json"],
            vec!["talk", "history", "chat"],
            vec!["talk", "reply", "chat", "--request", "req"],
            vec!["show"],
        ] {
            let cli = Cli::try_parse_from(std::iter::once("magi").chain(args)).unwrap();
            assert!(external_chat_read_only(&cli.command.unwrap()));
        }
        for args in [
            vec!["task", "add", "do work"],
            vec!["task", "hold", "task"],
            vec!["task", "control", "hold", "task"],
            vec!["ask", "--summary", "decision"],
            vec!["answer", "question", "--reply", "approve"],
            vec![
                "talk",
                "send",
                "chat",
                "--request",
                "req",
                "--sender",
                "Claude",
                "hello",
            ],
            vec!["talk", "post", "chat", "hello"],
            vec!["init"],
            vec!["serve"],
        ] {
            let cli = Cli::try_parse_from(std::iter::once("magi").chain(args)).unwrap();
            assert!(!external_chat_read_only(&cli.command.unwrap()));
        }
    }

    #[test]
    fn reconciliation_cli_requires_explicit_authority_and_separate_apply() {
        on_cli_stack(reconciliation_cli_requires_explicit_authority_and_separate_apply_case);
    }

    async fn reconciliation_cli_requires_explicit_authority_and_separate_apply_case() {
        assert!(Cli::try_parse_from(["magi", "task", "reconcile-retention", "task"]).is_err());
        let parsed = Cli::try_parse_from([
            "magi",
            "task",
            "reconcile-retention",
            "task",
            "--authority-run",
            "run",
            "--apply",
            "plan",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Task {
                command: TaskCmd::ReconcileRetention { apply: Some(_), .. },
                ..
            })
        ));
    }

    #[test]
    fn rm_fallback_rejects_two_starts_and_keeps_cli_pick_order() {
        let mut before = RunOpts::default();
        before.sources.pick_commit = vec!["abc1234".into()];
        let mut after = RunOpts::default();
        after.sources.pick_commit = vec!["def5678".into()];
        assert_eq!(
            after.merge(before).unwrap().sources.pick_commit,
            ["abc1234", "def5678"]
        );
        let mut before = RunOpts::default();
        before.sources.start_from = Some("one".into());
        let mut after = RunOpts::default();
        after.sources.start_from = Some("two".into());
        assert!(after.merge(before).is_err());
    }

    #[test]
    fn source_replacement_uses_the_tasks_explicit_config() {
        on_cli_stack(source_replacement_uses_the_tasks_explicit_config_case);
    }

    async fn source_replacement_uses_the_tasks_explicit_config_case() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .quiet()
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        std::fs::write(
            repo.join("magi.toml"),
            "[merge]\nremote = 'origin'\nbase = 'main'\n",
        )
        .unwrap();
        git(&["add", "magi.toml"]);
        for message in ["base", "origin feature", "upstream feature"] {
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ]);
            let sha = git(&["rev-parse", "HEAD"]);
            let refs: &[&str] = match message {
                "base" => &["refs/remotes/origin/main", "refs/remotes/upstream/main"],
                "origin feature" => &["refs/remotes/origin/feature"],
                _ => &["refs/remotes/upstream/feature"],
            };
            for reference in refs {
                git(&["update-ref", reference, &sha]);
            }
        }
        let expected = git(&["rev-parse", "refs/remotes/upstream/feature"]);
        let config = dir.path().join("custom.toml");
        std::fs::write(&config, "[merge]\nremote = 'upstream'\nbase = 'main'\n").unwrap();
        let queue = Queue::at(dir.path().join("queue"));
        let mut task = Task::new(
            "retry".into(),
            "implement".into(),
            repo,
            queue::Source::Human,
        );
        task.overrides = Some(queue::RunOverrides {
            config: Some(config),
            ..Default::default()
        });
        task.hold_manual(Some("preparation failed".into()));
        queue.put(&mut task).unwrap();
        task_cmd_on(
            TaskCmd::Sources {
                id: task.id.clone(),
                sources: SourceArgs {
                    start_from: Some("feature".into()),
                    ..Default::default()
                },
                clear: false,
            },
            queue.clone(),
        )
        .await
        .unwrap();
        let updated = queue.get(&task.id).unwrap();
        assert_eq!(updated.sources.start_from.unwrap().sha, expected);
        assert_eq!(updated.status, TaskStatus::Held);
    }

    #[test]
    fn source_clear_preserves_instruction_and_requires_the_task_claim() {
        on_cli_stack(source_clear_preserves_instruction_and_requires_the_task_claim_case);
    }

    async fn source_clear_preserves_instruction_and_requires_the_task_claim_case() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::at(dir.path().join("queue"));
        let mut task = Task::new(
            "historical example".into(),
            "Do not import abc1234".into(),
            dir.path().to_path_buf(),
            queue::Source::Human,
        );
        task.sources.start_from = Some(magi::refs::Input {
            token: "selected".into(),
            sha: "1".repeat(40),
            provenance: magi::refs::Provenance::ExplicitCli,
        });
        task.hold_manual(Some("inspect sources".into()));
        queue.put(&mut task).unwrap();
        let command = || TaskCmd::Sources {
            id: task.id.clone(),
            sources: SourceArgs::default(),
            clear: true,
        };
        let claim = queue.claim(&task.id).unwrap();
        assert!(task_cmd_on(command(), queue.clone()).await.is_err());
        drop(claim);
        task_cmd_on(command(), queue.clone()).await.unwrap();
        let cleared = queue.get(&task.id).unwrap();
        assert_eq!(cleared.sources, magi::refs::Sources::default());
        assert_eq!(cleared.instruction, task.instruction);
        assert_eq!(cleared.status, TaskStatus::Held);
    }

    #[test]
    fn source_options_are_structured_and_preserve_pick_order() {
        on_cli_stack(source_options_are_structured_and_preserve_pick_order_case);
    }

    async fn source_options_are_structured_and_preserve_pick_order_case() {
        for args in [
            vec![
                "magi",
                "run",
                "--start-from",
                "feature/work",
                "--pick-commit",
                "abc1234",
                "--pick-commit",
                "def5678",
                "fix it",
            ],
            vec![
                "magi",
                "task",
                "add",
                "--start-from",
                "feature/work",
                "--pick-commit",
                "abc1234",
                "--pick-commit",
                "def5678",
                "fix it",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let sources = match cli.command.unwrap() {
                Command::Run { opts, .. } => opts.sources,
                Command::Task {
                    command: TaskCmd::Add { sources, .. },
                    ..
                } => sources,
                other => panic!("unexpected command: {other:?}"),
            };
            assert_eq!(sources.start_from.as_deref(), Some("feature/work"));
            assert_eq!(sources.pick_commit, ["abc1234", "def5678"]);
        }
        assert!(
            Cli::try_parse_from([
                "magi",
                "task",
                "sources",
                "id",
                "--clear",
                "--start-from",
                "branch"
            ])
            .is_err()
        );
    }

    #[test]
    fn review_accepts_a_build_cache_override_but_resume_uses_the_saved_policy() {
        on_cli_stack(review_accepts_a_build_cache_override_but_resume_uses_the_saved_policy_case);
    }

    async fn review_accepts_a_build_cache_override_but_resume_uses_the_saved_policy_case() {
        let cli =
            Cli::try_parse_from(["magi", "review", "branch", "--build-cache", "isolated"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Review {
                build_cache: Some(BuildCache::Isolated),
                ..
            })
        ));
        assert!(
            Cli::try_parse_from([
                "magi",
                "run",
                "--resume",
                "run",
                "--build-cache",
                "isolated",
            ])
            .is_err()
        );
    }

    #[test]
    fn clap_color_reads_no_color_before_the_terminator() {
        let a = |v: &[&str]| {
            v.iter()
                .map(Into::into)
                .collect::<Vec<std::ffi::OsString>>()
        };
        assert_eq!(clap_color(&a(&["magi", "--help"])), clap::ColorChoice::Auto);
        assert_eq!(
            clap_color(&a(&["magi", "--no-color", "--help"])),
            clap::ColorChoice::Never
        );
        assert_eq!(
            clap_color(&a(&["magi", "run", "--help", "--no-color"])),
            clap::ColorChoice::Never
        );
        assert_eq!(
            clap_color(&a(&["magi", "run", "--", "--no-color"])),
            clap::ColorChoice::Auto
        );
    }

    #[test]
    fn resume_owner_creation_is_claimed_and_preserves_later_owner_edits() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::at(dir.path().join("queue"));
        let repo = Path::new("/repo");
        let sources = magi::refs::Sources {
            start_from: Some(magi::refs::Input {
                token: "feature/selected".into(),
                sha: "1".repeat(40),
                provenance: magi::refs::Provenance::ExplicitCli,
            }),
            ..Default::default()
        };
        let claim_owner = || {
            magi::direct::claim_resume_owner(
                &queue,
                "run-1",
                "do it",
                repo,
                Source::Human,
                &sources,
            )
        };
        assert!(magi::direct::resume_owner(&queue, "run-1").is_none());
        let (mut filed, claim) = claim_owner().unwrap();
        assert!(queue.claim(&filed.id).is_err());
        assert!(
            claim_owner().is_err(),
            "a second resume cannot claim the same owner"
        );
        drop(claim);

        // A later explicit edit wins over the older checkpoint's imports.
        filed.sources = magi::refs::Sources::default();
        queue.put(&mut filed).unwrap();
        let (reopened, _claim) = claim_owner().unwrap();
        assert_eq!(reopened.id, filed.id, "resume must not file a second owner");
        assert_eq!(reopened.sources, magi::refs::Sources::default());
    }

    #[test]
    fn cli_definition_is_valid() {
        on_cli_stack(cli_definition_is_valid_case);
    }

    async fn cli_definition_is_valid_case() {
        on_command_tree_stack(|| Cli::command().debug_assert());
    }

    #[test]
    fn a_blocked_run_that_did_not_error_still_exits_non_zero() {
        // `execute()` returns `Ok(())` for a run that walked to completion,
        // `Blocked` included — a caller reading only the exit code must not
        // mistake that for success.
        assert!(exit_status(Ok(()), RunStatus::Blocked, false).is_err());
    }

    #[test]
    fn a_stalled_run_that_did_not_error_still_exits_non_zero() {
        // `Stalled` means the verdict itself is not trustworthy (quorum
        // lost); it must read no better than `Blocked` from the exit code.
        assert!(exit_status(Ok(()), RunStatus::Stalled, false).is_err());
    }

    #[test]
    fn a_blocked_run_that_left_a_pull_request_open_still_exits_zero() {
        // `daemon::settle` treats `Blocked` with a PR open as a hand-off, not
        // a failure — the exit code must agree, or a land loop that stopped
        // waiting on CI/approval would look like a broken run from the shell.
        assert!(exit_status(Ok(()), RunStatus::Blocked, true).is_ok());
    }

    #[test]
    fn a_ready_or_merged_run_exits_zero() {
        assert!(exit_status(Ok(()), RunStatus::Ready, false).is_ok());
        assert!(exit_status(Ok(()), RunStatus::Merged, false).is_ok());
    }

    #[test]
    fn a_verified_noop_run_exits_zero() {
        // Settles through `Task::handed_off`, the same hand-off-to-a-human
        // shape as `Blocked` with a PR open, not `Task::fail` — the exit
        // code must agree that this is not the error `Blocked`/`Stalled`
        // are.
        assert!(exit_status(Ok(()), RunStatus::VerifiedNoop, false).is_ok());
    }

    #[test]
    fn an_earlier_error_is_never_swallowed_by_the_status_check() {
        let err = exit_status(Err(anyhow::anyhow!("boom")), RunStatus::Ready, false);
        assert_eq!(err.unwrap_err().to_string(), "boom");
    }

    #[test]
    fn ask_thread_parses_and_answer_say_is_exclusive_with_reply_and_list() {
        on_cli_stack(ask_thread_parses_and_answer_say_is_exclusive_with_reply_and_list_case);
    }

    async fn ask_thread_parses_and_answer_say_is_exclusive_with_reply_and_list_case() {
        let asked = Cli::try_parse_from([
            "magi",
            "ask",
            "--summary",
            "no server to run",
            "--thread",
            "ab12",
            "--choice",
            "SQLite",
        ])
        .unwrap();
        match asked.command {
            Some(Command::Ask {
                thread, choices, ..
            }) => {
                assert_eq!(thread.as_deref(), Some("ab12"));
                assert_eq!(choices, ["SQLite"]);
            }
            other => panic!("expected Command::Ask, got {other:?}"),
        }

        // A fresh ask carries no `--thread` at all: the flag must not force
        // the flow it exists to make optional.
        let fresh = Cli::try_parse_from(["magi", "ask", "--summary", "which backend?"]).unwrap();
        match fresh.command {
            Some(Command::Ask { thread, .. }) => assert!(thread.is_none()),
            other => panic!("expected Command::Ask, got {other:?}"),
        }

        let say = Cli::try_parse_from(["magi", "answer", "ab12", "--say", "why?"]).unwrap();
        match say.command {
            Some(Command::Answer { say, reply, .. }) => {
                assert_eq!(say.as_deref(), Some("why?"));
                assert!(reply.is_none());
            }
            other => panic!("expected Command::Answer, got {other:?}"),
        }

        // `--say` and `--reply` are two different answers to the same
        // question and cannot both be given - a question is either answered
        // or asked back, never both in one call.
        let clash = Cli::try_parse_from([
            "magi", "answer", "ab12", "--say", "why?", "--reply", "SQLite",
        ])
        .unwrap_err();
        assert_eq!(clash.kind(), clap::error::ErrorKind::ArgumentConflict);

        for other in [["--say", "why?"], ["--reply", "SQLite"]] {
            let clash =
                Cli::try_parse_from(["magi", "answer", "ab12", "--ask-chat", other[0], other[1]])
                    .unwrap_err();
            assert_eq!(clash.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        let alone = Cli::try_parse_from(["magi", "answer", "ab12", "--ask-chat"]).unwrap();
        assert!(matches!(
            alone.command,
            Some(Command::Answer { ask_chat: true, .. })
        ));

        let clash_list =
            Cli::try_parse_from(["magi", "answer", "ab12", "--say", "why?", "--list"]).unwrap_err();
        assert_eq!(clash_list.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn ask_wait_parses_alone_and_needs_no_summary() {
        on_cli_stack(ask_wait_parses_alone_and_needs_no_summary_case);
    }

    async fn ask_wait_parses_alone_and_needs_no_summary_case() {
        // `--wait` has nothing new to say, so it is the one shape of
        // `magi ask` that must parse without `--summary` at all.
        let resumed = Cli::try_parse_from(["magi", "ask", "--wait", "ab12"]).unwrap();
        match resumed.command {
            Some(Command::Ask { summary, wait, .. }) => {
                assert!(summary.is_none());
                assert_eq!(wait.as_deref(), Some("ab12"));
            }
            other => panic!("expected Command::Ask, got {other:?}"),
        }

        // Every other shape still needs one, `--wait` absent or not.
        assert!(Cli::try_parse_from(["magi", "ask"]).is_err());

        // `--wait` is its own flow: pairing it with a reply's arguments is a
        // caller confusing "resume" with "reply", and clap catches it before
        // the run ever reaches the ownership check.
        for clash in [
            ["magi", "ask", "--wait", "ab12", "--thread", "ab12"].as_slice(),
            ["magi", "ask", "--wait", "ab12", "--summary", "x"].as_slice(),
        ] {
            let e = Cli::try_parse_from(clash).unwrap_err();
            assert_eq!(
                e.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{clash:?}"
            );
        }
    }

    /// `magi fold --merged <url>` used to default an omitted id to the most
    /// recent run on the machine — the same class of bug behind the
    /// shun/8c75 incident, where that default picked a completely unrelated,
    /// still-in-progress run and rewrote its status from another
    /// repository's pull request. `--merged` now requires an explicit id;
    /// plain `fold` (just worktree cleanup) keeps the old default.
    #[test]
    fn fold_merged_requires_an_explicit_run_id() {
        on_cli_stack(fold_merged_requires_an_explicit_run_id_case);
    }

    async fn fold_merged_requires_an_explicit_run_id_case() {
        let err =
            Cli::try_parse_from(["magi", "fold", "--merged", "https://github.com/o/r/pull/1"])
                .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        let with_id = Cli::try_parse_from([
            "magi",
            "fold",
            "20260901-000000-aaaa",
            "--merged",
            "https://github.com/o/r/pull/1",
        ])
        .unwrap();
        match with_id.command {
            Some(Command::Fold { id, merged, .. }) => {
                assert_eq!(id.as_deref(), Some("20260901-000000-aaaa"));
                assert_eq!(merged.as_deref(), Some("https://github.com/o/r/pull/1"));
            }
            other => panic!("expected Command::Fold, got {other:?}"),
        }
    }

    #[test]
    fn fold_recovery_override_requires_explicit_exclusive_selection() {
        on_cli_stack(fold_recovery_override_requires_explicit_exclusive_selection_case);
    }

    async fn fold_recovery_override_requires_explicit_exclusive_selection_case() {
        let flag = "--override-recovery-retention";
        let id = "20260901-000000-aaaa";
        assert!(Cli::try_parse_from(["magi", "fold", flag]).is_err());
        assert!(Cli::try_parse_from(["magi", "fold", id, flag, "--all"]).is_ok());
        for args in [
            vec!["--repair-prs"],
            vec!["--show-seats"],
            vec!["--restore-seat", "head", "--dest", "new"],
            vec!["--merged", "https://github.com/o/r/pull/1"],
        ] {
            assert!(
                Cli::try_parse_from(["magi", "fold", id, flag].into_iter().chain(args)).is_err()
            );
        }
    }

    #[test]
    fn archived_seat_commands_require_explicit_run_and_new_destination() {
        on_cli_stack(archived_seat_commands_require_explicit_run_and_new_destination_case);
    }

    async fn archived_seat_commands_require_explicit_run_and_new_destination_case() {
        let id = "20260901-000000-aaaa";
        assert!(Cli::try_parse_from(["magi", "fold", "--show-seats"]).is_err());
        assert!(Cli::try_parse_from(["magi", "fold", id, "--show-seats"]).is_ok());
        assert!(Cli::try_parse_from(["magi", "fold", id, "--restore-seat", "head"]).is_err());
        assert!(
            Cli::try_parse_from([
                "magi",
                "fold",
                id,
                "--restore-seat",
                "head",
                "--dest",
                "new"
            ])
            .is_ok()
        );
        for option in ["--all", "--repair-prs", "--show-seats"] {
            assert!(
                Cli::try_parse_from([
                    "magi",
                    "fold",
                    id,
                    "--restore-seat",
                    "head",
                    "--dest",
                    "new",
                    option
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn plain_fold_still_allows_an_omitted_run_id() {
        on_cli_stack(plain_fold_still_allows_an_omitted_run_id_case);
    }

    async fn plain_fold_still_allows_an_omitted_run_id_case() {
        let bare = Cli::try_parse_from(["magi", "fold"]).unwrap();
        match bare.command {
            Some(Command::Fold { id, merged, .. }) => {
                assert!(id.is_none());
                assert!(merged.is_none());
            }
            other => panic!("expected Command::Fold, got {other:?}"),
        }
    }

    #[test]
    fn a_wait_is_refused_on_a_question_another_run_asked_but_not_from_a_terminal() {
        let q = ask::Question::new(
            "20260908-205802-c9eb".to_owned(),
            "implement".to_owned(),
            "impl-A".to_owned(),
            "does this need a migration?".to_owned(),
            String::new(),
            Vec::new(),
        );

        let e = question_belongs_to_this_run(&q, "some-other-run", "wait on")
            .unwrap_err()
            .to_string();
        assert!(e.contains("belongs to run"), "{e}");
        assert!(
            e.contains("wait on"),
            "the refusal names what was refused: {e}"
        );

        assert!(
            question_belongs_to_this_run(&q, "20260908-205802-c9eb", "wait on").is_ok(),
            "the run that asked may always wait on its own question"
        );
        assert!(
            question_belongs_to_this_run(&q, "", "wait on").is_ok(),
            "an empty run means a human at a terminal, never refused"
        );
        // The check reads the question but never writes it.
        assert_eq!(q.status, ask::QuestionStatus::Open);
    }

    #[test]
    fn the_wait_budget_is_anchored_on_when_the_question_was_first_asked() {
        let hour_ago = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(3600);

        // Half the answer_timeout has already passed; roughly the other half
        // is left. Generous slack because the test itself takes real time.
        let remaining = remaining_answer_budget(hour_ago, 7200);
        assert!(
            remaining.as_secs() > 3500 && remaining.as_secs() <= 3600,
            "{remaining:?}"
        );

        // The whole answer_timeout already elapsed: nothing is left, and
        // computing that must not panic on an underflowed duration.
        let expired = remaining_answer_budget(hour_ago, 1800);
        assert_eq!(expired, std::time::Duration::ZERO);
    }

    fn ask_question(summary: &str) -> ask::Question {
        ask::Question::new(
            "20260908-205802-c9eb".to_owned(),
            "implement".to_owned(),
            "impl-A".to_owned(),
            summary.to_owned(),
            String::new(),
            Vec::new(),
        )
    }

    #[test]
    fn a_wait_enforces_the_deadline_the_question_was_first_asked_with_not_a_later_default() {
        // The bug this guards against: a question filed with `--timeout 300`
        // outlives a `--wait` call that omits `--timeout` and would otherwise
        // fall back to the config's answer_timeout (86400) - stretching a
        // five-minute question's life two hundred and eighty-eight times over.
        let mut q = ask_question("does this need a migration?");
        q.answer_timeout = 300;
        assert_eq!(
            answer_timeout_for_wait(&q, 86_400),
            300,
            "the recorded budget wins over any fallback, larger or smaller"
        );
        assert_eq!(
            answer_timeout_for_wait(&q, 60),
            300,
            "a smaller fallback must not cut the recorded budget short either"
        );

        // Only a question with nothing recorded - written before this field
        // existed, or by a flow that never resumes a sliced wait - falls back
        // to whatever the caller was given.
        q.answer_timeout = 0;
        assert_eq!(answer_timeout_for_wait(&q, 86_400), 86_400);
    }

    #[test]
    fn a_wait_on_a_question_answered_in_the_gap_prints_the_answer_instead_of_erroring() {
        // Exactly the race `magi ask --wait` has to survive: the owner
        // answers between one call reporting `Wait::Pending` and the next
        // `--wait` picking the question back up. That is not a failure - it
        // is the answer a wait that never got interrupted would have printed.
        let mut q = ask_question("which backend?");
        q.answer(ask::Answer::Text("SQLite".to_owned())).unwrap();
        assert_eq!(
            resolved_before_the_wait_even_starts(&q).unwrap(),
            Some("SQLite".to_owned())
        );
    }

    #[test]
    fn a_wait_on_an_abandoned_question_is_refused_with_a_reason() {
        let mut q = ask_question("which backend?");
        q.abandon("timed out");
        let e = resolved_before_the_wait_even_starts(&q)
            .unwrap_err()
            .to_string();
        assert!(e.contains("abandoned"), "{e}");
    }

    #[test]
    fn a_wait_on_a_still_open_question_is_told_to_keep_going() {
        let q = ask_question("which backend?");
        assert_eq!(resolved_before_the_wait_even_starts(&q).unwrap(), None);
    }

    #[tokio::test]
    async fn task_from_argv_is_joined() {
        let words = vec!["add".to_owned(), "retries".to_owned()];
        assert_eq!(task_text(&words, None, None).await.unwrap(), "add retries");
    }

    #[tokio::test]
    async fn empty_task_is_rejected() {
        assert!(task_text(&[], None, None).await.is_err());
        assert!(task_text(&["   ".to_owned()], None, None).await.is_err());
    }

    #[tokio::test]
    async fn task_from_file_is_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.md");
        std::fs::write(&path, "line one\nline two\n").unwrap();
        let text = task_text(&[], Some(&path), None).await.unwrap();
        assert!(text.contains("line two"));

        let empty = dir.path().join("empty.md");
        std::fs::write(&empty, "  \n").unwrap();
        assert!(task_text(&[], Some(&empty), None).await.is_err());
    }

    #[test]
    fn doctor_reports_an_empty_queue_and_no_loop_on_a_fresh_install() {
        let dir = tempfile::tempdir().unwrap();
        let text = doctor_queue_and_loop(dir.path());
        assert!(text.contains("queue      empty"), "{text}");
        assert!(!text.contains("held"), "nothing to release: {text}");
        assert!(text.contains("loop       not running"), "{text}");
        assert!(text.contains("unreadable 0"), "{text}");
    }

    /// Every kind the roster can name is listed by the command an operator runs
    /// to find out what this machine has. When the list lived here as four
    /// strings, adding `omp` to the roster left it invisible in `magi doctor` -
    /// which reads as "not installed" to the person asking.
    #[test]
    fn doctor_lists_every_agent_kind_the_roster_can_name() {
        let text = doctor_agents();
        for kind in magi::config::AgentKind::ALL {
            let name = kind.program().unwrap_or(kind.as_str());
            assert!(
                text.lines().any(|l| l.starts_with(name)),
                "{name} is missing from the doctor roster:\n{text}"
            );
        }
        // A `command` seat's program is whatever the repo config names, so it
        // must not be reported as missing from PATH.
        assert!(
            text.contains("configured per repo"),
            "a command seat has no fixed program to probe:\n{text}"
        );
    }

    fn task(status: TaskStatus) -> Task {
        let mut t = Task::new(
            "add retries".to_owned(),
            "add retries".to_owned(),
            PathBuf::from("/repo"),
            Source::Human,
        );
        t.status = status;
        t
    }

    #[test]
    fn repos_text_says_nothing_found_rather_than_printing_an_empty_table() {
        let text = repos_text(&[]);
        assert!(text.contains("no repositories found"), "{text}");
    }

    #[test]
    fn repos_text_prints_one_line_of_name_and_path_per_repository() {
        let found = [
            repos::Repo {
                name: "yukimemi/magi".to_owned(),
                path: PathBuf::from("/home/yukimemi/src/github.com/yukimemi/magi"),
            },
            repos::Repo {
                name: "yukimemi/rvpm".to_owned(),
                path: PathBuf::from("/home/yukimemi/src/github.com/yukimemi/rvpm"),
            },
        ];
        let text = repos_text(&found);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines[0].contains("yukimemi/magi")
                && lines[0].contains("/home/yukimemi/src/github.com/yukimemi/magi"),
            "{text}"
        );
        assert!(
            lines[1].contains("yukimemi/rvpm")
                && lines[1].contains("/home/yukimemi/src/github.com/yukimemi/rvpm"),
            "{text}"
        );
    }

    #[test]
    fn doctor_counts_queued_tasks_and_calls_out_a_held_one_with_no_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::at(dir.path().join("queue"));
        for status in [TaskStatus::Queued, TaskStatus::Queued, TaskStatus::Held] {
            queue.put(&mut task(status)).unwrap();
        }

        let text = doctor_queue_and_loop(dir.path());

        assert!(
            text.contains("queue      queued 2, running 0, blocked 0, failed 0, held 1, done 0"),
            "{text}"
        );
        assert!(
            text.contains(
                "held       1 task waiting on a human — release with `magi task release`"
            ),
            "{text}"
        );
        assert!(text.contains("loop       not running"), "{text}");
    }

    #[test]
    fn a_task_left_running_by_a_dead_daemon_is_called_out() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut t = magi::queue::Task::new(
            "port the retry logic".to_owned(),
            "do it".to_owned(),
            PathBuf::from("/repo"),
            magi::queue::Source::Human,
        );
        t.start("20260903-080619-01c2".to_owned());
        q.put(&mut t).unwrap();

        // No daemon at all: the task can only be sitting there.
        let orphaned = doctor_queue_and_loop(dir.path());
        assert!(
            orphaned.contains("orphaned   1 task left running"),
            "{orphaned}"
        );
        assert!(
            orphaned.contains("magi task release"),
            "the report must name the way out: {orphaned}"
        );

        // A live daemon working on it is ordinary progress, not an orphan.
        let mut beat = daemon::Status::new();
        beat.current = vec![daemon::Current {
            worker: None,
            task: t.id.clone(),
            run: "20260903-080619-01c2".to_owned(),
        }];
        beat.updated_at = jiff::Timestamp::now();
        daemon::write_status_to(&dir.path().join("daemon.json"), &beat).unwrap();
        let working = doctor_queue_and_loop(dir.path());
        assert!(!working.contains("orphaned"), "{working}");
    }

    #[test]
    fn doctor_reports_the_loop_running_a_task() {
        let dir = tempfile::tempdir().unwrap();
        let mut status = magi::daemon::Status::new();
        status.pid = 4242;
        status.current = vec![magi::daemon::Current {
            worker: None,
            task: "20260902-140501-t111".to_owned(),
            run: "20260902-140502-r111".to_owned(),
        }];
        magi::daemon::write_status_to(&dir.path().join("daemon.json"), &status).unwrap();

        let text = doctor_queue_and_loop(dir.path());

        assert!(text.contains("loop       running (pid 4242)"), "{text}");
        assert!(
            text.contains("working  task 20260902-140501-t111 (run 20260902-140502-r111)"),
            "{text}"
        );
    }

    #[test]
    fn a_stale_daemon_file_reports_not_running_rather_than_work_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let mut status = magi::daemon::Status::new();
        status.updated_at = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(60);
        status.current = vec![magi::daemon::Current {
            worker: None,
            task: "20260902-140501-t111".to_owned(),
            run: "20260902-140502-r111".to_owned(),
        }];
        magi::daemon::write_status_to(&dir.path().join("daemon.json"), &status).unwrap();

        let text = doctor_queue_and_loop(dir.path());

        assert!(
            text.contains("loop       not running"),
            "a stale heartbeat must not claim work is in flight: {text}"
        );
        assert!(!text.contains("20260902-140501-t111"), "{text}");
    }

    #[test]
    fn doctor_counts_runs_this_build_cannot_parse() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        std::fs::create_dir_all(runs.join("20260902-140502-bad")).unwrap();
        std::fs::write(
            runs.join("20260902-140502-bad").join("run.json"),
            "{ truncated",
        )
        .unwrap();

        let text = doctor_queue_and_loop(dir.path());

        assert!(text.contains("unreadable 1"), "{text}");
    }

    #[test]
    fn standing_cli_requires_the_task_and_its_evidence_together() {
        on_cli_stack(standing_cli_requires_the_task_and_its_evidence_together_case);
    }

    async fn standing_cli_requires_the_task_and_its_evidence_together_case() {
        let args = ["magi", "task", "control", "--standing-task", "c9bf"];
        assert!(Cli::try_parse_from(args.into_iter().chain(["release", "c9bf"])).is_err());
        let cli = Cli::try_parse_from(args.into_iter().chain([
            "--evidence",
            "Cache no longer leased",
            "release",
            "c9bf",
        ]))
        .unwrap();
        let Some(Command::Task {
            command:
                TaskCmd::Control {
                    standing,
                    op: ControlCmd::Release { id },
                    ..
                },
        }) = cli.command
        else {
            panic!("expected standing release");
        };
        assert_eq!(standing.standing_task.as_deref(), Some(id.as_str()));
        assert_eq!(standing.evidence.as_deref(), Some("Cache no longer leased"));
    }

    #[test]
    fn pending_decision_controls_parse_without_owner_quote_evidence() {
        on_cli_stack(pending_decision_controls_parse_without_owner_quote_evidence_case);
    }

    async fn pending_decision_controls_parse_without_owner_quote_evidence_case() {
        let cli = Cli::try_parse_from([
            "magi",
            "task",
            "control",
            "--decision",
            "inquiry-a",
            "hold",
            "task-a",
            "owner requested a hold",
        ])
        .unwrap();
        let Some(Command::Task {
            command:
                TaskCmd::Control {
                    decision,
                    op: ControlCmd::Hold { id, reason },
                    ..
                },
            ..
        }) = cli.command
        else {
            panic!("expected a decision-linked hold");
        };
        assert_eq!(decision.as_deref(), Some("inquiry-a"));
        assert_eq!(id, "task-a");
        assert_eq!(reason, ["owner requested a hold"]);
        assert!(
            Cli::try_parse_from(["magi", "task", "control", "reconcile-decision", "inquiry-a"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "magi",
                "task",
                "control",
                "settle-decision",
                "inquiry-a",
                "--reason",
                "owner no longer needs an effect"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "magi",
                "task",
                "control",
                "settle-stale-decisions",
                "--reason",
                "close old decisions without acting on them"
            ])
            .is_ok()
        );
    }

    #[test]
    fn merge_pr_accepts_agent_arguments_without_a_quote() {
        on_cli_stack(merge_pr_accepts_agent_arguments_without_a_quote_case);
    }

    async fn merge_pr_accepts_agent_arguments_without_a_quote_case() {
        let head = "a".repeat(40);
        let args = [
            "magi",
            "task",
            "control",
            "merge-pr",
            "team/project",
            "7",
            "--head",
            &head,
            "--request",
            "merge-1",
        ];
        let cli = Cli::try_parse_from(args).unwrap();
        let Some(Command::Task {
            command:
                TaskCmd::Control {
                    op:
                        ControlCmd::MergePr {
                            repo,
                            number,
                            head: parsed_head,
                            request,
                        },
                    ..
                },
            ..
        }) = cli.command
        else {
            panic!("expected merge-pr control command");
        };
        assert_eq!(repo, "team/project");
        assert_eq!(number, 7);
        assert_eq!(parsed_head, head);
        assert_eq!(request, "merge-1");
        assert!(Cli::try_parse_from(args.into_iter().chain(["--quote", "マージして"])).is_err());
    }

    #[test]
    fn worker_task_prose_is_not_an_internal_control_command() {
        on_cli_stack(worker_task_prose_is_not_an_internal_control_command_case);
    }

    async fn worker_task_prose_is_not_an_internal_control_command_case() {
        let instruction =
            ["worker", "processes", "must", "survive", "web", "restart"].map(str::to_owned);
        assert!(
            mistyped_command("magi task add", &instruction, false, subcommand_words(),).is_none()
        );
    }

    #[test]
    fn a_mistyped_subcommand_never_becomes_a_task() {
        on_cli_stack(a_mistyped_subcommand_never_becomes_a_task_case);
    }

    async fn a_mistyped_subcommand_never_becomes_a_task_case() {
        let words = subcommand_words();
        // The words that actually bit: `run show` does not exist, so every
        // word became the instruction and a competition started.
        assert!(
            words.contains("show"),
            "the guard reads clap's own commands"
        );
        assert!(words.contains("rm"));
        assert!(words.contains("task"));

        let typo: Vec<String> = ["show", "3cbf"].iter().map(|s| (*s).to_owned()).collect();
        let why = mistyped_command("magi run", &typo, false, words).expect("refused");
        assert!(why.contains("`show` names a magi subcommand"), "{why}");
        assert!(
            why.contains("magi run -- show 3cbf"),
            "the error must show the way through: {why}"
        );

        // `--` is the way through, and it is honoured.
        assert!(mistyped_command("magi run", &typo, true, words).is_none());

        // A real instruction is untouched, whatever it says about runs.
        let real: Vec<String> = "delete the runs nobody wants any more"
            .split(' ')
            .map(ToOwned::to_owned)
            .collect();
        assert!(mistyped_command("magi run", &real, false, words).is_none());

        // Nothing to run is not this guard's business; clap already says so.
        assert!(mistyped_command("magi run", &[], false, words).is_none());
    }

    #[test]
    fn a_bare_query_by_id_never_becomes_a_task() {
        on_cli_stack(a_bare_query_by_id_never_becomes_a_task_case);
    }

    async fn a_bare_query_by_id_never_becomes_a_task_case() {
        // Both live incidents this guard was written for: `magi task add`
        // filed as an instruction the exact argv of a query command someone
        // meant to run, not a sentence anyone meant to implement.
        let words = subcommand_words();

        let list: Vec<String> = vec!["list".to_owned()];
        let why = mistyped_command("magi task add", &list, false, words).expect("refused");
        assert!(why.contains("`list` names a magi subcommand"), "{why}");
        assert!(why.contains("magi task add -- list"), "{why}");

        // `info` names no subcommand at all - the guard has to catch this one
        // by the id shape, not the first word.
        let info: Vec<String> = vec!["info".to_owned(), "20260912-114326-d3b8".to_owned()];
        assert!(!words.contains("info"));
        let why = mistyped_command("magi task add", &info, false, words).expect("refused");
        assert!(
            why.contains("looks like the arguments to a magi query command"),
            "{why}"
        );
        assert!(
            why.contains("magi task add -- info 20260912-114326-d3b8"),
            "{why}"
        );

        // `--` is honoured here too.
        assert!(mistyped_command("magi task add", &info, true, words).is_none());

        // A real instruction that merely mentions an id is untouched - only a
        // bare verb-and-id instruction is short enough to trip the guard.
        let real: Vec<String> = "backport the fix from run 20260912-114326-d3b8 onto main"
            .split(' ')
            .map(ToOwned::to_owned)
            .collect();
        assert!(mistyped_command("magi task add", &real, false, words).is_none());
    }

    #[test]
    fn a_leading_literal_magi_does_not_hide_the_subcommand_behind_it() {
        on_cli_stack(a_leading_literal_magi_does_not_hide_the_subcommand_behind_it_case);
    }

    async fn a_leading_literal_magi_does_not_hide_the_subcommand_behind_it_case() {
        // `subcommand_words()` reads clap's own tree, which never spells the
        // binary's own name as one of its subcommands - so "magi list" would
        // otherwise sail past the first-word check that catches "list" alone.
        let words = subcommand_words();
        assert!(!words.contains("magi"));

        let prefixed: Vec<String> = vec!["magi".to_owned(), "list".to_owned()];
        let why = mistyped_command("magi task add", &prefixed, false, words).expect("refused");
        assert!(why.contains("`list` names a magi subcommand"), "{why}");

        // The same stripping has to feed the id-shape check too.
        let prefixed_id: Vec<String> = vec![
            "magi".to_owned(),
            "info".to_owned(),
            "20260912-114326-d3b8".to_owned(),
        ];
        let why = mistyped_command("magi task add", &prefixed_id, false, words).expect("refused");
        assert!(
            why.contains("looks like the arguments to a magi query command"),
            "{why}"
        );

        // `--` still bypasses it, and a bare "magi" alone has nothing left to
        // check once stripped.
        assert!(mistyped_command("magi task add", &prefixed, true, words).is_none());
        assert!(mistyped_command("magi task add", &["magi".to_owned()], false, words).is_none());
    }

    #[test]
    fn a_long_stdin_body_is_never_second_guessed_by_the_unbounded_rule() {
        on_cli_stack(a_long_stdin_body_is_never_second_guessed_by_the_unbounded_rule_case);
    }

    async fn a_long_stdin_body_is_never_second_guessed_by_the_unbounded_rule_case() {
        // `task_text` reads stdin specifically so a multi-paragraph task
        // does not have to survive shell quoting as argv - subjecting that
        // body to rule 1's unbounded first-word check would refuse the
        // exact case stdin exists for, and then suggest rewriting it as argv
        // (`{command} -- {joined}`), which recreates the quoting problem.
        let words = subcommand_words();
        assert!(words.contains("add"), "the guard reads clap's own commands");

        guard_free_form_text(
            "magi task add",
            "add retries to the client, with exponential backoff and a cap \
             on attempts so a flaky endpoint cannot spin forever",
            false,
            words,
        )
        .expect("a real multi-word document must never be refused");

        // The two live incidents are still caught when they arrive this way.
        let err = guard_free_form_text("magi task add", "list", false, words)
            .expect_err("a bare query verb piped in is still a mistake");
        assert!(err.to_string().contains("names a magi subcommand"));

        let err = guard_free_form_text("magi task add", "info 20260912-114326-d3b8", false, words)
            .expect_err("a bare id lookup piped in is still a mistake");
        assert!(
            err.to_string()
                .contains("looks like the arguments to a magi query command")
        );

        // `--` on the argv side still bypasses it, body untouched.
        guard_free_form_text("magi task add", "list", true, words)
            .expect("the -- escape hatch must still work for a piped body");
    }

    #[test]
    fn only_a_seat_that_makes_something_may_ask_the_operator() {
        // The question that prompted this, verbatim from the deck:
        //   ラウンド 2 のレビュー結果を提出しますか？パッチに問題は見つかりませんでした。
        //   run b455  node review  seat review-2
        // A reviewer asking permission to submit its own findings cannot act
        // on the answer, and blocks the round while it waits.
        for mute in ["review", "judge", "deliberate", "vote"] {
            let why = asking_is_not_this_seat_s_job(mute)
                .unwrap_or_else(|| panic!("{mute} must not ask"));
            assert!(why.contains(mute), "the refusal names the node: {why}");
            assert!(
                why.contains("Return your findings"),
                "and says what to do instead: {why}"
            );
            assert!(
                why.contains("say so as a finding"),
                "including the escape for a genuinely ambiguous task: {why}"
            );
        }

        // The making nodes keep it: an implementer that cannot find the file
        // the instruction names has a question only the operator can answer.
        for allowed in ["implement", "fix", "chat", "land-approval", "ask"] {
            assert!(
                asking_is_not_this_seat_s_job(allowed).is_none(),
                "{allowed} must still be able to ask"
            );
        }
    }

    #[test]
    fn selected_pr_recovery_cli_requires_explicit_url_head_and_disposition() {
        on_cli_stack(selected_pr_recovery_cli_requires_explicit_url_head_and_disposition_case);
    }

    async fn selected_pr_recovery_cli_requires_explicit_url_head_and_disposition_case() {
        let parsed = Cli::try_parse_from([
            "magi",
            "task",
            "recover-pr",
            "t",
            "--pr",
            "https://example.test/team/project/pull/1",
            "--head",
            "aabb",
            "--source-head",
            "source",
            "--source-run",
            "20261018-200357-abcd",
            "--disposition",
            "review",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Task {
                command: TaskCmd::RecoverPr { .. },
                ..
            })
        ));
        assert!(
            Cli::try_parse_from([
                "magi",
                "task",
                "recover-pr",
                "t",
                "--pr",
                "url",
                "--head",
                "sha"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["magi", "task", "recover-pr", "t", "--pr", "url"]).is_err());
        assert!(Cli::try_parse_from(["magi", "task", "recover-pr", "t", "--head", "sha"]).is_err());
        assert!(
            Cli::try_parse_from([
                "magi",
                "task",
                "recover-pr",
                "t",
                "--retire-closed-run",
                "20261018-200357-abcd",
                "--cancelled-decision",
                "inquiry",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "magi",
                "task",
                "recover-pr",
                "t",
                "--retire-closed-run",
                "20261018-200357-abcd",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "magi",
                "task",
                "recover-pr",
                "t",
                "--retire-closed-run",
                "20261018-200357-abcd",
                "--cancelled-decision",
                "inquiry",
                "--pr",
                "url",
            ])
            .is_err()
        );
    }

    #[test]
    fn task_reopen_requires_reason_and_discard_is_explicit() {
        on_cli_stack(task_reopen_requires_reason_and_discard_is_explicit_case);
    }

    async fn task_reopen_requires_reason_and_discard_is_explicit_case() {
        assert!(Cli::try_parse_from(["magi", "task", "control", "reopen", "abcd"]).is_err());
        let parsed = Cli::try_parse_from([
            "magi",
            "task",
            "control",
            "reopen",
            "abcd",
            "--reason",
            "closed by mistake",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Task {
                command: TaskCmd::Control {
                    op: ControlCmd::Reopen { .. },
                    ..
                },
                ..
            })
        ));
        let parsed = Cli::try_parse_from([
            "magi",
            "task",
            "done",
            "abcd",
            "--discard",
            "--reason",
            "stop work",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Task {
                command: TaskCmd::Done {
                    discard: true,
                    reason: Some(_),
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn task_done_is_its_own_verb_and_not_release() {
        on_cli_stack(task_done_is_its_own_verb_and_not_release_case);
    }

    async fn task_done_is_its_own_verb_and_not_release_case() {
        // These two are one keystroke apart and do opposite things: `done`
        // finishes a task, `release` puts it back in line and pays for the
        // whole competition again. Wiring `done` to `release` by accident is
        // exactly how work already merged into `main` gets re-competed.
        let done = Cli::try_parse_from(["magi", "task", "done", "199c"]).unwrap();
        match done.command {
            Some(Command::Task {
                command: TaskCmd::Done { id, .. },
                ..
            }) => assert_eq!(id, "199c"),
            other => panic!("expected TaskCmd::Done, got {other:?}"),
        }

        let released = Cli::try_parse_from(["magi", "task", "release", "199c"]).unwrap();
        assert!(matches!(
            released.command,
            Some(Command::Task {
                command: TaskCmd::Release { .. },
                ..
            })
        ));

        // And the transitions they stand for really are opposite.
        let mut t = magi::queue::Task::new(
            "landed by hand".to_owned(),
            "do it".to_owned(),
            PathBuf::from("/repo"),
            magi::queue::Source::Human,
        );
        t.start("20260903-134458-ec12".to_owned());
        let home = tempfile::tempdir().unwrap();
        t.succeed(magi::queue::CompletionContext::new(
            magi::queue::CompletionActor::Cli,
            None,
            home.path(),
            &t,
        ));
        assert_eq!(t.status, magi::queue::TaskStatus::Done);
        assert!(!t.status.runnable(), "a finished task is not offered again");
        t.release();
        assert!(t.status.runnable(), "and release is the way back in");
    }

    #[test]
    fn task_add_solo_parses_and_defaults_to_false() {
        on_cli_stack(task_add_solo_parses_and_defaults_to_false_case);
    }

    async fn task_add_solo_parses_and_defaults_to_false_case() {
        let solo = Cli::try_parse_from(["magi", "task", "add", "--solo", "do it"]).unwrap();
        match solo.command {
            Some(Command::Task {
                command: TaskCmd::Add { solo, .. },
                ..
            }) => assert!(solo),
            other => panic!("expected TaskCmd::Add, got {other:?}"),
        }

        let plain = Cli::try_parse_from(["magi", "task", "add", "do it"]).unwrap();
        match plain.command {
            Some(Command::Task {
                command: TaskCmd::Add { solo, .. },
                ..
            }) => assert!(!solo, "omitting --solo must not turn it on"),
            other => panic!("expected TaskCmd::Add, got {other:?}"),
        }
    }

    #[test]
    fn task_add_and_edit_accept_a_repeatable_attach_flag() {
        on_cli_stack(task_add_and_edit_accept_a_repeatable_attach_flag_case);
    }

    async fn task_add_and_edit_accept_a_repeatable_attach_flag_case() {
        let cli = Cli::try_parse_from([
            "magi", "task", "add", "--attach", "a.png", "--attach", "b.png", "do it",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Task {
                command: TaskCmd::Add { attach, .. },
                ..
            }) => assert_eq!(attach, [PathBuf::from("a.png"), PathBuf::from("b.png")]),
            other => panic!("expected TaskCmd::Add, got {other:?}"),
        }
        let cli =
            Cli::try_parse_from(["magi", "task", "edit", "abc", "--attach", "a.png"]).unwrap();
        match cli.command {
            Some(Command::Task {
                command: TaskCmd::Edit { attach, .. },
                ..
            }) => assert_eq!(attach, [PathBuf::from("a.png")]),
            other => panic!("expected TaskCmd::Edit, got {other:?}"),
        }
    }

    #[test]
    fn task_implementers_cli_saves_only_the_existing_task() {
        on_cli_stack(task_implementers_cli_saves_only_the_existing_task_case);
    }

    async fn task_implementers_cli_saves_only_the_existing_task_case() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("explicit.toml"),
            "[[agents]]\nid = 'mock'\nkind = 'command'\ncommand = ['true']\n",
        )
        .unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut task = Task::new(
            "seats".into(),
            "keep this".into(),
            dir.path().to_path_buf(),
            magi::queue::Source::Human,
        );
        task.overrides = Some(magi::queue::RunOverrides {
            config: Some(dir.path().join("explicit.toml")),
            ..Default::default()
        });
        q.put(&mut task).unwrap();
        for count in [2, 1, 2] {
            task_cmd_on(
                TaskCmd::Implementers {
                    id: task.id.clone(),
                    count,
                },
                q.clone(),
            )
            .await
            .unwrap();
            let saved = q.get(&task.id).unwrap();
            assert_eq!(saved.implementers(), Some(usize::from(count)));
            assert_eq!(saved.created_at, task.created_at);
            assert_eq!(saved.instruction, task.instruction);
        }
        let claim = q.claim(&task.id).unwrap();
        assert!(
            task_cmd_on(
                TaskCmd::Implementers {
                    id: task.id.clone(),
                    count: 1
                },
                q.clone()
            )
            .await
            .is_err()
        );
        drop(claim);
        task.status = magi::queue::TaskStatus::Done;
        q.put(&mut task).unwrap();
        assert!(
            task_cmd_on(
                TaskCmd::Implementers {
                    id: task.id.clone(),
                    count: 1
                },
                q.clone()
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn task_implementers_cli_parses_and_rejects_overflow() {
        on_cli_stack(task_implementers_cli_parses_and_rejects_overflow_case);
    }

    async fn task_implementers_cli_parses_and_rejects_overflow_case() {
        match Cli::try_parse_from(["magi", "task", "implementers", "abcd", "1"])
            .unwrap()
            .command
        {
            Some(Command::Task {
                command: TaskCmd::Implementers { id, count },
                ..
            }) => {
                assert_eq!(id, "abcd");
                assert_eq!(count, 1);
            }
            other => panic!("unexpected command {other:?}"),
        }
        assert!(Cli::try_parse_from(["magi", "task", "implementers", "abcd", "256"]).is_err());
        assert!(Cli::try_parse_from(["magi", "task", "implementers", "abcd", "-1"]).is_err());
    }

    #[test]
    fn task_add_attach_copies_and_edit_attach_only_keeps_the_text() {
        on_cli_stack(task_add_attach_case);
    }

    async fn task_add_attach_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, "pixels").unwrap();
        task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["make".to_owned(), "it".to_owned(), "pretty".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: PathBuf::from("."),
                investigation: false,
                solo: true,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: vec![shot.clone()],
                force: false,
                json: false,
                implementers: None,
                build_cache: None,
            },
            q.clone(),
        )
        .await
        .expect("file a task with an attachment");
        std::fs::remove_file(&shot).unwrap();
        let filed = q.list().pop().unwrap();
        assert_eq!(filed.attachments, ["shot.png"]);
        assert!(q.attachment_paths(&filed)[0].is_file());

        let more = dir.path().join("more.png");
        std::fs::write(&more, "more").unwrap();
        task_cmd_on(
            TaskCmd::Edit {
                id: filed.id.clone(),
                instruction: Vec::new(),
                file: None,
                title: None,
                attach: vec![more],
            },
            q.clone(),
        )
        .await
        .expect("attach to an existing task");
        let after = q.get(&filed.id).unwrap();
        assert_eq!(after.attachments, ["shot.png", "more.png"]);
        assert_eq!(after.instruction, filed.instruction);
        assert_eq!(after.title, filed.title);
    }

    #[test]
    fn task_urgent_cli_updates_and_refuses_claimed_or_ineligible_tasks() {
        on_cli_stack(task_urgent_cli_updates_and_refuses_claimed_or_ineligible_tasks_case);
    }

    async fn task_urgent_cli_updates_and_refuses_claimed_or_ineligible_tasks_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut t = Task::new(
            "urgent CLI".into(),
            "keep this".into(),
            dir.path().into(),
            Source::Human,
        );
        t.attempts = 2;
        t.priority = 8;
        t.hold_reason = Some("wait".into());
        for status in [TaskStatus::Queued, TaskStatus::Held] {
            t.status = status;
            q.put(&mut t).unwrap();
            for clear in [false, false, true, true] {
                let mut args = vec!["magi", "task", "urgent", t.short()];
                if clear {
                    args.push("--clear");
                }
                let cli = Cli::try_parse_from(args).unwrap();
                let Some(Command::Task { command, .. }) = cli.command else {
                    panic!("task command")
                };
                task_cmd_on(command, q.clone()).await.unwrap();
                let saved = q.get(&t.id).unwrap();
                let mut before = serde_json::to_value(&t).unwrap();
                let mut after = serde_json::to_value(&saved).unwrap();
                before["urgent"] = (!clear).into();
                before.as_object_mut().unwrap().remove("updated_at");
                after.as_object_mut().unwrap().remove("updated_at");
                assert_eq!(after, before);
            }
        }
        t.status = TaskStatus::Queued;
        q.put(&mut t).unwrap();
        let claim = q.claim(&t.id).unwrap();
        let error = task_cmd_on(
            TaskCmd::Urgent {
                id: t.id.clone(),
                clear: false,
            },
            q.clone(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("claimed"));
        assert!(!q.get(&t.id).unwrap().urgent);
        drop(claim);
        for status in [
            TaskStatus::Running,
            TaskStatus::Done,
            TaskStatus::Failed,
            TaskStatus::Blocked,
            TaskStatus::Parked,
        ] {
            t.status = status;
            q.put(&mut t).unwrap();
            for clear in [false, true] {
                let error = task_cmd_on(
                    TaskCmd::Urgent {
                        id: t.id.clone(),
                        clear,
                    },
                    q.clone(),
                )
                .await
                .unwrap_err();
                assert!(error.to_string().contains(status.as_str()));
                assert!(!q.get(&t.id).unwrap().urgent);
            }
        }
    }

    #[test]
    fn task_add_urgent_parses_and_defaults_to_false() {
        on_cli_stack(task_add_urgent_parses_and_defaults_to_false_case);
    }

    async fn task_add_urgent_parses_and_defaults_to_false_case() {
        let urgent = Cli::try_parse_from(["magi", "task", "add", "--urgent", "do it"]).unwrap();
        match urgent.command {
            Some(Command::Task {
                command: TaskCmd::Add { urgent, .. },
                ..
            }) => assert!(urgent),
            other => panic!("expected TaskCmd::Add, got {other:?}"),
        }

        let plain = Cli::try_parse_from(["magi", "task", "add", "do it"]).unwrap();
        match plain.command {
            Some(Command::Task {
                command: TaskCmd::Add { urgent, .. },
                ..
            }) => assert!(!urgent, "omitting --urgent must not turn it on"),
            other => panic!("expected TaskCmd::Add, got {other:?}"),
        }
    }

    #[test]
    fn task_add_urgent_flag_is_what_sets_the_queued_tasks_urgent_field() {
        on_cli_stack(task_add_urgent_case);
    }

    async fn task_add_urgent_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));

        task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["do".to_owned(), "the".to_owned(), "thing".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: PathBuf::from("."),
                investigation: false,
                solo: false,
                hold: None,
                urgent: true,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                json: false,
                implementers: None,
                build_cache: None,
            },
            q.clone(),
        )
        .await
        .expect("file an urgent task");

        task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["do".to_owned(), "another".to_owned(), "thing".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: PathBuf::from("."),
                investigation: false,
                solo: false,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                json: false,
                implementers: None,
                build_cache: None,
            },
            q.clone(),
        )
        .await
        .expect("file a plain task");

        let mut tasks = q.list();
        tasks.sort_unstable_by(|a, b| a.title.cmp(&b.title));
        assert_eq!(tasks.len(), 2);
        let urgent = tasks.iter().find(|t| t.title == "do the thing").unwrap();
        let plain = tasks
            .iter()
            .find(|t| t.title == "do another thing")
            .unwrap();
        assert!(urgent.urgent, "--urgent must land on the queued task");
        assert!(!plain.urgent, "no --urgent must leave the task as false");
    }

    #[test]
    fn task_add_immediate_parses_coexists_with_urgent_and_defaults_to_false() {
        on_cli_stack(task_add_immediate_parses_coexists_with_urgent_and_defaults_to_false_case);
    }

    async fn task_add_immediate_parses_coexists_with_urgent_and_defaults_to_false_case() {
        let both = Cli::try_parse_from([
            "magi",
            "task",
            "add",
            "--immediate",
            "--urgent",
            "do it now",
        ])
        .unwrap();
        match both.command {
            Some(Command::Task {
                command: TaskCmd::Add {
                    immediate, urgent, ..
                },
                ..
            }) => {
                assert!(immediate);
                assert!(urgent);
            }
            other => panic!("expected TaskCmd::Add, got {other:?}"),
        }

        let plain = Cli::try_parse_from(["magi", "task", "add", "do it"]).unwrap();
        match plain.command {
            Some(Command::Task {
                command: TaskCmd::Add {
                    immediate, request, ..
                },
                ..
            }) => {
                assert!(!immediate, "omitting --immediate must not turn it on");
                assert!(request.is_none());
            }
            other => panic!("expected TaskCmd::Add, got {other:?}"),
        }

        let with_req = Cli::try_parse_from([
            "magi",
            "task",
            "add",
            "--immediate",
            "--request",
            "req-shun-339",
            "do it now",
        ])
        .unwrap();
        match with_req.command {
            Some(Command::Task {
                command: TaskCmd::Add {
                    immediate, request, ..
                },
                ..
            }) => {
                assert!(immediate);
                assert_eq!(request.as_deref(), Some("req-shun-339"));
            }
            other => panic!("expected TaskCmd::Add, got {other:?}"),
        }

        assert!(
            Cli::try_parse_from([
                "magi",
                "task",
                "add",
                "--request",
                "req-without-immediate",
                "do it",
            ])
            .is_err(),
            "--request must require --immediate"
        );
    }

    #[test]
    fn task_immediate_cli_updates_preserves_urgent_and_refuses_claimed_or_ineligible_tasks() {
        on_cli_stack(task_immediate_cli_case);
    }

    async fn task_immediate_cli_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut t = Task::new(
            "immediate CLI".into(),
            "keep this".into(),
            dir.path().into(),
            Source::Human,
        );
        t.attempts = 2;
        t.priority = 8;
        t.urgent = true;
        t.hold_reason = Some("wait".into());
        for status in [TaskStatus::Queued, TaskStatus::Held] {
            t.status = status;
            q.put(&mut t).unwrap();
            for clear in [false, false, true, true] {
                let mut args = vec!["magi", "task", "immediate", t.short()];
                if clear {
                    args.push("--clear");
                }
                let cli = Cli::try_parse_from(args).unwrap();
                let Some(Command::Task {
                    command: TaskCmd::Immediate { id, clear, .. },
                    ..
                }) = cli.command
                else {
                    panic!("task immediate command")
                };
                set_task_immediate(&q, &id, clear).unwrap();
                let saved = q.get(&t.id).unwrap();
                let mut before = serde_json::to_value(&t).unwrap();
                let mut after = serde_json::to_value(&saved).unwrap();
                before["immediate"] = (!clear).into();
                before.as_object_mut().unwrap().remove("updated_at");
                after.as_object_mut().unwrap().remove("updated_at");
                assert_eq!(after, before);
                assert!(saved.urgent, "toggling immediate must preserve urgent");
            }
        }
        t.status = TaskStatus::Queued;
        q.put(&mut t).unwrap();
        let claim = q.claim(&t.id).unwrap();
        let error = set_task_immediate(&q, &t.id, false).unwrap_err();
        assert!(error.to_string().contains("claimed"));
        assert!(!q.get(&t.id).unwrap().immediate);
        drop(claim);
        for status in [
            TaskStatus::Running,
            TaskStatus::Done,
            TaskStatus::Failed,
            TaskStatus::Blocked,
            TaskStatus::Parked,
        ] {
            t.status = status;
            q.put(&mut t).unwrap();
            for clear in [false, true] {
                let error = set_task_immediate(&q, &t.id, clear).unwrap_err();
                assert!(error.to_string().contains(status.as_str()));
                assert!(!q.get(&t.id).unwrap().immediate);
            }
        }
    }

    #[test]
    fn task_add_solo_flag_is_what_sets_the_queued_tasks_solo_field() {
        on_cli_stack(task_add_solo_case);
    }

    async fn task_add_solo_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));

        task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["do".to_owned(), "the".to_owned(), "thing".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: PathBuf::from("."),
                investigation: false,
                solo: true,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                build_cache: None,
                json: false,
                implementers: None,
            },
            q.clone(),
        )
        .await
        .expect("file a solo task");

        task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["do".to_owned(), "another".to_owned(), "thing".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: PathBuf::from("."),
                investigation: false,
                solo: false,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                build_cache: None,
                json: false,
                implementers: None,
            },
            q.clone(),
        )
        .await
        .expect("file a plain task");

        let mut tasks = q.list();
        tasks.sort_unstable_by(|a, b| a.title.cmp(&b.title));
        assert_eq!(tasks.len(), 2);
        let solo = tasks.iter().find(|t| t.title == "do the thing").unwrap();
        let plain = tasks
            .iter()
            .find(|t| t.title == "do another thing")
            .unwrap();
        assert!(solo.solo, "--solo must land on the queued task");
        assert!(!plain.solo, "no --solo must leave the task as false");
    }

    #[test]
    fn task_add_refuses_a_query_that_looks_like_a_command() {
        on_cli_stack(task_add_query_case);
    }

    async fn task_add_query_case() {
        // The two live incidents this guard exists for: a standing talk's
        // agent ran `magi task add --solo` with the operator's own
        // command-shaped words as the instruction, and each filed a full
        // competition for a sentence nobody meant to implement.
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));

        let err = task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["list".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: PathBuf::from("."),
                investigation: false,
                solo: false,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                json: false,
                implementers: None,
                build_cache: None,
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("names a magi subcommand"), "{err}");

        let err = task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["info".to_owned(), "20260912-114326-d3b8".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: PathBuf::from("."),
                investigation: false,
                solo: false,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                json: false,
                implementers: None,
                build_cache: None,
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("looks like the arguments to a magi query command"),
            "{err}"
        );

        assert!(q.list().is_empty(), "neither refusal may reach the queue");
    }

    #[test]
    fn task_add_from_a_file_is_never_second_guessed() {
        on_cli_stack(task_add_file_case);
    }

    async fn task_add_file_case() {
        // `--file` is a deliberate document, not a stray word someone typed
        // or piped - the guard's job is catching a query's argv arriving as
        // an instruction, not judging what an explicitly named file contains.
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let path = dir.path().join("task.md");
        std::fs::write(&path, "list\n").unwrap();

        task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec![],
                file: Some(path),
                issue: None,
                title: None,
                priority: 0,
                repo: PathBuf::from("."),
                investigation: false,
                solo: false,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                json: false,
                implementers: None,
                build_cache: None,
            },
            q.clone(),
        )
        .await
        .expect("a --file task is never second-guessed by this guard");
        assert_eq!(q.list().len(), 1);
    }

    /// A real git working tree, for the `resolve_repo` tests below.
    async fn scratch_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        magi::git::git(&repo, &["init", "-b", "main"])
            .await
            .unwrap();
        magi::git::git(&repo, &["config", "user.name", "test"])
            .await
            .unwrap();
        magi::git::git(&repo, &["config", "user.email", "test@example.com"])
            .await
            .unwrap();
        (dir, repo)
    }

    #[tokio::test]
    async fn resolve_repo_accepts_a_real_git_working_tree() {
        let (dir, repo) = scratch_repo().await;
        // Hits the `Ok(canonical)` branch, which never reads `cwd` at all -
        // any directory would do.
        let resolved = resolve_repo(&repo, dir.path(), None)
            .await
            .expect("a real repo resolves");
        assert_eq!(resolved, repo.canonicalize().unwrap());
    }

    #[tokio::test]
    async fn resolve_repo_rejects_a_path_that_does_not_exist() {
        let _guard = NoMachineConfig::set();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nowhere");
        // An empty fixture directory as `cwd`, so `Config::discover` finds no
        // `magi.toml` and `[repos] roots` stays empty - the name-resolution
        // fallback must then report the same "does not exist" it always has.
        let err = resolve_repo(&missing, dir.path(), None)
            .await
            .expect_err("a nonexistent path must not resolve");
        assert!(err.to_string().contains("does not exist"), "got: {err:#}");
    }

    #[tokio::test]
    async fn resolve_repo_rejects_a_directory_that_is_not_a_git_working_tree() {
        let dir = tempfile::tempdir().unwrap();
        // Hits the `Ok(canonical)` / `toplevel` branch, not the name-resolution
        // fallback, so `cwd` is unused here too.
        let err = resolve_repo(dir.path(), dir.path(), None)
            .await
            .expect_err("a plain directory is not a git working tree");
        assert!(
            err.to_string().contains("not a git working tree"),
            "got: {err:#}"
        );
    }

    #[tokio::test]
    async fn resolve_repo_rejects_a_windows_extended_path_missing_a_backslash() {
        let _guard = NoMachineConfig::set();
        // The extended-path prefix is `\\?\` (two leading backslashes). A
        // caller that loses one in transit produces `\?\`, which is not a
        // path anything exists at - exactly the mangled form that made it
        // into the queue unchecked before this validation existed.
        let dir = tempfile::tempdir().unwrap();
        let broken = PathBuf::from("\\?\\C:\\this-drive-and-path-do-not-exist-magi-7524");
        let err = resolve_repo(&broken, dir.path(), None)
            .await
            .expect_err("a malformed extended-path prefix must not resolve");
        assert!(err.to_string().contains("does not exist"), "got: {err:#}");
    }

    #[tokio::test]
    async fn resolve_repo_accepts_a_well_formed_windows_extended_path() {
        let (dir, repo) = scratch_repo().await;
        // `canonicalize` already returns the `\\?\`-prefixed form on
        // Windows, so round-tripping it back through `resolve_repo` is
        // exactly the "correct extended path" case that must keep working.
        // Hits the `Ok(canonical)` branch, so `cwd` is unused.
        let canonical = repo.canonicalize().unwrap();
        let resolved = resolve_repo(&canonical, dir.path(), None)
            .await
            .expect("a well-formed extended path resolves");
        assert_eq!(resolved, canonical);
    }

    /// Builds `<root>/<host>/<owner>/<repo>` with a `.git` directory -
    /// exactly what [`repos::scan`] looks for, and cheap enough that these
    /// tests do not need a real `git init` the way [`scratch_repo`] does.
    fn ghq_checkout(root: &Path, host: &str, owner: &str, repo: &str) -> PathBuf {
        let dir = root.join(host).join(owner).join(repo);
        std::fs::create_dir_all(dir.join(".git")).expect("create checkout");
        dir
    }

    /// A fixture `cwd` whose own `magi.toml` declares `[repos] roots`, so
    /// `Config::discover(cwd, None)` (what `resolve_repo`'s fallback actually
    /// calls) resolves `[repos] roots` from a file this test controls.
    fn cwd_with_repos_roots(roots: &[PathBuf]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let quoted: Vec<String> = roots.iter().map(|r| format!("'{}'", r.display())).collect();
        std::fs::write(
            dir.path().join("magi.toml"),
            format!("[repos]\nroots = [{}]\n", quoted.join(", ")),
        )
        .expect("write fixture magi.toml");
        dir
    }

    /// Serializes every [`NoMachineConfig`] guard against every other one:
    /// `cargo test`'s default runner gives each test its own thread, so two
    /// guards live at once unless something stops them, and `MAGI_CONFIG_DIR`
    /// is process-wide state no `&mut` can protect. Without this, one guard's
    /// `Drop` can restore the variable to `None` while a second guard's own
    /// `Config::discover` call is still in flight, letting *that* call fall
    /// through to the real machine config the second guard exists to hide.
    static NO_MACHINE_CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Forces `Config::discover` to see no machine config layer for the life
    /// of the guard, restoring whatever `MAGI_CONFIG_DIR` held before (even
    /// on panic) once it drops.
    ///
    /// `Config::machine_layer`'s own `#[cfg(test)]` escape hatch only applies
    /// when *config.rs itself* is compiled for testing - `cargo test --bin
    /// magi` links `magi::config` as an ordinary (non-test) dependency of the
    /// binary, so without this, `resolve_repo`'s `Config::discover` call
    /// reads whichever `<config_dir>/magi/config.toml` genuinely exists on
    /// the machine running the test. On an operator's own box that file can
    /// declare real `[repos] roots`, whose checkouts can coincidentally share
    /// a name with this fixture's ("yukimemi/magi" is this very repository) -
    /// exactly the false ambiguity that first made these tests flaky here.
    struct NoMachineConfig {
        previous: Option<String>,
        // Held until `Drop` runs below - see `NO_MACHINE_CONFIG_LOCK`'s own
        // doc for why one guard's lifetime must never overlap another's.
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl NoMachineConfig {
        fn set() -> Self {
            Self::set_dir("")
        }

        /// As [`NoMachineConfig::set`], but the machine layer is the one
        /// under `dir` (`<dir>/magi/config.toml`).
        fn set_dir(dir: &str) -> Self {
            let lock = NO_MACHINE_CONFIG_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::env::var(Config::CONFIG_DIR_ENV).ok();
            // SAFETY: `NO_MACHINE_CONFIG_LOCK` guarantees this is the only
            // guard alive right now, and nothing outside this guard touches
            // `MAGI_CONFIG_DIR` - the same reasoning `web::tests::
            // recheck_never_spawns_when_checking_is_off_or_killed_by_env`
            // relies on for its own, differently-named env var.
            unsafe { std::env::set_var(Config::CONFIG_DIR_ENV, dir) };
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for NoMachineConfig {
        fn drop(&mut self) {
            // SAFETY: see `set` above - `_lock` is still held here and only
            // releases once this whole `drop` returns.
            unsafe {
                match &self.previous {
                    Some(v) => std::env::set_var(Config::CONFIG_DIR_ENV, v),
                    None => std::env::remove_var(Config::CONFIG_DIR_ENV),
                }
            }
        }
    }

    #[tokio::test]
    async fn resolve_repo_resolves_a_short_name_through_config_discover() {
        let _guard = NoMachineConfig::set();
        let roots = tempfile::tempdir().unwrap();
        let checkout = ghq_checkout(roots.path(), "github.com", "yukimemi", "magi");
        let cwd = cwd_with_repos_roots(&[roots.path().to_owned()]);

        // Not a path that exists anywhere, so this only resolves if the
        // fallback actually ran `Config::discover(cwd, None)` and found the
        // fixture's `[repos] roots` - the full path the completion criteria
        // asks a test to demonstrate, not just the pure name-matching helper.
        let resolved = resolve_repo(Path::new("yukimemi/magi"), cwd.path(), None)
            .await
            .expect("a unique short name resolves without a full path");
        assert_eq!(resolved, checkout.canonicalize().unwrap());
    }

    #[tokio::test]
    async fn resolve_repo_refuses_an_ambiguous_short_name_through_config_discover() {
        let _guard = NoMachineConfig::set();
        let roots = tempfile::tempdir().unwrap();
        ghq_checkout(roots.path(), "github.com", "yukimemi", "magi");
        ghq_checkout(roots.path(), "github.com", "someone-else", "magi");
        let cwd = cwd_with_repos_roots(&[roots.path().to_owned()]);

        let err = resolve_repo(Path::new("magi"), cwd.path(), None)
            .await
            .expect_err("an ambiguous short name must not pick one silently");
        assert!(err.to_string().contains("matches 2 checkouts"), "{err:#}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_repo_auto_clone_is_explicit_local_first_and_once() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let machine = tmp.path().join("config");
        std::fs::create_dir_all(machine.join("magi")).unwrap();
        let _machine = NoMachineConfig::set_dir(machine.to_str().unwrap());
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(&gh, "#!/bin/sh\necho view >> \"$0.log\"\nprintf '%s' '{\"nameWithOwner\":\"sample/project\"}'\n" ).unwrap();
        let clone = bin.join("clone");
        std::fs::write(&clone, "#!/bin/sh\necho clone >> \"$0.log\"\n[ \"$3\" = 'literal argument' ] || exit 8\ngit init -q \"$2\"\n").unwrap();
        for path in [&gh, &clone] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cfg = magi::config::Repos {
            roots: vec![tmp.path().join("root with spaces")],
            auto_clone: true,
            clone_command: Some(vec![
                clone.display().to_string(),
                "{repo}".into(),
                "{dest}".into(),
                "literal argument".into(),
            ]),
            ..Default::default()
        };
        let save = |cfg: &magi::config::Repos| {
            std::fs::write(
                machine.join("magi/config.toml"),
                format!("[repos]\n{}", toml::to_string(cfg).unwrap()),
            )
            .unwrap();
        };
        save(&cfg);
        for name in [
            "project",
            "bad!/project",
            "sample/../project",
            "sample/..",
            "-sample/project",
        ] {
            assert!(
                resolve_repo_with_gh(
                    Path::new(name),
                    tmp.path(),
                    None,
                    true,
                    gh.to_str().unwrap()
                )
                .await
                .is_err(),
                "{name}"
            );
        }
        assert!(
            resolve_repo_with_clone(Path::new("sample/project"), tmp.path(), None, false)
                .await
                .is_err()
        );
        cfg.auto_clone = false;
        save(&cfg);
        let err = resolve_repo_with_gh(
            Path::new("sample/project"),
            tmp.path(),
            None,
            true,
            gh.to_str().unwrap(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no checkout named"));
        assert!(!gh.with_extension("log").exists());
        cfg.auto_clone = true;
        save(&cfg);
        let (first, concurrent) = tokio::join!(
            resolve_repo_with_gh(
                Path::new("sample/project"),
                tmp.path(),
                None,
                true,
                gh.to_str().unwrap()
            ),
            resolve_repo_with_gh(
                Path::new("sample/project"),
                tmp.path(),
                None,
                true,
                gh.to_str().unwrap()
            )
        );
        let first = first.unwrap();
        assert_eq!(concurrent.unwrap(), first);
        assert_eq!(
            first,
            cfg.roots[0]
                .join("github.com/sample/project")
                .canonicalize()
                .unwrap()
        );
        assert_eq!(
            resolve_repo_with_gh(
                Path::new("sample/project"),
                tmp.path(),
                None,
                true,
                gh.to_str().unwrap()
            )
            .await
            .unwrap(),
            first
        );
        assert_eq!(
            std::fs::read_to_string(gh.with_extension("log")).unwrap(),
            "view\n"
        );
        assert_eq!(
            std::fs::read_to_string(clone.with_extension("log")).unwrap(),
            "clone\n"
        );
        // An ambiguous owner/repo match is never repaired by acquiring another checkout.
        std::fs::create_dir_all(cfg.roots[0].join("other.host/sample/project/.git")).unwrap();
        let err = resolve_repo_with_gh(
            Path::new("sample/project"),
            tmp.path(),
            None,
            true,
            gh.to_str().unwrap(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("matches 2 checkouts"));
        assert_eq!(
            std::fs::read_to_string(gh.with_extension("log")).unwrap(),
            "view\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_repo_hides_running_and_failed_acquisitions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let machine = tmp.path().join("config");
        std::fs::create_dir_all(machine.join("magi")).unwrap();
        let _machine = NoMachineConfig::set_dir(machine.to_str().unwrap());
        let gh = tmp.path().join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\necho view >> \"$0.log\"\necho '{\"nameWithOwner\":\"sample/project\"}'\n",
        )
        .unwrap();
        let clone = tmp.path().join("clone");
        std::fs::write(
            &clone,
            r#"#!/bin/sh
git init -q "$1" || exit 7
touch "$0.ready"
tries=0
while [ ! -f "$0.release" ]; do
    tries=$((tries + 1))
    [ "$tries" -lt 1000 ] || exit 8
    sleep 0.01
done
[ ! -f "$0.fail" ] || exit 9
"#,
        )
        .unwrap();
        for path in [&gh, &clone] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cfg = magi::config::Repos {
            roots: vec![tmp.path().join("root")],
            auto_clone: true,
            clone_command: Some(vec![clone.display().to_string(), "{dest}".into()]),
            ..Default::default()
        };
        let save = |cfg: &magi::config::Repos| {
            std::fs::write(
                machine.join("magi/config.toml"),
                format!("[repos]\n{}", toml::to_string(cfg).unwrap()),
            )
            .unwrap();
        };
        save(&cfg);
        let dest = cfg.roots[0].join("github.com/sample/project");
        let resolve = || {
            resolve_repo_with_gh(
                Path::new("sample/project"),
                tmp.path(),
                None,
                true,
                gh.to_str().unwrap(),
            )
        };
        let observer = async {
            let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !clone.with_extension("ready").exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await;
            let hidden = repos::scan(&cfg.roots).is_empty();
            let direct = resolve_repo(&dest, tmp.path(), None).await;
            let competing =
                tokio::time::timeout(std::time::Duration::from_millis(100), resolve()).await;
            // Release the child before asserting, so failures cannot strand it.
            std::fs::write(clone.with_extension("release"), "").unwrap();
            (ready, hidden, direct, competing)
        };
        let (first, (ready, hidden, direct, competing)) = tokio::join!(resolve(), observer);
        first.unwrap();
        ready.unwrap();
        assert!(hidden, "an in-progress checkout must not be listed");
        assert!(
            direct
                .unwrap_err()
                .to_string()
                .contains("incomplete acquisition")
        );
        assert!(
            competing.is_err(),
            "a second acquisition must wait for completion"
        );
        assert_eq!(resolve().await.unwrap(), dest.canonicalize().unwrap());
        assert_eq!(
            std::fs::read_to_string(gh.with_extension("log")).unwrap(),
            "view\n"
        );

        cfg.roots = vec![tmp.path().join("failed")];
        save(&cfg);
        std::fs::write(clone.with_extension("fail"), "").unwrap();
        assert!(resolve().await.unwrap_err().to_string().contains("failed"));
        assert!(repos::scan(&cfg.roots).is_empty());
        let err = resolve().await.unwrap_err();
        assert!(err.to_string().contains("already exists"));
        let failed_dest = cfg.roots[0].join("github.com/sample/project");
        assert!(
            resolve_repo(&failed_dest, tmp.path(), None)
                .await
                .unwrap_err()
                .to_string()
                .contains("incomplete acquisition")
        );
        cfg.auto_clone = false;
        save(&cfg);
        assert!(resolve().await.is_err());
        assert_eq!(
            std::fs::read_to_string(gh.with_extension("log")).unwrap(),
            "view\nview\n"
        );
    }

    #[test]
    fn resolve_repo_by_name_resolves_a_unique_owner_repo_name() {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = ghq_checkout(tmp.path(), "github.com", "yukimemi", "magi");

        let resolved = resolve_repo_by_name(Path::new("yukimemi/magi"), &[tmp.path().to_owned()])
            .expect("a unique owner/repo name resolves");
        assert_eq!(resolved, checkout.canonicalize().unwrap());
    }

    #[test]
    fn resolve_repo_by_name_resolves_a_unique_bare_repo_name() {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = ghq_checkout(tmp.path(), "github.com", "yukimemi", "magi");

        let resolved = resolve_repo_by_name(Path::new("magi"), &[tmp.path().to_owned()])
            .expect("a unique bare repo name resolves");
        assert_eq!(resolved, checkout.canonicalize().unwrap());
    }

    #[test]
    fn resolve_repo_by_name_refuses_a_bare_name_shared_by_two_owners() {
        let tmp = tempfile::tempdir().unwrap();
        ghq_checkout(tmp.path(), "github.com", "yukimemi", "magi");
        ghq_checkout(tmp.path(), "github.com", "someone-else", "magi");

        let err = resolve_repo_by_name(Path::new("magi"), &[tmp.path().to_owned()])
            .expect_err("an ambiguous name must not pick one silently");
        assert!(err.to_string().contains("matches 2 checkouts"), "{err:#}");

        // The full owner/repo name for either checkout is unambiguous.
        resolve_repo_by_name(Path::new("yukimemi/magi"), &[tmp.path().to_owned()])
            .expect("the qualified name still resolves");
    }

    #[test]
    fn resolve_repo_by_name_reports_does_not_exist_when_nothing_matches() {
        let err = resolve_repo_by_name(Path::new("no-such-repo"), &[])
            .expect_err("no roots and no match must fail");
        assert!(err.to_string().contains("does not exist"), "{err:#}");
    }

    /// A minimal recorded run against `repo`, for the `resolve_stats_repo`
    /// fallback tests below - only the field the fallback reads matters.
    fn run_against(repo: &str) -> RunState {
        RunState::new(
            PathBuf::from(repo),
            "main".to_owned(),
            "abcdef".to_owned(),
            "task".to_owned(),
            Config::default(),
        )
    }

    #[tokio::test]
    async fn resolve_stats_repo_falls_back_to_a_name_match_in_run_history() {
        let _guard = NoMachineConfig::set();
        let dir = tempfile::tempdir().unwrap();
        let states = vec![run_against("/checkouts/yukimemi/magi")];

        // `--repo magi` does not exist on disk and no `[repos] roots` are
        // configured, so `resolve_repo` itself fails; the fallback then
        // matches the bare name against the one repo recorded in history.
        let resolved = resolve_stats_repo(Path::new("magi"), dir.path(), &states)
            .await
            .expect("a unique name match in run history resolves");
        assert_eq!(resolved, PathBuf::from("/checkouts/yukimemi/magi"));
    }

    #[tokio::test]
    async fn resolve_stats_repo_refuses_an_ambiguous_name_match() {
        let _guard = NoMachineConfig::set();
        let dir = tempfile::tempdir().unwrap();
        let states = vec![
            run_against("/checkouts/yukimemi/magi"),
            run_against("/checkouts/someone-else/magi"),
        ];

        let err = resolve_stats_repo(Path::new("magi"), dir.path(), &states)
            .await
            .expect_err("an ambiguous name match must not pick one silently");
        assert!(
            err.to_string().contains("matches 2 repositories"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn resolve_stats_repo_reports_the_original_error_when_nothing_matches() {
        let _guard = NoMachineConfig::set();
        let dir = tempfile::tempdir().unwrap();
        let states = vec![run_against("/checkouts/yukimemi/magi")];

        let err = resolve_stats_repo(Path::new("no-such-repo"), dir.path(), &states)
            .await
            .expect_err("no match in history and no checkout must fail");
        assert!(err.to_string().contains("does not exist"), "{err:#}");
    }

    #[test]
    fn task_add_rejects_a_broken_repo_without_queuing_anything() {
        on_cli_stack(task_add_broken_repo_case);
    }

    async fn task_add_broken_repo_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let missing = dir.path().join("nowhere");

        let err = task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["do".to_owned(), "it".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: missing,
                investigation: false,
                solo: false,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                json: false,
                implementers: None,
                build_cache: None,
            },
            q.clone(),
        )
        .await
        .expect_err("a broken --repo must fail rather than queue a task");
        assert!(err.to_string().contains("does not exist"), "got: {err:#}");
        assert!(q.list().is_empty(), "no task must be left in the queue");
    }

    #[test]
    fn task_add_accepts_a_real_repo_and_queues_the_task() {
        on_cli_stack(task_add_real_repo_case);
    }

    async fn task_add_real_repo_case() {
        let (_repo_dir, repo) = scratch_repo().await;
        let queue_dir = tempfile::tempdir().unwrap();
        let q = Queue::at(queue_dir.path().join("queue"));

        task_cmd_on(
            TaskCmd::Add {
                standing: StandingArgs::default(),
                sources: Default::default(),
                instruction: vec!["do".to_owned(), "it".to_owned()],
                file: None,
                issue: None,
                title: None,
                priority: 0,
                repo: repo.clone(),
                investigation: false,
                solo: false,
                hold: None,
                urgent: false,
                immediate: false,
                request: None,
                attach: Vec::new(),
                force: false,
                json: false,
                implementers: None,
                build_cache: None,
            },
            q.clone(),
        )
        .await
        .expect("a real repo must still queue the task as before");

        let tasks = q.list();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].repo, repo.canonicalize().unwrap());
    }

    #[test]
    fn task_add_refuses_a_duplicate_until_forced() {
        on_cli_stack(task_add_duplicate_case);
    }

    // Construct and poll CLI futures with the same stack budget as main.
    fn on_cli_stack<F: Future<Output = ()>>(test: impl FnOnce() -> F + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(STACK_SIZE)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(test())
            })
            .unwrap()
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    async fn task_add_duplicate_case() {
        // The judge is an agent: a machine-layer agent that answers
        // "duplicate" stands in for it, so the refusal is the judge's.
        let cfg_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cfg_dir.path().join("magi")).unwrap();
        std::fs::write(
            cfg_dir.path().join("magi").join("config.toml"),
            r#"[[agents]]
id = "mock"
kind = "command"
command = ['sh', '-c', 'cat >/dev/null; printf "%s" "{\"duplicate\":true,\"reason\":\"same branch\"}"']
"#,
        )
        .unwrap();
        let _guard = NoMachineConfig::set_dir(cfg_dir.path().to_str().unwrap());
        let (_repo_dir, repo) = scratch_repo().await;
        // Config is read from `origin/main`, so the repo needs one.
        let origin = tempfile::tempdir().unwrap();
        magi::git::git(origin.path(), &["init", "--bare", "-b", "main"])
            .await
            .unwrap();
        let url = origin.path().to_str().unwrap();
        for args in [
            vec!["remote", "add", "origin", url],
            vec!["commit", "--allow-empty", "-m", "init"],
            vec!["push", "origin", "main"],
            vec!["fetch", "origin"],
        ] {
            magi::git::git(&repo, &args).await.unwrap();
        }
        let queue_dir = tempfile::tempdir().unwrap();
        let q = Queue::at(queue_dir.path().join("queue"));
        let mut owner = Task::new(
            "owner".to_owned(),
            "review it".to_owned(),
            repo.canonicalize().unwrap(),
            queue::Source::Human,
        );
        owner.review_branch = Some("magi/ab12/A".to_owned());
        q.put(&mut owner).unwrap();
        let add = |force| TaskCmd::Add {
            standing: StandingArgs::default(),
            sources: Default::default(),
            instruction: vec!["land".to_owned(), "magi/ab12/A".to_owned()],
            file: None,
            issue: None,
            title: None,
            priority: 0,
            repo: repo.clone(),
            investigation: false,
            solo: false,
            hold: None,
            urgent: false,
            immediate: false,
            request: None,
            attach: Vec::new(),
            force,
            json: false,
            implementers: None,
            build_cache: None,
        };

        let err = task_cmd_on(add(false), q.clone())
            .await
            .expect_err("a duplicate must be refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("magi/ab12/A") && msg.contains("--force"),
            "got: {msg}"
        );
        assert_eq!(q.list().len(), 1, "a refusal files nothing");

        task_cmd_on(add(true), q.clone())
            .await
            .expect("--force files it");
        assert_eq!(q.list().len(), 2);
    }

    #[test]
    fn task_hold_parses_a_trailing_reason_and_an_absent_one() {
        on_cli_stack(task_hold_parses_a_trailing_reason_and_an_absent_one_case);
    }

    async fn task_hold_parses_a_trailing_reason_and_an_absent_one_case() {
        let with_reason =
            Cli::try_parse_from(["magi", "task", "hold", "199c", "waiting", "on", "3ed9"]).unwrap();
        match with_reason.command {
            Some(Command::Task {
                command: TaskCmd::Hold { id, reason },
                ..
            }) => {
                assert_eq!(id, "199c");
                assert_eq!(reason, vec!["waiting", "on", "3ed9"]);
            }
            other => panic!("expected TaskCmd::Hold, got {other:?}"),
        }

        let bare = Cli::try_parse_from(["magi", "task", "hold", "199c"]).unwrap();
        match bare.command {
            Some(Command::Task {
                command: TaskCmd::Hold { id, reason },
                ..
            }) => {
                assert_eq!(id, "199c");
                assert!(reason.is_empty(), "a bare hold gives no reason");
            }
            other => panic!("expected TaskCmd::Hold, got {other:?}"),
        }
    }

    #[test]
    fn task_triage_parses_bare_and_with_an_explicit_config() {
        on_cli_stack(task_triage_parses_bare_and_with_an_explicit_config_case);
    }

    async fn task_triage_parses_bare_and_with_an_explicit_config_case() {
        let bare = Cli::try_parse_from(["magi", "task", "triage"]).unwrap();
        match bare.command {
            Some(Command::Task {
                command: TaskCmd::Triage { config },
                ..
            }) => assert!(config.is_none()),
            other => panic!("expected TaskCmd::Triage, got {other:?}"),
        }

        let with_config =
            Cli::try_parse_from(["magi", "task", "triage", "--config", "custom.toml"]).unwrap();
        match with_config.command {
            Some(Command::Task {
                command: TaskCmd::Triage { config },
                ..
            }) => assert_eq!(config, Some(PathBuf::from("custom.toml"))),
            other => panic!("expected TaskCmd::Triage, got {other:?}"),
        }
    }

    #[test]
    fn task_priority_parses_negative_values() {
        on_cli_stack(task_priority_parses_negative_values_case);
    }

    async fn task_priority_parses_negative_values_case() {
        let parsed = Cli::try_parse_from(["magi", "task", "priority", "199c", "-3"]).unwrap();
        match parsed.command {
            Some(Command::Task {
                command: TaskCmd::Priority { id, priority },
                ..
            }) => {
                assert_eq!(id, "199c");
                assert_eq!(priority, -3);
            }
            other => panic!("expected TaskCmd::Priority, got {other:?}"),
        }
    }

    #[test]
    fn task_hold_cli_records_a_reason_that_show_can_read_and_release_clears_it() {
        on_cli_stack(task_hold_cli_records_a_reason_that_show_can_read_and_release_clears_it_case);
    }

    async fn task_hold_cli_records_a_reason_that_show_can_read_and_release_clears_it_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut t = magi::queue::Task::new(
            "needs a decision".to_owned(),
            "do it".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Human,
        );
        q.put(&mut t).unwrap();

        task_cmd_on(
            TaskCmd::Hold {
                id: t.id.clone(),
                reason: vec!["waiting".to_owned(), "on".to_owned(), "3ed9".to_owned()],
            },
            q.clone(),
        )
        .await
        .expect("hold with a reason");
        let held = q.get(&t.id).unwrap();
        assert_eq!(held.status, magi::queue::TaskStatus::Held);
        assert_eq!(held.hold_reason.as_deref(), Some("waiting on 3ed9"));

        task_cmd_on(TaskCmd::Release { id: t.id.clone() }, q.clone())
            .await
            .expect("release");
        let released = q.get(&t.id).unwrap();
        assert_eq!(released.status, magi::queue::TaskStatus::Queued);
        assert!(
            released.hold_reason.is_none(),
            "release must clear the reason"
        );
    }

    #[test]
    fn ordinary_task_commands_do_not_require_a_global_home() {
        const CHILD: &str = "MAGI_TEST_QUEUE_WITHOUT_HOME";
        if std::env::var_os(CHILD).is_some() {
            on_cli_stack(ordinary_task_commands_do_not_require_a_global_home_case);
            return;
        }
        // A fresh test process has no OnceLock home from unrelated tests, and
        // removing launcher context prevents the host environment masking this.
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .quiet()
            .args([
                "--exact",
                "tests::ordinary_task_commands_do_not_require_a_global_home",
                "--nocapture",
            ])
            .env(CHILD, "1")
            // Binary tests link config as a non-test library; do not read the
            // operator's machine layer or inherit a parent's config fixture.
            .env(Config::CONFIG_DIR_ENV, "")
            .env_remove("MAGI_HOME")
            .env_remove("MAGI_RUN")
            .env_remove("MAGI_NODE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    async fn ordinary_task_commands_do_not_require_a_global_home_case() {
        let tmp = tempfile::tempdir().unwrap();
        let q = Queue::at(tmp.path().join("queue"));
        let mut task = Task::new(
            "work".into(),
            "work".into(),
            tmp.path().into(),
            Source::Human,
        );
        q.put(&mut task).unwrap();
        for command in [
            TaskCmd::Hold {
                id: task.id.clone(),
                reason: vec!["Wait".into()],
            },
            TaskCmd::Priority {
                id: task.id.clone(),
                priority: 5,
            },
            TaskCmd::Implementers {
                id: task.id.clone(),
                count: 1,
            },
            TaskCmd::Release {
                id: task.id.clone(),
            },
            TaskCmd::List {
                all: true,
                json: false,
            },
        ] {
            task_cmd_on(command, q.clone()).await.unwrap();
        }
    }

    #[test]
    fn task_priority_cli_changes_order_and_refuses_a_running_task() {
        on_cli_stack(task_priority_cli_changes_order_and_refuses_a_running_task_case);
    }

    async fn task_priority_cli_changes_order_and_refuses_a_running_task_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut older = magi::queue::Task::new(
            "filed first".to_owned(),
            "x".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Human,
        );
        older.id = "20260101-000001-aaaa".to_owned();
        let mut newer = magi::queue::Task::new(
            "filed second".to_owned(),
            "x".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Human,
        );
        newer.id = "20260101-000002-bbbb".to_owned();
        q.put(&mut older).unwrap();
        q.put(&mut newer).unwrap();

        // Raising the *older* task is the meaningful case: with equal
        // priority the newer one already leads, so this only proves
        // something if the older one displaces it.
        task_cmd_on(
            TaskCmd::Priority {
                id: older.id.clone(),
                priority: 10,
            },
            q.clone(),
        )
        .await
        .expect("raise priority");
        assert_eq!(q.next_runnable().unwrap().id, older.id);
        // `magi task list` prints `q.list()` directly - the raised priority
        // has to be visible there immediately, not only in what the loop
        // would claim next.
        assert_eq!(
            q.list()[0].id,
            older.id,
            "the list magi task list prints must lead with the raised task"
        );

        // A running task's priority is refused, not silently accepted.
        let mut running = magi::queue::Task::new(
            "in flight".to_owned(),
            "x".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Human,
        );
        running.start("20260902-140502-bbbb".to_owned());
        q.put(&mut running).unwrap();
        let err = task_cmd_on(
            TaskCmd::Priority {
                id: running.id.clone(),
                priority: 5,
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("running"), "{err}");
    }

    #[test]
    fn task_interrupt_cli_marks_a_queued_task_and_refuses_a_running_one() {
        on_cli_stack(task_interrupt_cli_marks_a_queued_task_and_refuses_a_running_one_case);
    }

    async fn task_interrupt_cli_marks_a_queued_task_and_refuses_a_running_one_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut t = magi::queue::Task::new(
            "urgent fix".to_owned(),
            "x".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Human,
        );
        q.put(&mut t).unwrap();

        task_cmd_on(
            TaskCmd::Interrupt {
                id: t.id.clone(),
                clear: false,
            },
            q.clone(),
        )
        .await
        .expect("mark to interrupt");
        assert!(q.get(&t.id).unwrap().interrupt);

        task_cmd_on(
            TaskCmd::Interrupt {
                id: t.id.clone(),
                clear: true,
            },
            q.clone(),
        )
        .await
        .expect("clear the mark");
        assert!(!q.get(&t.id).unwrap().interrupt);

        let mut running = magi::queue::Task::new(
            "in flight".to_owned(),
            "x".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Human,
        );
        running.start("20260902-140502-bbbb".to_owned());
        q.put(&mut running).unwrap();
        let err = task_cmd_on(
            TaskCmd::Interrupt {
                id: running.id.clone(),
                clear: false,
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("running"), "{err}");
    }

    #[test]
    fn task_edit_cli_replaces_text_but_keeps_identity_and_is_refused_once_running() {
        on_cli_stack(
            task_edit_cli_replaces_text_but_keeps_identity_and_is_refused_once_running_case,
        );
    }

    async fn task_edit_cli_replaces_text_but_keeps_identity_and_is_refused_once_running_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut t = magi::queue::Task::new(
            "old title".to_owned(),
            "old instruction".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Agent {
                run: "20260101-000000-beef".to_owned(),
                node: "implement".to_owned(),
            },
        );
        let id = t.id.clone();
        let created_at = t.created_at;
        t.runs.push("20260101-000000-beef".to_owned());
        q.put(&mut t).unwrap();

        task_cmd_on(
            TaskCmd::Edit {
                id: id.clone(),
                instruction: vec!["new".to_owned(), "instruction".to_owned()],
                file: None,
                title: Some("new title".to_owned()),
                attach: Vec::new(),
            },
            q.clone(),
        )
        .await
        .expect("edit a queued task");
        let edited = q.get(&id).unwrap();
        assert_eq!(edited.title, "new title");
        assert_eq!(edited.instruction, "new instruction");
        assert_eq!(edited.id, id);
        assert_eq!(edited.created_at, created_at);
        assert_eq!(
            edited.source,
            magi::queue::Source::Agent {
                run: "20260101-000000-beef".to_owned(),
                node: "implement".to_owned(),
            },
            "editing must not turn agent attribution into human"
        );
        assert_eq!(edited.runs, ["20260101-000000-beef"]);

        let mut running = q.get(&id).unwrap();
        running.start("20260902-140502-bbbb".to_owned());
        q.put(&mut running).unwrap();
        let err = task_cmd_on(
            TaskCmd::Edit {
                id: id.clone(),
                instruction: vec!["nope".to_owned()],
                file: None,
                title: None,
                attach: Vec::new(),
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("running"), "{err}");
    }

    #[test]
    fn task_edit_refuses_a_query_that_looks_like_a_command() {
        on_cli_stack(task_edit_refuses_a_query_that_looks_like_a_command_case);
    }

    async fn task_edit_refuses_a_query_that_looks_like_a_command_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut t = magi::queue::Task::new(
            "old title".to_owned(),
            "old instruction".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Human,
        );
        let id = t.id.clone();
        q.put(&mut t).unwrap();

        let err = task_cmd_on(
            TaskCmd::Edit {
                id: id.clone(),
                instruction: vec!["list".to_owned()],
                file: None,
                title: None,
                attach: Vec::new(),
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("names a magi subcommand"), "{err}");
        assert!(
            err.contains(&format!("magi task edit {id} -- list")),
            "the escape hatch must name this task's own id: {err}"
        );
        assert_eq!(
            q.get(&id).unwrap().instruction,
            "old instruction",
            "a refused edit must not touch the stored task"
        );
    }

    #[test]
    fn subcommand_words_do_not_depend_on_the_callers_stack() {
        // The clap tree needs ~2 MiB in a debug build; a caller this small
        // (or any test thread already some frames deep) must still get it.
        let found = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| build_subcommand_words().contains("task"))
            .unwrap()
            .join()
            .unwrap();
        assert!(found);
    }

    #[test]
    fn task_command_future_fits_the_default_thread_stack() {
        // A caller can retain several command futures (as the claimed-task
        // test below does). Admission of a stopped run must not inflate each
        // queue operation until their combined frames overflow a 2 MiB stack.
        let command = task_cmd_on(
            TaskCmd::Hold {
                id: "fixture".into(),
                reason: Vec::new(),
            },
            Queue::at(PathBuf::from("unused-queue")),
        );
        let bytes = std::mem::size_of_val(&command);
        assert!(bytes < 1024, "task command future occupies {bytes} bytes");
        // Boxing at the dispatcher still constructs its argument on the stack.
        // The reconciliation entry must defer its large proof frame too.
        let reconciliation =
            magi::retention::reconcile::run(Path::new("unused-home"), "task", "run", None);
        let bytes = std::mem::size_of_val(&reconciliation);
        assert!(bytes < 1024, "reconciliation entry occupies {bytes} bytes");
        let queue = Queue::at(PathBuf::from("unused-queue"));
        let reassignment = magi::task_reassign::reassign(
            &queue,
            Path::new("unused-home"),
            Path::new("unused-repo"),
            "task",
            Path::new("destination"),
            "test",
        );
        let bytes = std::mem::size_of_val(&reassignment);
        assert!(bytes < 1024, "reassignment entry occupies {bytes} bytes");
        let repair_reconciliation = magi::repair_budget::reconcile::apply(
            &queue,
            Path::new("unused-home"),
            magi::repair_budget::reconcile::Request {
                task: "task".into(),
                run: "run".into(),
                head: "head".into(),
                expect_pass: 0,
                receipt: "receipt".into(),
                question: "question".into(),
                answer_at: jiff::Timestamp::now(),
                request: "request".into(),
                reason: "reason".into(),
            },
        );
        let bytes = std::mem::size_of_val(&repair_reconciliation);
        assert!(
            bytes < 1024,
            "repair reconciliation entry occupies {bytes} bytes"
        );
    }

    #[test]
    fn task_priority_edit_hold_and_release_refuse_a_claimed_task() {
        on_cli_stack(task_priority_edit_hold_and_release_refuse_a_claimed_task_case);
    }

    async fn task_priority_edit_hold_and_release_refuse_a_claimed_task_case() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::at(dir.path().join("queue"));
        let mut t = magi::queue::Task::new(
            "busy".to_owned(),
            "x".to_owned(),
            PathBuf::from("."),
            magi::queue::Source::Human,
        );
        t.priority = 4;
        t.runs.push("20260902-140502-history".to_owned());
        q.put(&mut t).unwrap();
        let claim = q.claim(&t.id).expect("stand in for a running daemon");

        let priority_err = task_cmd_on(
            TaskCmd::Priority {
                id: t.id.clone(),
                priority: 9,
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(priority_err.contains("claimed"), "{priority_err}");

        let edit_err = task_cmd_on(
            TaskCmd::Edit {
                id: t.id.clone(),
                instruction: vec!["nope".to_owned()],
                file: None,
                title: None,
                attach: Vec::new(),
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(edit_err.contains("claimed"), "{edit_err}");

        let hold_err = task_cmd_on(
            TaskCmd::Hold {
                id: t.id.clone(),
                reason: vec!["do not change".to_owned()],
            },
            q.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(hold_err.contains("claimed"), "{hold_err}");
        let unchanged = q.get(&t.id).unwrap();
        assert_eq!(unchanged.status, TaskStatus::Queued);
        assert_eq!(unchanged.hold_reason, None);
        assert_eq!(unchanged.hold_source, None);
        assert_eq!(unchanged.runs, ["20260902-140502-history"]);
        assert_eq!(unchanged.priority, 4);

        drop(claim);
        task_cmd_on(
            TaskCmd::Hold {
                id: t.id.clone(),
                reason: vec!["operator pause".to_owned()],
            },
            q.clone(),
        )
        .await
        .expect("hold succeeds after the claim is released");
        let held = q.get(&t.id).unwrap();
        assert_eq!(held.status, TaskStatus::Held);
        assert_eq!(held.hold_reason.as_deref(), Some("operator pause"));
        assert_eq!(held.hold_source, Some(magi::queue::HoldSource::Manual));
        assert_eq!(held.runs, ["20260902-140502-history"]);
        assert_eq!(held.priority, 4);

        let claim = q.claim(&t.id).expect("stand in for a running daemon");
        let release_err = task_cmd_on(TaskCmd::Release { id: t.id.clone() }, q.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(release_err.contains("claimed"), "{release_err}");
        let unchanged = q.get(&t.id).unwrap();
        assert_eq!(unchanged.status, TaskStatus::Held);
        assert_eq!(unchanged.hold_reason.as_deref(), Some("operator pause"));
        assert_eq!(unchanged.hold_source, Some(magi::queue::HoldSource::Manual));
        assert_eq!(unchanged.runs, ["20260902-140502-history"]);
        assert_eq!(unchanged.priority, 4);

        drop(claim);
        task_cmd_on(TaskCmd::Release { id: t.id.clone() }, q.clone())
            .await
            .expect("release succeeds after the claim is released");
        let released = q.get(&t.id).unwrap();
        assert_eq!(released.status, TaskStatus::Queued);
        assert_eq!(released.hold_reason, None);
        assert_eq!(released.hold_source, None);
        assert_eq!(released.runs, ["20260902-140502-history"]);
        assert_eq!(released.priority, 4);
    }

    #[test]
    fn run_rm_cli_argument_parsing() {
        on_cli_stack(run_rm_cli_argument_parsing_case);
    }

    async fn run_rm_cli_argument_parsing_case() {
        // 1. magi run rm <id> succeeds and parses id
        let parsed = Cli::try_parse_from(["magi", "run", "rm", "20260902-140501-a1b2"]).unwrap();
        match parsed.command {
            Some(Command::Run {
                command: Some(RunCmd::Rm { id, .. }),
                ..
            }) => {
                assert_eq!(id, vec!["20260902-140501-a1b2"]);
            }
            other => panic!("expected RunCmd::Rm, got {other:?}"),
        }

        // 2. magi run rm without id fails
        let err = Cli::try_parse_from(["magi", "run", "rm"]).unwrap_err();
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "omitting id from magi run rm must fail clap parsing: {err}"
        );

        // 3. magi run <instruction> still parses instruction normally
        let parsed_normal = Cli::try_parse_from(["magi", "run", "fix", "a", "bug"]).unwrap();
        match parsed_normal.command {
            Some(Command::Run {
                command: None,
                instruction,
                ..
            }) => {
                assert_eq!(instruction, vec!["fix", "a", "bug"]);
            }
            other => panic!("expected normal Command::Run, got {other:?}"),
        }

        // 4. an instruction that merely starts with "rm" must still parse —
        // clap only recognises the literal token "rm" as the subcommand, it
        // cannot know in advance that this is prose, not a run id.
        let parsed_prose =
            Cli::try_parse_from(["magi", "run", "rm", "this", "is", "a", "task"]).unwrap();
        match parsed_prose.command {
            Some(Command::Run {
                command: Some(RunCmd::Rm { id, .. }),
                ..
            }) => {
                assert_eq!(id, vec!["this", "is", "a", "task"]);
            }
            other => panic!("expected RunCmd::Rm carrying the prose, got {other:?}"),
        }

        // 5. a flag placed after rm-led prose must still parse and carry its
        // value, not just avoid erroring: clap only declares --candidates on
        // Run itself, so it has to be declared on RunCmd::Rm too.
        let parsed_flag_after = Cli::try_parse_from([
            "magi",
            "run",
            "rm",
            "the",
            "dead",
            "code",
            "--candidates",
            "3",
        ])
        .unwrap();
        match parsed_flag_after.command {
            Some(Command::Run {
                command: Some(RunCmd::Rm { id, opts }),
                ..
            }) => {
                assert_eq!(id, vec!["the", "dead", "code"]);
                assert_eq!(opts.implementers, Some(3));
            }
            other => panic!("expected RunCmd::Rm carrying --candidates, got {other:?}"),
        }

        // 6. a flag before "rm" must still reach the instruction path even
        // though a different flag also appears after the prose — the two
        // sides are parsed into separate RunOpts and must be merged rather
        // than one clobbering the other.
        let parsed_flag_both_sides = Cli::try_parse_from([
            "magi",
            "run",
            "--candidates",
            "3",
            "rm",
            "the",
            "dead",
            "code",
            "--seed",
            "7",
        ])
        .unwrap();
        match parsed_flag_both_sides.command {
            Some(Command::Run {
                command: Some(RunCmd::Rm { id, opts: rm_opts }),
                opts,
                ..
            }) => {
                assert_eq!(id, vec!["the", "dead", "code"]);
                assert_eq!(opts.implementers, Some(3));
                assert_eq!(rm_opts.seed, Some(7));
                let merged = rm_opts.merge(opts).unwrap();
                assert_eq!(merged.implementers, Some(3));
                assert_eq!(merged.seed, Some(7));
            }
            other => panic!("expected RunCmd::Rm with flags on both sides, got {other:?}"),
        }
    }

    #[test]
    fn implementers_flag_and_its_old_spellings_parse_to_one_value() {
        on_cli_stack(implementers_flag_and_its_old_spellings_parse_to_one_value_case);
    }

    async fn implementers_flag_and_its_old_spellings_parse_to_one_value_case() {
        use clap::CommandFactory;
        for flag in ["-c", "--candidates", "--implementers"] {
            let cli = Cli::try_parse_from(["magi", "run", flag, "4", "do the thing"]).unwrap();
            match cli.command {
                Some(Command::Run { opts, .. }) => assert_eq!(opts.implementers, Some(4), "{flag}"),
                other => panic!("expected Run, got {other:?}"),
            }
            let cli = Cli::try_parse_from(["magi", "run", "rm", "the", "code", flag, "2"]).unwrap();
            match cli.command {
                Some(Command::Run {
                    command: Some(RunCmd::Rm { opts, .. }),
                    ..
                }) => assert_eq!(opts.implementers, Some(2), "{flag}"),
                other => panic!("expected Run rm, got {other:?}"),
            }
        }
        for flag in ["--candidates", "--implementers"] {
            let cli = Cli::try_parse_from(["magi", "review", "br", flag, "2"]).unwrap();
            match cli.command {
                Some(Command::Review { implementers, .. }) => assert_eq!(implementers, Some(2)),
                other => panic!("expected Review, got {other:?}"),
            }
            let cli =
                Cli::try_parse_from(["magi", "task", "add", flag, "2", "some", "text"]).unwrap();
            match cli.command {
                Some(Command::Task {
                    command:
                        TaskCmd::Add {
                            implementers,
                            instruction,
                            ..
                        },
                    ..
                }) => {
                    assert_eq!(implementers, Some(2));
                    assert_eq!(instruction, vec!["some", "text"]);
                }
                other => panic!("expected task add, got {other:?}"),
            }
        }
        let mut cmd = on_command_tree_stack(Cli::command);
        let run = cmd.find_subcommand_mut("run").unwrap();
        let help = run.render_long_help().to_string();
        assert!(help.contains("--implementers"), "{help}");
        assert!(!help.contains("--candidates --"), "{help}");
    }

    #[test]
    fn command_fix_cli_argument_parsing() {
        on_cli_stack(command_fix_cli_argument_parsing_case);
    }

    async fn command_fix_cli_argument_parsing_case() {
        // A top-level command, not nested under `RunCmd`: `magi run fix ...`
        // would collide with the extremely common task instruction "fix ..."
        // (see test 3 in `run_rm_cli_argument_parsing`, which pins that
        // exact instruction still parsing as prose), so this lives beside
        // `Command::Review`/`Command::Fold` instead.
        let parsed = Cli::try_parse_from([
            "magi",
            "fix",
            "20260922-061620-a238",
            "-f",
            "R1-1-1",
            "--finding",
            "R1-2-3",
            "--reason",
            "worth fixing before release",
            "--allow-stale",
        ])
        .unwrap();
        match parsed.command {
            Some(Command::Fix {
                run,
                finding,
                reason,
                allow_stale,
            }) => {
                assert_eq!(run, "20260922-061620-a238");
                assert_eq!(finding, vec!["R1-1-1", "R1-2-3"]);
                assert_eq!(reason, "worth fixing before release");
                assert!(allow_stale);
            }
            other => panic!("expected Command::Fix, got {other:?}"),
        }

        // --finding and --reason are both required; --allow-stale defaults
        // to false and is never required.
        let err = Cli::try_parse_from(["magi", "fix", "some-run", "--reason", "why"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        let err = Cli::try_parse_from(["magi", "fix", "some-run", "-f", "R1-1-1"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        let parsed_no_stale =
            Cli::try_parse_from(["magi", "fix", "some-run", "-f", "R1-1-1", "--reason", "why"])
                .unwrap();
        match parsed_no_stale.command {
            Some(Command::Fix { allow_stale, .. }) => assert!(!allow_stale),
            other => panic!("expected Command::Fix, got {other:?}"),
        }
    }

    #[test]
    fn run_rm_cmd_guards_and_removes() {
        on_cli_stack(run_rm_cmd_guards_and_removes_case);
    }

    async fn run_rm_cmd_guards_and_removes_case() {
        let dir = tempfile::tempdir().unwrap();
        // `set_home` rather than setting `MAGI_HOME`: this binary runs its
        // tests as threads in one process, and an environment variable written
        // from a test is read by every other thread - including the ones that
        // already resolved the operator's real data directory. The pin is the
        // mechanism `run::home` documents for exactly this.
        magi::run::set_home(dir.path().to_path_buf());
        let runs = dir.path().join("runs");
        std::fs::create_dir_all(&runs).unwrap();

        // 1. Running run fails to delete
        let run_running = "20260901-000000-rung";
        let dir_rung = runs.join(run_running);
        std::fs::create_dir_all(&dir_rung).unwrap();
        let mut s_rung = RunState::new(
            PathBuf::from("/repo"),
            "main".to_owned(),
            "abc".to_owned(),
            "inst".to_owned(),
            Config::default(),
        );
        s_rung.id = run_running.to_owned();
        s_rung.status = RunStatus::Prep;
        std::fs::write(
            dir_rung.join("run.json"),
            serde_json::to_string(&s_rung).unwrap(),
        )
        .unwrap();

        // A heartbeat naming this run is what makes it refusable: an
        // unfinished run with no live daemon behind it is a leftover from a
        // killed process, and deleting those is the point of the command.
        let mut beat = magi::daemon::Status::new();
        beat.current = vec![magi::daemon::Current {
            worker: None,
            task: "20260901-000000-task".to_owned(),
            run: run_running.to_owned(),
        }];
        beat.updated_at = jiff::Timestamp::now();
        magi::daemon::write_status_to(&dir.path().join("daemon.json"), &beat).unwrap();

        let err = run_rm_cmd(run_running).unwrap_err().to_string();
        assert!(err.contains("live daemon"), "{err}");
        assert!(dir_rung.exists(), "a run in flight must be kept");

        // 2. Unfolded run fails to delete and suggests magi fold
        let run_unfolded = "20260901-000000-unfd";
        let dir_unfd = runs.join(run_unfolded);
        std::fs::create_dir_all(&dir_unfd).unwrap();
        let mut s_unfd = RunState::new(
            PathBuf::from("/repo"),
            "main".to_owned(),
            "abc".to_owned(),
            "inst".to_owned(),
            Config::default(),
        );
        s_unfd.id = run_unfolded.to_owned();
        s_unfd.status = RunStatus::Merged;
        s_unfd.candidates.push(magi::run::Candidate {
            index: 0,
            label: 'A',
            agent: "a".to_owned(),
            branch: "b".to_owned(),
            worktree: PathBuf::from("/w"),
            summary: String::new(),
            stat: String::new(),
            files: 1,
            commits: 1,
            empty: false,
            failed: None,
            verified_noop: None,
            duration_ms: 0,
            folded: false,
        });
        std::fs::write(
            dir_unfd.join("run.json"),
            serde_json::to_string(&s_unfd).unwrap(),
        )
        .unwrap();

        let err = run_rm_cmd(run_unfolded).unwrap_err().to_string();
        assert!(err.contains("magi fold"), "{err}");
        assert!(dir_unfd.exists(), "unfolded run must be kept");

        // 3. Finished and folded run succeeds
        s_unfd.candidates[0].folded = true;
        std::fs::write(
            dir_unfd.join("run.json"),
            serde_json::to_string(&s_unfd).unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(dir_unfd.join("artifacts")).unwrap();
        std::fs::write(dir_unfd.join("artifacts").join("diff.patch"), "patch").unwrap();

        assert!(
            run_rm_cmd("unfd").is_ok(),
            "prefix/suffix resolution succeeds"
        );
        assert!(!dir_unfd.exists(), "run directory is removed");
    }

    #[test]
    fn render_show_displays_liveness_evidence_without_mutating_run_or_worker_store() {
        magi::report::set_color(false);
        let home = tempfile::tempdir().unwrap();
        let mut s = RunState::new(
            PathBuf::from("/repo"),
            "main".into(),
            "base".into(),
            "inspect liveness".into(),
            Config::default(),
        );
        s.driver_claimed = Some(false);
        s.save_under(home.path()).unwrap();

        let lock_path = home.path().join("runs").join(&s.id).join("driver.lock");
        let workers_dir = home.path().join("workers");
        assert!(!lock_path.exists());
        assert!(!workers_dir.exists());

        let dead_text = render_show(home.path(), &s);
        assert!(dead_text.contains("liveness dead —"), "{dead_text}");
        assert!(dead_text.contains("never claimed"), "{dead_text}");
        assert!(dead_text.contains("[observed "), "{dead_text}");
        assert!(!lock_path.exists(), "magi show must not create driver.lock");
        assert!(
            !workers_dir.exists(),
            "magi show must not create workers directory"
        );

        // Unknown state (no driver_pid and no driver_claimed marker)
        s.driver_claimed = None;
        s.save_under(home.path()).unwrap();
        let unknown_text = render_show(home.path(), &s);
        assert!(
            unknown_text.contains("liveness unknown —"),
            "{unknown_text}"
        );
        assert!(unknown_text.contains("no driver_pid"), "{unknown_text}");

        // Live state (daemon heartbeat claim)
        let mut beat = magi::daemon::Status::new();
        beat.current.push(magi::daemon::Current {
            worker: None,
            task: "20261125-000000-0708".to_owned(),
            run: s.id.clone(),
        });
        magi::daemon::write_status_to(&home.path().join("daemon.json"), &beat).unwrap();
        let live_text = render_show(home.path(), &s);
        assert!(live_text.contains("liveness live —"), "{live_text}");
        assert!(live_text.contains("daemon heartbeat claim"), "{live_text}");
        assert!(!lock_path.exists());
    }
}
