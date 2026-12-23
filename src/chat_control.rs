//! Direct task and run control for the standing chat: `magi task control ...`,
//! and a chat seat's `magi answer --reply` / `--reply-other`.
//!
//! A chat agent carries out the owner's requests by command, with no question
//! or offered choice in between: resume a run, hold or release a task, retry a
//! task with a changed instruction, rerun the failed checks of a pull request,
//! abandon a dead run, and record the owner's choice for a decision the
//! machinery waits on (a merge included). The owner's request in the chat is
//! the authority: no quote, fixed phrase or "only tasks this chat filed" scope
//! applies, including to direct PR merges. Every command goes
//! through the transitions the rest of magi already uses ([`crate::resume`],
//! [`Task::hold_manual`], [`Task::release_operator`], [`Task::edit`],
//! [`crate::daemon::rerun_checks_once`], [`crate::driver::abandon_proven_dead`],
//! [`crate::ask::Question::answer`]); this module only checks *who is asking*
//! and that the target is consistent. A chat seat's answers go through the
//! same bridge ([`Operation::Answer`], [`Operation::ReplyOther`]) because a
//! read-only turn's sandbox may refuse magi's stores; the launcher records
//! them with exactly the terminal's functions.
//!
//! - **Authorization.** `MAGI_NODE=chat` and `MAGI_RUN` equal to the exact id
//!   of an open conversation ([`authorize`]).
//! - **Targets.** Any task (full or unambiguous-prefix id) and any recorded
//!   run (full run id). Ids are checked against the queue, and a task is
//!   re-read under its claim, never trusted from a lookup made before it.
//! - **Resume starts nothing here.** It pins the owning task to the run and
//!   queues it; the loop's ordinary start logic resumes it under the graph's
//!   execution lease, so a second driver cannot appear.
//! - **Abandon needs a proven-dead driver.** Liveness is judged by the shared
//!   judge under the owner lock; an unknown or live driver is refused.
//! - **A merge waits for the owner.** It is recorded only when the owner asks
//!   for it; the land driver then merges the saved head with
//!   `--match-head-commit`.
//! - **Direct PR merging is head-bound, not phrase-bound.** The chat reads the
//!   head from the forge and merges on the owner's plain request. Pending land
//!   approvals retain their existing decision path.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use crate::queue::{Queue, Task, TaskStatus};
use crate::talk::{Talk, Talks};

#[cfg(any(unix, windows))]
pub(crate) mod bridge;

pub(crate) mod standing;

/// Only these operations cross the standing turn's inherited capability.
/// No shell commands or calling conversation identities are input.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "operation", deny_unknown_fields)]
pub enum Operation {
    /// Request a recovery effect using machine-layer standing authorization.
    Standing {
        /// Task in the current automatic report.
        task: String,
        /// Evidence the chat checked, and why it justifies this action.
        evidence: String,
        /// Existing typed command; the launcher admits only the recovery allowlist.
        command: Box<Operation>,
    },
    /// Persist owner-authorized follow-through through a turn capability.
    Goal {
        /// Typed lifecycle transition; completion is observer-only.
        command: crate::chat_goal::Command,
    },
    /// Reassign an idle task to a different repository without migrating runs.
    Reassign {
        /// Task id or unambiguous prefix.
        task: String,
        /// Repository path, owner/repo, or unique short name.
        repo: std::path::PathBuf,
    },
    /// Authorize bounded repair through the same transaction as the terminal.
    GrantRepair {
        /// Head-bound operator request.
        request: crate::repair_budget::Request,
    },
    /// Reconcile an existing unimported repair receipt; never adds budget.
    ReconcileRepairGrant {
        /// Exact owner-authorized recovery identity.
        request: crate::repair_budget::reconcile::Request,
    },
    /// Reconcile a task-local uncertain effect against its durable end condition.
    ReconcileDecision {
        /// Stable inquiry id.
        inquiry: String,
    },
    /// Bind a command to its durable inquiry; acceptance is not resolution.
    ForDecision {
        /// Stable inquiry id.
        inquiry: String,
        /// Existing typed task/run command.
        command: Box<Operation>,
    },
    /// Explicitly confirm no effect remains, including accepted legacy choices.
    SettleDecision {
        /// Stable inquiry id.
        inquiry: String,
        /// Owner's reason for settlement.
        reason: String,
        /// Replacement active inquiry in the same task/chat.
        replacement: Option<String>,
    },
    /// Close unanswered decisions for finished or missing tasks across chats.
    SettleStaleDecisions {
        /// Owner's reason for closing the old decisions.
        reason: String,
    },
    /// File a new task through the launcher, including from read-only chats.
    Add {
        /// Validated filing inputs, without task state or a caller-selected id.
        filing: Box<Filing>,
    },
    /// File a new immediate task through the authenticated bridge on an
    /// explicit owner chat turn, bound by a durable per-request receipt.
    AddImmediate {
        /// Durable idempotency key; reuse only for identical arguments in this turn.
        request: String,
        /// Validated filing inputs; only this path enables `Task::immediate`.
        filing: Box<Filing>,
        /// Skip launcher duplicate screening only when explicitly forced.
        #[serde(default)]
        force: bool,
    },
    /// Enable or clear `immediate` on one existing queued or held task through
    /// the authenticated bridge on an explicit owner chat turn.
    SetImmediate {
        /// Durable idempotency key; reuse only for identical arguments in this turn.
        request: String,
        /// Task id or unambiguous prefix/suffix.
        task: String,
        /// Disable instead of enable.
        #[serde(default)]
        clear: bool,
    },
    /// Mark a task complete using the terminal's transition.
    Done {
        /// Task id or unambiguous prefix.
        task: String,
        /// Optional explanation retained with the completion event.
        #[serde(default)]
        reason: Option<String>,
        /// Nonblank findings required to complete an investigation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        /// Close unfinished work without deleting its runs or branches.
        #[serde(default)]
        discard: bool,
    },
    /// Restore mistakenly closed unfinished work to an operator hold.
    Reopen {
        /// Task id or unambiguous prefix.
        task: String,
        /// Required explanation for recovery.
        reason: String,
    },
    /// Change a task's queue priority.
    Priority {
        /// Task id or unambiguous prefix.
        task: String,
        /// New priority.
        priority: i32,
    },
    /// Merge a PR the owner asked for, once per request.
    MergePr {
        /// Exact owner/repository name.
        repo: String,
        /// Pull request number.
        number: u64,
        /// Full head SHA the chat just read from the forge.
        head: String,
        /// Idempotency key minted by the chat agent.
        request: String,
    },
    /// Adopt the task's revised instruction into its retained run and open PR,
    /// then queue one bounded repair and fresh review of that same PR.
    AdoptInstruction {
        /// Exact retained run ID.
        run: String,
        /// Full 40-character HEAD SHA verified on the retained worktree, public branch and open PR.
        head: String,
        /// Durable idempotency key; reuse only for identical arguments.
        request: String,
    },
    /// Retire the old closed unmerged PR after a settled repair, selecting a new implementer.
    RetireClosedPr {
        /// Exact task ID or unambiguous reference.
        task: String,
        /// Full retained run ID.
        run: String,
        /// Exact closed PR URL.
        pr: String,
        /// Full public head.
        head: String,
        /// Settled repair inquiry.
        inquiry: String,
        /// Explicit implementer.
        agent: String,
    },
    /// 既存 run の再開を queue に登録する。
    Resume {
        /// 完全な run ID。
        run: String,
    },
    /// Queue a Git-only pass over the retained winner.
    SyncBaseOnly {
        /// Exact retained run ID.
        run: String,
    },
    /// task を手動保留する。
    Hold {
        /// task ID または一意な接頭辞。
        task: String,
        /// 保留理由。
        reason: String,
    },
    /// task を保留から解放する。
    Release {
        /// task ID または一意な接頭辞。
        task: String,
    },
    /// 指示を変更して再試行する。
    Retry {
        /// task ID または一意な接頭辞。
        task: String,
        /// 新しいタイトル、省略時は指示から生成する。
        title: Option<String>,
        /// 新しい指示全文。
        instruction: String,
    },
    /// PR の失敗した workflow を再実行する。
    RerunChecks {
        /// 完全な run ID。
        run: String,
        /// 冪等性を保証するリクエスト ID。
        request: String,
        /// 観測した PR head。
        head: String,
        /// 再実行対象の workflow run ID。
        workflows: Vec<String>,
    },
    /// タスクチャットで所有者の判断を記録する（マージを含む）。
    Decide {
        /// 質問 ID（完全または一意な接頭辞）。
        question: String,
        /// 記録された選択肢のラベル。
        choice: String,
        /// 「use my text」で公開する置換タイトルそのもの。
        #[serde(default)]
        title: Option<String>,
    },
    /// `magi answer --reply`: the owner's answer to a question, as an ordinary
    /// answer ([`crate::ask::record_answer`]).
    Answer {
        /// Full question id, resolved by the CLI.
        question: String,
        /// An offered choice (label or alias), or the free-text answer.
        reply: String,
        /// The literal replacement title for the posting gate's `use my text`.
        #[serde(default)]
        title: Option<String>,
    },
    /// `magi answer --reply-other`: the owner's decision outside the offered
    /// choices, saved as a note that ends the consultation
    /// ([`crate::consult::reply_other`]).
    ReplyOther {
        /// Full question id, resolved by the CLI.
        question: String,
        /// The owner's outcome.
        text: String,
    },
    /// 保存された計画を作成、または適用する。
    ReconcileRetention {
        /// 対象タスク ID。
        task: String,
        /// 保護する実装の完全な run ID。
        authority: String,
        /// 適用する保存済み計画 ID（省略時は計画のみ）。
        apply: Option<String>,
    },
    /// 生存が否定された run を破棄する。
    Abandon {
        /// 完全な run ID。
        run: String,
    },
}

/// Inputs prepared by `magi task add` before saving a fresh queue record.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filing {
    /// Task title.
    pub title: String,
    /// Complete task instruction.
    pub instruction: String,
    /// Validated absolute repository path.
    pub repo: std::path::PathBuf,
    /// Explicitly file a result-only investigation (exempt from landing audit).
    #[serde(default)]
    pub investigation: bool,
    /// Filing provenance prepared by the CLI.
    pub source: crate::queue::Source,
    /// Imported issue, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<crate::queue::IssueRef>,
    /// Resolved implementation imports.
    pub sources: crate::refs::Sources,
    /// Optional initial hold reason.
    pub hold: Option<String>,
    /// Queue priority.
    pub priority: i32,
    /// Use one implementer.
    pub solo: bool,
    /// Prioritize execution.
    pub urgent: bool,
    /// Optional implementer count.
    pub implementers: Option<usize>,
    /// Optional Cargo build output policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_cache: Option<crate::config::BuildCache>,
    /// Absolute attachment paths to copy into the queue.
    pub attach: Vec<std::path::PathBuf>,
}

/// Whether this process inherited a launcher control channel.
/// Provenance-only CLI calls without a channel retain their ordinary local route.
pub fn has_channel() -> bool {
    #[cfg(any(unix, windows))]
    {
        #[cfg(unix)]
        let socket = std::env::var_os("MAGI_CHAT_CONTROL_SOCKET").is_some();
        #[cfg(windows)]
        let socket = false;
        std::env::var_os(bridge::CHANNEL_ENV).is_some() || socket
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// The CLI sends only a typed operation when it inherited a turn capability.
/// Outside a launched turn the existing, authorized local route remains usable.
pub async fn dispatch(
    queue: &Queue,
    home: &Path,
    talks: &Talks,
    talk: &str,
    operation: Operation,
) -> Result<String> {
    if matches!(
        &operation,
        Operation::Reassign { .. }
            | Operation::SettleStaleDecisions { .. }
            | Operation::AdoptInstruction { .. }
            | Operation::RetireClosedPr { .. }
            | Operation::SyncBaseOnly { .. }
            | Operation::Goal { .. }
            | Operation::Standing { .. }
            | Operation::AddImmediate { .. }
            | Operation::SetImmediate { .. }
    ) {
        #[cfg(unix)]
        {
            return bridge::request(&operation).context("this operation requires the authenticated chat control channel; repair the launcher/backend transport; reopening the conversation does not repair descriptor propagation");
        }
        #[cfg(windows)]
        {
            return bridge::request(&operation).await.context("this operation requires the authenticated chat control channel; repair the launcher/backend transport; reopening the conversation does not repair descriptor propagation");
        }
        #[cfg(not(any(unix, windows)))]
        {
            bail!("authenticated chat control channel is unavailable on this platform");
        }
    }
    if standing_turn() {
        #[cfg(unix)]
        return bridge::request(&operation)
            .context("automatic recovery requires the authenticated chat control channel");
        #[cfg(windows)]
        return bridge::request(&operation)
            .await
            .context("automatic recovery requires the authenticated chat control channel");
        #[cfg(not(any(unix, windows)))]
        bail!("authenticated chat control channel is unavailable on this platform");
    }
    #[cfg(unix)]
    if std::env::var_os(bridge::CHANNEL_ENV).is_some()
        || std::env::var_os("MAGI_CHAT_CONTROL_SOCKET").is_some()
    {
        // The launcher sets this flag for writable seats, including effective
        // unsandboxed chat turns. execute() still enforces talk authorization.
        match bridge::request(&operation) {
            Err(error)
                if error.is::<bridge::Unavailable>()
                    && std::env::var("MAGI_ALLOW_WRITE").as_deref() == Ok("1") => {}
            result => return result,
        }
    }
    #[cfg(windows)]
    if std::env::var_os(bridge::CHANNEL_ENV).is_some() {
        return bridge::request(&operation).await;
    }
    Box::pin(execute(queue, home, talks, talk, operation)).await
}

/// The transport supplies a launcher authority snapshot, never the CLI frame.
pub(crate) async fn execute_authenticated(
    queue: &Queue,
    home: &Path,
    talks: &Talks,
    talk: &str,
    source: crate::chat_goal::Source,
    operation: Operation,
) -> Result<String> {
    if let crate::chat_goal::Source::Standing(scope) = source {
        return Box::pin(standing::execute(
            queue, home, talks, talk, &scope, operation,
        ))
        .await;
    }
    crate::chat_goal::with_source(
        source,
        Box::pin(execute(queue, home, talks, talk, operation)),
    )
    .await
}

/// Whether the launcher restricted this CLI to read-only inspection and typed controls.
/// The environment marker can only restrict the CLI; it cannot grant bridge authority.
pub fn standing_turn() -> bool {
    std::env::var_os(standing::ENV).is_some()
}

async fn execute(
    queue: &Queue,
    home: &Path,
    talks: &Talks,
    talk: &str,
    operation: Operation,
) -> Result<String> {
    authorize(talks, talk, crate::queue::CHAT_NODE)?;
    crate::chat_goal::fence(talks, talk, &crate::chat_goal::current_source())?;
    admit_goal_operation(queue, home, talks, talk, &operation)?;
    Ok(match operation {
        Operation::Standing { .. } => bail!(
            "standing authorization is disabled or this turn is not an eligible automatic report"
        ),
        Operation::Goal { command } => {
            crate::chat_goal::apply(
                queue,
                home,
                talks,
                talk,
                &crate::chat_goal::current_source(),
                command,
            )
            .await?
        }
        Operation::Reassign { task, repo } => {
            let cwd = &talks.get(talk)?.repo;
            let task = crate::task_reassign::reassign(
                queue,
                home,
                cwd,
                &task,
                &repo,
                &format!("chat:{talk}"),
            )
            .await?;
            let mut message = describe(&task, "reassigned");
            for note in crate::task_reassign::advisory_notes(&task, home) {
                message.push_str(&format!("\n  {note}"));
            }
            message
        }
        Operation::ReconcileDecision { inquiry } => {
            reconcile_task_decision(queue, home, talk, &inquiry)?;
            format!("decision {inquiry} reconciled from the task's durable state")
        }
        Operation::ForDecision { inquiry, command } => {
            Box::pin(execute_decision(
                queue, home, talks, talk, &inquiry, *command,
            ))
            .await?
        }
        Operation::SettleDecision {
            inquiry,
            reason,
            replacement,
        } => {
            let outbox = crate::task_inquiry::Outbox::at(home);
            let record = outbox.get(&inquiry)?;
            let questions = crate::ask::Questions::at(home.join("questions"));
            let source = questions.read_history(&inquiry).ok();
            // A quarantined saved reply is not a live unanswered decision.
            // The owner can explicitly confirm that its unknown effect needs
            // no further work without accepting or replaying the old reply.
            let unaccepted_history = record
                .decision
                .as_ref()
                .is_some_and(|d| d.request.is_none())
                && source.as_ref().is_some_and(|source| {
                    source.status == crate::ask::QuestionStatus::Answered
                        && crate::task_chat::saved_reply_requires_confirmation(home, source)
                });
            // Task-backed legacy consumers run under the task claim. Hold it
            // through settlement; ownerless release consumers use the inquiry
            // execution fence inside Outbox::settle instead.
            let _task_claim = if !record.task.is_empty()
                && (unaccepted_history
                    || record
                        .decision
                        .as_ref()
                        .is_some_and(|d| d.request.is_some()))
            {
                Some(
                    queue
                        .claim(&record.task)
                        .context("decision task is executing")?,
                )
            } else {
                None
            };
            if record
                .decision
                .as_ref()
                .is_some_and(|d| d.request.is_none())
                && let Some(source) = source
                && !(record.task.is_empty() && record.delivered_to.is_none())
            {
                // An abandoned source has no recorded answer, so no consumer
                // can still apply an effect for it; only a live or answered
                // source can await reconciliation.
                ensure!(
                    unaccepted_history
                        || (source.status == crate::ask::QuestionStatus::Abandoned
                            && source.answer.is_none())
                        || !crate::task_chat::awaits_decision(&source),
                    "a legacy effect still awaits consumer reconciliation; settlement executes no action"
                );
            }
            outbox.settle(&inquiry, talk, &reason, replacement.as_deref())?;
            format!("settled decision {inquiry}: {reason}")
        }
        Operation::SettleStaleDecisions { reason } => {
            ensure!(
                matches!(
                    crate::chat_goal::current_source(),
                    crate::chat_goal::Source::Input { .. }
                ),
                "settle-stale-decisions requires explicit owner input"
            );
            crate::task_inquiry::Outbox::at(home).settle_stale(queue, &reason)?
        }
        Operation::Add { filing } => {
            ensure!(
                matches!(&filing.source, crate::queue::Source::Agent { run, node }
                    if run == talk && node == crate::queue::CHAT_NODE),
                "filing must retain this conversation's provenance"
            );
            serde_json::to_string(&file_task(queue, *filing)?)?
        }
        Operation::AddImmediate {
            request,
            filing,
            force,
        } => serde_json::to_string(
            &Box::pin(crate::immediate_filing_control::file(
                queue, home, talks, talk, &request, *filing, force,
            ))
            .await?,
        )?,
        Operation::SetImmediate {
            request,
            task,
            clear,
        } => serde_json::to_string(&crate::immediate_filing_control::set(
            queue, home, talks, talk, &request, &task, clear,
        )?)?,
        Operation::Done {
            task,
            reason,
            result,
            discard,
        } => {
            let claimed = claimed_for_chat(queue, &task, talks, talk)?;
            let task = Box::pin(crate::task_completion::close_claimed(
                queue,
                home,
                claimed,
                crate::queue::CompletionActor::Chat(talk.to_owned()),
                reason,
                result,
                discard,
            ))
            .await?;
            crate::task_completion::describe(&task)
        }
        Operation::Reopen { task, reason } => {
            let (_claim, mut t) = claimed_for_chat(queue, &task, talks, talk)?;
            let expected = t.clone();
            let (_guards, context) = Box::pin(crate::task_completion::admit_reopen(
                &t,
                home,
                crate::queue::CompletionActor::Chat(talk.to_owned()),
                &reason,
            ))
            .await?;
            t.reopen(context)?;
            queue.commit_completion(&mut t, &expected)?;
            describe(&t, "reopened on hold")
        }
        Operation::Priority { task, priority } => {
            let t = priority_claimed(
                queue,
                claimed_for_chat(queue, &task, talks, talk)?,
                priority,
            )?;
            format!("{} priority now {} - {}", t.short(), t.priority, t.title)
        }
        Operation::MergePr {
            repo,
            number,
            head,
            request,
        } => crate::chat_merge::merge(
            home,
            talks,
            talk,
            crate::chat_merge::Request {
                repo,
                number,
                head,
                request,
            },
        )
        .await
        .map_err(|error| {
            if error.is::<crate::chat_merge::BeforeMergeWrite>() {
                anyhow::Error::new(BeforeEffect(error))
            } else {
                error
            }
        })?,
        Operation::ReconcileRepairGrant { request } => serde_json::to_string(
            &Box::pin(crate::repair_budget::reconcile::apply(queue, home, request)).await?,
        )?,
        Operation::GrantRepair { request } => {
            // Keep run-state admission out of the shared control dispatcher
            // future, which is also embedded in ordinary CLI task operations.
            let owner_requested_at = match crate::chat_goal::current_source() {
                crate::chat_goal::Source::Input { turn } => talks
                    .get(talk)?
                    .turns
                    .get(turn)
                    .and_then(|turn| crate::talk::owner_send_boundary(&turn.messages)),
                _ => None,
            };
            let receipt = Box::pin(crate::repair_budget::grant_with_claim(
                queue,
                home,
                request,
                None,
                owner_requested_at,
            ))
            .await
            .map_err(|error| {
                if error.is::<crate::repair_budget::PublicationUnknown>() {
                    error
                } else {
                    BeforeEffect(error).into()
                }
            })?;
            serde_json::to_string(&receipt)?
        }
        Operation::AdoptInstruction { run, head, request } => {
            ensure!(
                matches!(
                    crate::chat_goal::current_source(),
                    crate::chat_goal::Source::Input { .. }
                ),
                "adopt-instruction requires explicit owner input"
            );
            let result = Box::pin(crate::instruction_revision_control::adopt(
                queue,
                home,
                crate::instruction_revision_control::Request {
                    run,
                    head,
                    request,
                    actor: talk.to_owned(),
                },
            ))
            .await
            .map_err(|error| {
                if error.is::<crate::instruction_revision_control::BeforeWrite>() {
                    anyhow::Error::new(BeforeEffect(error))
                } else {
                    error
                }
            })?;
            if result.repeated {
                format!(
                    "This instruction adoption request was already applied to task {}; inspect its current status before continuing",
                    result.task.id
                )
            } else {
                format!(
                    "{}; revised instruction adopted into the existing run and PR; the daemon resumes it for one bounded repair and fresh review",
                    describe(&result.task, "instruction adoption queued for")
                )
            }
        }
        Operation::RetireClosedPr {
            task,
            run,
            pr,
            head,
            inquiry,
            agent,
        } => {
            ensure!(
                matches!(
                    crate::chat_goal::current_source(),
                    crate::chat_goal::Source::Input { .. }
                ),
                "retire-closed-pr requires explicit owner input"
            );
            Box::pin(crate::pr_recovery::replace_closed(
                queue,
                home,
                crate::pr_recovery::ClosedRequest {
                    task: &task,
                    run: &run,
                    pr: &pr,
                    head: &head,
                    inquiry: &inquiry,
                    agent: &agent,
                    actor: talk,
                },
            ))
            .await?;
            format!("closed PR retirement recorded for {run}")
        }
        Operation::Resume { run } => {
            let t = resume(queue, home, &run)?;
            format!(
                "{}; the loop (`magi serve`) resumes the run under its execution lease",
                describe(&t, "resume queued for")
            )
        }
        Operation::SyncBaseOnly { run } => {
            ensure!(
                matches!(
                    crate::chat_goal::current_source(),
                    crate::chat_goal::Source::Input { .. }
                ),
                "sync-base-only requires an explicit owner request in this chat turn"
            );
            let owner = run_task(queue, &run)?;
            let _claim = queue.claim(&owner.id)?;
            let mut task = queue.get(&owner.id)?;
            crate::base_sync_only::queue(&mut task, home, &run)?;
            queue.put(&mut task)?;
            describe(&task, "base synchronization only queued for")
        }
        Operation::Hold { task, reason } => describe(
            &hold_claimed(queue, claimed_for_chat(queue, &task, talks, talk)?, &reason)?,
            "held",
        ),
        Operation::Release { task } => describe(
            &release_claimed(queue, claimed_for_chat(queue, &task, talks, talk)?)?,
            "released",
        ),
        Operation::Retry {
            task,
            title,
            instruction,
        } => describe(
            &retry_claimed(
                queue,
                claimed_for_chat(queue, &task, talks, talk)?,
                title,
                &instruction,
            )?,
            "retry queued for",
        ),
        Operation::RerunChecks {
            run,
            request,
            head,
            workflows,
        } => {
            let ids = rerun_checks(queue, home, talk, &run, &request, &head, &workflows).await?;
            format!("requested a rerun of workflow run(s) {}", ids.join(", "))
        }
        Operation::Decide {
            question,
            choice,
            title,
        } => {
            let q = record_decision(home, &question, &choice, title.as_deref())?;
            format!(
                "recorded `{choice}` for decision {}; effect pending until its durable application receipt is confirmed",
                q.short()
            )
        }
        Operation::Answer {
            question,
            reply,
            title,
        } => crate::ask::record_answer(
            &crate::ask::Questions::at(home.join("questions")),
            &question,
            &reply,
            title.as_deref(),
        )?,
        Operation::ReplyOther { question, text } => crate::consult::reply_other(
            &crate::ask::Questions::at(home.join("questions")),
            &question,
            &text,
        )?,
        Operation::ReconcileRetention {
            task,
            authority,
            apply,
        } => {
            let path = Box::pin(crate::retention::reconcile::run_chat(
                home,
                &task,
                &authority,
                apply.as_deref(),
                crate::retention::reconcile::ChatRequest {
                    talks,
                    conversation: talk,
                },
            ))
            .await?;
            if apply.is_none() {
                // Return the complete saved evidence through the capability bridge.
                crate::retention::reconcile::chat_summary(&path)?
            } else {
                format!(
                    "Applied saved plan {}",
                    apply.as_deref().unwrap_or_default()
                )
            }
        }
        Operation::Abandon { run } => {
            abandon(queue, home, &run)?;
            format!("abandoned run {run}")
        }
    })
}

pub(crate) fn build_task(filing: Filing, immediate: bool) -> Task {
    let mut task = Task::new(filing.title, filing.instruction, filing.repo, filing.source);
    task.issue = filing.issue;
    task.investigation = filing.investigation;
    task.sources = filing.sources;
    if let Some(reason) = filing.hold {
        task.hold_manual(Some(reason));
    }
    task.priority = filing.priority;
    task.solo = filing.solo;
    task.urgent = filing.urgent;
    task.immediate = immediate;
    if filing.implementers.is_some() || filing.build_cache.is_some() {
        task.overrides = Some(crate::queue::RunOverrides {
            inherit_daemon_options: filing.implementers.is_none(),
            candidates: filing.implementers,
            build_cache: filing.build_cache,
            ..Default::default()
        });
    }
    crate::task_chat::reserve_filing_chat(&mut task);
    task
}

fn file_task(queue: &Queue, filing: Filing) -> Result<Task> {
    let attach = filing.attach.clone();
    let mut task = build_task(filing, false);
    if attach.is_empty() {
        queue.put(&mut task)?;
    } else {
        queue.attach_and_put(&mut task, &attach)?;
    }
    crate::task_chat::finish_filing(queue, &mut task, None);
    Ok(task)
}

/// A goal turn cannot redirect existing effects to unrelated work.
fn admit_goal_operation(
    queue: &Queue,
    home: &Path,
    talks: &Talks,
    talk_id: &str,
    operation: &Operation,
) -> Result<()> {
    let crate::chat_goal::Source::Goal { id, generation } = crate::chat_goal::current_source()
    else {
        return Ok(());
    };
    let talk = talks.get(talk_id)?;
    let goal = talk
        .goals
        .iter()
        .find(|goal| goal.id == id)
        .context("unknown goal")?;
    goal.admit(generation)?;
    ensure!(
        !goal.owner_input.is_empty(),
        "this goal was registered under standing authorization; fresh owner input is required with the setting off"
    );
    let repo = goal.effective_repo(&talk.repo);
    let task_allowed = |reference: &str| -> Result<()> {
        let id = queue.resolve_id(reference)?;
        ensure!(
            goal.tasks.contains(&id),
            "effect targets a task outside this goal"
        );
        crate::chat_goal::task_record(queue, &id, repo)?;
        Ok(())
    };
    let run_allowed = |run: &str| -> Result<()> {
        ensure!(
            goal.runs.iter().any(|id| id == run)
                || goal
                    .tasks
                    .iter()
                    .any(|id| crate::chat_goal::task_record(queue, id, repo)
                        .is_ok_and(|task| task.execution_runs().iter().any(|id| id == run))),
            "effect targets an execution outside this goal"
        );
        crate::chat_goal::run_record(home, run, repo)?;
        Ok(())
    };
    match operation {
        Operation::Standing { .. } => bail!("standing authorization is disabled for this turn"),
        Operation::Goal { .. } => {}
        Operation::Add { filing } => {
            crate::chat_goal::require_repo("filing", talk_id, &filing.repo, repo)?;
            ensure!(
                matches!(&filing.source, crate::queue::Source::Agent { run, node }
                    if run == talk_id && node == crate::queue::CHAT_NODE),
                "goal filing must retain this conversation's provenance"
            );
        }
        Operation::SetImmediate { .. } => {
            bail!(
                "automatic goal turns cannot change immediate settings; explicit owner input is required"
            )
        }
        Operation::AddImmediate { .. } => {
            bail!(
                "automatic goal turns cannot file immediate tasks; explicit owner input is required"
            )
        }
        Operation::Done { discard: true, .. } | Operation::Reopen { .. } => {
            anyhow::bail!("task discard and reopen require an explicit owner turn");
        }
        Operation::Done {
            task,
            discard: false,
            ..
        }
        | Operation::Priority { task, .. }
        | Operation::Hold { task, .. }
        | Operation::Release { task }
        | Operation::Retry { task, .. }
        | Operation::ReconcileRetention { task, .. } => task_allowed(task)?,
        Operation::GrantRepair { request } => {
            task_allowed(&request.task)?;
            run_allowed(&request.run)?;
        }
        Operation::ReconcileRepairGrant { request } => {
            task_allowed(&request.task)?;
            run_allowed(&request.run)?;
        }
        Operation::AdoptInstruction { .. } => {
            bail!(
                "automatic goal turns cannot adopt a revised instruction; explicit owner input is required"
            )
        }
        Operation::RetireClosedPr { .. } => {
            bail!(
                "automatic goal turns cannot authorize closed PR retirement; explicit owner input is required"
            )
        }
        Operation::SettleStaleDecisions { .. } => {
            bail!(
                "automatic goal turns cannot settle stale decisions; explicit owner input is required"
            )
        }
        Operation::Resume { run }
        | Operation::SyncBaseOnly { run }
        | Operation::Abandon { run }
        | Operation::RerunChecks { run, .. } => run_allowed(run)?,
        Operation::ForDecision { inquiry, .. }
        | Operation::ReconcileDecision { inquiry }
        | Operation::SettleDecision { inquiry, .. } => {
            let record = crate::task_inquiry::Outbox::at(home).get(inquiry)?;
            crate::chat_goal::require_repo("inquiry", inquiry, &record.repo, repo)?;
            task_allowed(&record.task)?;
            if let Some(run) = record.run {
                run_allowed(&run)?;
            }
        }
        Operation::Decide { question, .. }
        | Operation::Answer { question, .. }
        | Operation::ReplyOther { question, .. } => {
            let questions = crate::ask::Questions::at(home.join("questions"));
            let question = questions.get_for_effects(&questions.resolve_id(question)?)?;
            if question.run_names_task() {
                task_allowed(&question.run)?;
            } else {
                run_allowed(&question.run)?;
            }
        }
        Operation::MergePr {
            repo: slug, number, ..
        } => {
            let expected = format!("https://github.com/{slug}/pull/{number}");
            let mut found = false;
            let mut inspect = |run: &str| -> Result<()> {
                let state = crate::chat_goal::run_record(home, run, repo)?;
                found |= state
                    .pr
                    .as_ref()
                    .is_some_and(|pr| pr.url.eq_ignore_ascii_case(&expected));
                Ok(())
            };
            for run in &goal.runs {
                inspect(run)?;
            }
            for task in &goal.tasks {
                for run in crate::chat_goal::task_record(queue, task, repo)?.execution_runs() {
                    inspect(run)?;
                }
            }
            ensure!(found, "merge targets a pull request outside this goal");
        }
        Operation::Reassign { .. } => bail!("automatic goal turns cannot change repository scope"),
    }
    Ok(())
}

/// Run one typed operation on behalf of the owner, retaining failures and
/// uncertainty. A repeated command never blindly replays a possibly applied
/// external effect. The underlying operation retains its existing claims and
/// receipts; this journal is its user-visible lifecycle, not a second worker.
async fn execute_decision(
    queue: &Queue,
    home: &Path,
    talks: &Talks,
    chat: &str,
    id: &str,
    command: Operation,
) -> Result<String> {
    use crate::task_decision::Status;
    admit_goal_operation(queue, home, talks, chat, &command)?;
    let outbox = crate::task_inquiry::Outbox::at(home);
    let _execution = outbox.execution_claim(id)?;
    let inquiry = outbox.get(id)?;
    ensure!(
        inquiry.delivered_to.as_deref() == Some(chat),
        "decision belongs to another chat"
    );
    let task = queue.get(&inquiry.task)?;
    ensure!(task.repo == inquiry.repo, "decision repository changed");
    let deferred = matches!(
        command,
        Operation::Resume { .. } | Operation::MergePr { .. }
    );
    let merge = match &command {
        Operation::MergePr {
            repo,
            number,
            head,
            request,
        } => Some(crate::chat_merge::Request {
            repo: repo.clone(),
            number: *number,
            head: head.clone(),
            request: request.clone(),
        }),
        _ => None,
    };
    match &command {
        Operation::Done { task: target, .. }
        | Operation::Reopen { task: target, .. }
        | Operation::Hold { task: target, .. }
        | Operation::Release { task: target }
        | Operation::Retry { task: target, .. } => {
            ensure!(
                queue.resolve_id(target)? == task.id,
                "command targets another task"
            );
        }
        Operation::Resume { run }
        | Operation::Abandon { run }
        | Operation::RerunChecks { run, .. } => {
            ensure!(
                task.runs.contains(run) && inquiry.run.as_ref().is_none_or(|own| own == run),
                "command targets another execution"
            );
            ensure!(
                queue
                    .list()
                    .iter()
                    .filter(|owner| owner.runs.contains(run))
                    .count()
                    == 1,
                "execution ownership is ambiguous"
            );
        }
        Operation::MergePr { repo, number, .. } => {
            let run = inquiry
                .run
                .as_ref()
                .or_else(|| task.runs.last())
                .context("task has no execution for this merge")?;
            let state = crate::run::RunState::load_under(run, home)?;
            ensure!(state.id == *run, "merge run identity changed");
            ensure!(
                crate::git::same_checkout(&state.repo, &task.repo)?,
                "merge targets another repository"
            );
            let expected = format!("https://github.com/{repo}/pull/{number}");
            ensure!(
                state
                    .pr
                    .as_ref()
                    .is_some_and(|pr| pr.url.eq_ignore_ascii_case(&expected)),
                "merge targets another task or repository"
            );
        }
        _ => bail!("use a task/run effect command with --decision; routed approvals use decide"),
    }
    let request = serde_json::to_string(&command)?;
    let mut decision = inquiry.decision.context("inquiry is informational")?;
    if decision.request.is_some()
        && decision.status != Status::Resolved
        && let Operation::Resume { run } = &command
    {
        ensure!(
            decision.request.as_deref() == Some(&request),
            "decision already binds a different request"
        );
        // Queued also includes successfully published resumes. Reconcile under
        // the execution claim before permitting any retry, even if the run has
        // since returned to a resumable state. Only proven non-publication may
        // enter the retry path below.
        reconcile_resume_claimed(queue, home, &outbox, id, run)?;
        decision = outbox
            .get(id)?
            .decision
            .context("inquiry is informational")?;
        ensure!(
            decision.status == Status::Resolved || decision.retry_safe,
            "previous resume remains queued or executing; it will not be replayed"
        );
    }
    if decision.status == Status::Resolved {
        ensure!(
            decision.request.as_deref() == Some(&request),
            "decision resolved for a different request"
        );
        return Ok(format!(
            "decision {id} is already resolved; inspect its outcome history"
        ));
    }
    if let Operation::RerunChecks { run, request, .. } = &command {
        // Reject correctable input before binding the decision to this exact
        // command. Execution revalidates these reads before taking its lock.
        rerun_preflight(queue, home, run, request)?;
    }
    if let Some(action) = &merge {
        // Malformed input must not durably bind this decision to a command
        // that can never reach its effect service.
        action.validate()?;
    }
    // Keep admission across acceptance and execution: contention and request
    // collisions must not bind a fresh decision to an unstartable operation.
    let merge_admission = merge
        .as_ref()
        .map(|action| crate::chat_merge::admit(home, talks, chat, action))
        .transpose()?;
    if decision.request.is_none() && decision.status == Status::RetryNeeded {
        if let Ok(source) = crate::ask::Questions::at(home.join("questions")).get(id) {
            ensure!(
                !crate::task_chat::awaits_decision(&source),
                "a legacy effect still needs its receipt reconciled before another effect is accepted"
            );
        }
    }
    {
        // A live task cannot accept a repair grant. Do not prevent decisions
        // that its active driver is waiting for by taking its execution claim.
        let claim = (queue.get(&task.id)?.status != TaskStatus::Running)
            .then(|| queue.claim(&task.id))
            .transpose();
        let _claim = match claim {
            Ok(claim) => claim,
            Err(error) => {
                // Admission could not start this attempt. Retain the exact
                // owner request and pre-effect failure just as execution-side
                // claim contention does, without publishing any task effect.
                let message = format!(
                    "{error:#}. No effect began; retry this same request after resolving the cause, or explicitly settle it."
                );
                outbox.update_decision(id, |d| {
                    let safe = d.request.is_none() || d.retry_safe;
                    d.accept(&request)?;
                    if safe {
                        d.fail_before_effect(&message)
                    } else {
                        // A prior queued/uncertain attempt still needs its own
                        // receipt. Contention is not proof that it never ran.
                        Ok(false)
                    }
                })?;
                return Err(anyhow::Error::new(BeforeEffect(error)));
            }
        };
        outbox.update_decision(id, |d| d.accept(&request))?;
    }
    let late_admission = crate::chat_goal::fence(talks, chat, &crate::chat_goal::current_source())
        .and_then(|()| admit_goal_operation(queue, home, talks, chat, &command));
    if late_admission.is_ok()
        && decision.request.is_some()
        && matches!(decision.status, Status::InProgress | Status::RetryNeeded)
    {
        if decision.retry_safe {
            outbox.update_decision(id, |d| {
                d.retry_unapplied()?;
                d.start()
            })?;
        } else {
            let action = merge
                .as_ref()
                .context("previous effect needs receipt reconciliation; it will not be replayed")?;
            ensure!(
                merge_receipt(home, chat, action)?.is_some(),
                "previous merge has no receipt; inspect the operation before retrying"
            );
        }
        // The shared merge service only checks the forge once this exact
        // request has a receipt; it never issues the merge command twice.
    } else if late_admission.is_ok() {
        outbox.update_decision(id, |d| d.start())?;
    }
    let local = match late_admission {
        // A refusal now says nothing about a prior attempt that may have acted.
        Err(error)
            if decision.request.is_some()
                && !decision.retry_safe
                && (matches!(decision.status, Status::InProgress | Status::RetryNeeded)
                    || decision
                        .history
                        .iter()
                        .any(|event| event.status == Status::InProgress)) =>
        {
            return Err(error);
        }
        Err(error) => Err(anyhow::Error::new(BeforeEffect(error))),
        Ok(()) => {
            Box::pin(apply_local_decision(
                queue,
                home,
                id,
                &request,
                &inquiry.task,
                &inquiry.repo,
                &command,
            ))
            .await
        }
    };
    let result = if let Err(error) = local {
        Err(error)
    } else if let Some(message) = local? {
        Ok(message)
    } else if let Operation::Resume { run } = &command {
        // Validation precedes any write: a refusal means nothing began.
        crate::resume::validate(home, run)
            .map(|_| ())
            .map_err(|e| anyhow::Error::new(BeforeEffect(e)))
            .and_then(|()| -> Result<String> {
                let pinned =
                    crate::resume::pin_queued(queue, run, None, Some(id)).map_err(|error| {
                        if error.is::<crate::resume::BeforeQueueWrite>() {
                            anyhow::Error::new(BeforeEffect(error))
                        } else {
                            error
                        }
                    })?;
                if !pinned {
                    return Err(anyhow::Error::new(BeforeEffect(anyhow::anyhow!(
                        "no queued task owns this run"
                    ))));
                }
                Ok(format!(
                    "resume queued for {run}; execution start remains unconfirmed"
                ))
            })
    } else if let Operation::Abandon { run } = &command {
        crate::driver::abandon_decision(home, run, id, &request)
            .map_err(|error| {
                if error.is::<crate::driver::BeforeAbandonWrite>() {
                    anyhow::Error::new(BeforeEffect(error))
                } else {
                    error
                }
            })
            .map(|()| format!("abandoned run {run}"))
    } else if let Some(admission) = merge_admission {
        crate::chat_merge::merge_admitted(home, merge.as_ref().unwrap().clone(), admission)
            .await
            .map_err(|error| {
                if error.is::<crate::chat_merge::BeforeMergeWrite>() {
                    anyhow::Error::new(BeforeEffect(error))
                } else {
                    error
                }
            })
    } else {
        Box::pin(execute(queue, home, talks, chat, command)).await
    };
    match result {
        Ok(message) => {
            if let Some(action) = &merge {
                if let Some(receipt) = merge_receipt(home, chat, action)? {
                    if receipt["status"] == "merged" {
                        outbox.update_decision(id, |d| d.applied(&message))?;
                    } else if receipt["status"] != "pending" {
                        outbox.update_decision(id, |d| {
                            d.fail(&format!(
                                "{message}; reuse this same request ID to reconcile only"
                            ))
                        })?;
                    }
                }
            } else if !deferred {
                outbox.update_decision(id, |d| {
                    d.applied(&format!("typed command completed: {message}"))
                })?;
            }
            if deferred
                && outbox
                    .get(id)?
                    .decision
                    .as_ref()
                    .is_some_and(|d| d.status == Status::InProgress)
            {
                outbox.update_decision(id, |d| d.queued())?;
            }
            // Resume has only been queued. Its execution is confirmed by a
            // later scheduler projection, never by this command's return.
            Ok(message)
        }
        Err(error) => {
            let message = if error.is::<BeforeEffect>() {
                format!(
                    "{error:#}. No effect began; retry this same request after resolving the cause, or explicitly settle it."
                )
            } else {
                format!(
                    "Operation failed or has an uncertain result: {error:#}. Inspect its receipt before retrying."
                )
            };
            outbox.update_decision(id, |d| {
                if error.is::<BeforeEffect>() {
                    d.fail_before_effect(&message)
                } else {
                    d.fail(&message)
                }
            })?;
            Err(error)
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("effect did not start: {0:#}")]
struct BeforeEffect(anyhow::Error);

/// Commit a task-local effect and its exact receipt under one queue claim.
/// The inquiry projection may lag this write, but restart never has to infer
/// completion from the task's current status or repeat the operation.
async fn apply_local_decision(
    queue: &Queue,
    home: &Path,
    id: &str,
    request: &str,
    owner: &str,
    repo: &Path,
    command: &Operation,
) -> Result<Option<String>> {
    let target = match command {
        Operation::Done { task, .. }
        | Operation::Reopen { task, .. }
        | Operation::Hold { task, .. }
        | Operation::Release { task }
        | Operation::Retry { task, .. } => task,
        _ => return Ok(None),
    };
    let prepare = async {
        let (_claim, mut task) = claimed(queue, target)?;
        let expected = task.clone();
        ensure!(
            task.id == owner && task.repo == repo,
            "decision ownership changed"
        );
        if let Some(prior) = task.decision_effects.get(id) {
            ensure!(prior == request, "decision receipt binds another command");
            let message = format!("task {}: decision {id} already applied", task.id);
            return Ok((_claim, task, message, true, None, expected));
        }
        let mut close_guard = None;
        let message = match command {
            Operation::Done {
                reason,
                result,
                discard,
                ..
            } => {
                let (guards, context) = crate::task_completion::admit_close(
                    &task,
                    home,
                    crate::queue::CompletionActor::Chat(
                        crate::task_inquiry::Outbox::at(home)
                            .get(id)?
                            .delivered_to
                            .context("decision has no chat")?,
                    ),
                    reason.clone(),
                    result.clone(),
                    *discard,
                )
                .await?;
                if !*discard && task.investigation {
                    task.record_investigation_result(result.as_deref())?;
                }
                close_guard = Some(guards);
                task.succeed(context);
                crate::task_completion::describe(&task)
            }
            Operation::Reopen { reason, .. } => {
                let (guards, context) = crate::task_completion::admit_reopen(
                    &task,
                    home,
                    crate::queue::CompletionActor::Chat(
                        crate::task_inquiry::Outbox::at(home)
                            .get(id)?
                            .delivered_to
                            .context("decision has no chat")?,
                    ),
                    reason,
                )
                .await?;
                close_guard = Some(guards);
                task.reopen(context)?;
                describe(&task, "reopened on hold")
            }
            Operation::Hold { reason, .. } => {
                check_hold_release(&task, "hold")?;
                let reason = reason.trim();
                task.hold_manual((!reason.is_empty()).then(|| reason.to_owned()));
                describe(&task, "held")
            }
            Operation::Release { .. } => {
                check_hold_release(&task, "release")?;
                task.release_operator("chat", Some(id));
                describe(&task, "released")
            }
            Operation::Retry {
                title, instruction, ..
            } => {
                ensure!(
                    !instruction.trim().is_empty(),
                    "the new instruction is empty"
                );
                let title = title
                    .clone()
                    .unwrap_or_else(|| crate::queue::title_from(instruction, 72));
                task.edit(title, instruction.clone())?;
                task.release_operator("chat", Some(id));
                describe(&task, "retry queued for")
            }
            _ => unreachable!("task-local operation checked above"),
        };
        task.decision_effects
            .insert(id.to_owned(), request.to_owned());
        Ok::<_, anyhow::Error>((_claim, task, message, false, close_guard, expected))
    };
    let (_claim, mut task, message, already_applied, close_guard, expected) =
        prepare.await.map_err(BeforeEffect)?;
    if !already_applied {
        if close_guard.is_some() {
            queue.commit_completion(&mut task, &expected)?;
        } else {
            queue.put(&mut task)?;
        }
    }
    if matches!(command, Operation::Done { .. }) {
        crate::daemon::supersede_prior_runs(&task, home);
    }
    Ok(Some(message))
}

/// Explicit owner-requested reconciliation executes nothing. Under the task
/// claim, prove that the exact intended condition already holds; otherwise keep
/// uncertainty visible. External effects require their own receipts instead.
fn reconcile_task_decision(queue: &Queue, home: &Path, chat: &str, id: &str) -> Result<()> {
    let outbox = crate::task_inquiry::Outbox::at(home);
    let inquiry = outbox.get(id)?;
    ensure!(
        inquiry.delivered_to.as_deref() == Some(chat)
            || (inquiry.task.is_empty() && inquiry.delivered_to.is_none()),
        "decision belongs to another chat"
    );
    let decision = inquiry.decision.context("inquiry is informational")?;
    if decision.status == crate::task_decision::Status::Resolved {
        return Ok(());
    }
    if decision
        .request
        .as_ref()
        .is_none_or(|request| request.starts_with("decision: "))
    {
        let source = crate::ask::Questions::at(home.join("questions")).read_history(id)?;
        crate::task_chat::sync_effect_receipt(home, queue, &source);
        ensure!(
            outbox
                .get(id)?
                .decision
                .is_some_and(|d| d.status == crate::task_decision::Status::Resolved),
            "source effect remains unconfirmed; no operation was replayed"
        );
        return Ok(());
    }
    let request = decision
        .request
        .context("decision has no accepted operation to reconcile")?;
    let command: Operation = serde_json::from_str(&request)?;
    if let Operation::Resume { run } = &command {
        reconcile_resume_decision(queue, home, &outbox, id, run)?;
        ensure!(
            outbox.get(id)?.decision.is_some_and(|d| {
                d.status == crate::task_decision::Status::Resolved || d.retry_safe
            }),
            "resume remains queued or executing; no operation was replayed"
        );
        return Ok(());
    }
    let (_claim, task) = claimed(queue, &inquiry.task)?;
    ensure!(task.repo == inquiry.repo, "decision repository changed");
    if let Some(receipt) = task.decision_effects.get(id) {
        ensure!(
            receipt == &request,
            "decision receipt binds another command"
        );
        return outbox.update_decision(id, |d| {
            d.applied("exact task command receipt confirmed; no operation replayed")
        });
    }
    let matches = match command {
        Operation::Hold {
            task: target,
            reason,
        } => {
            queue.resolve_id(&target)? == task.id
                && task.status == TaskStatus::Held
                && task.hold_reason.as_deref() == Some(reason.trim())
        }
        Operation::Release { task: target } => {
            queue.resolve_id(&target)? == task.id
                && task.status == TaskStatus::Queued
                && !task.operator_held()
        }
        Operation::Done { task: target, .. } => {
            queue.resolve_id(&target)? == task.id && task.status == TaskStatus::Done
        }
        Operation::Retry {
            task: target,
            title,
            instruction,
        } => {
            queue.resolve_id(&target)? == task.id
                && task.instruction == instruction
                && title.as_ref().is_none_or(|title| *title == task.title)
                && task.status == TaskStatus::Queued
        }
        Operation::Abandon { run } => abandonment_receipt(home, &task, id, &run, &request)?,
        _ => anyhow::bail!(
            "external effects require their authoritative receipt; no operation was replayed"
        ),
    };
    ensure!(
        matches,
        "intended task condition is not confirmed; no operation was replayed"
    );
    outbox.update_decision(id, |d| d.applied("owner-requested reconciliation: exact intended task condition confirmed under its claim; no effect remains necessary"))
}

/// Read the exact request's committed execution pass or durable pin supersession.
/// A transient task status alone never proves either outcome.
pub(crate) fn resume_started(home: &Path, task: &Task, inquiry: &str, run: &str) -> Result<bool> {
    ensure!(
        crate::run::is_run_id(run) && task.runs.iter().any(|id| id == run),
        "resume run ownership changed"
    );
    let state = crate::run::RunState::load_under(run, home)?;
    ensure!(state.id == run, "resume run identity changed");
    ensure!(
        crate::git::same_checkout(&state.repo, &task.repo)?,
        "resume run repository changed"
    );
    if task
        .superseded_resumes
        .get(inquiry)
        .is_some_and(|target| target == run)
    {
        return Ok(true);
    }
    Ok(state.decision_starts.get(inquiry).is_some_and(|index| {
        state
            .passes
            .get(*index)
            .is_some_and(|pass| pass.index == *index)
    }))
}

/// Publication writes the pin and actions_applied marker atomically. Fence the
/// publisher and scheduler before treating their absence as pre-effect proof.
/// A published pin may already be consumed, so its absence alone is not proof.
fn reconcile_resume_decision(
    queue: &Queue,
    home: &Path,
    outbox: &crate::task_inquiry::Outbox,
    id: &str,
    run: &str,
) -> Result<()> {
    let Ok(_execution) = outbox.execution_claim(id) else {
        return Ok(());
    };
    reconcile_resume_claimed(queue, home, outbox, id, run)
}

/// The caller holds this inquiry's execution claim, including on resubmission.
fn reconcile_resume_claimed(
    queue: &Queue,
    home: &Path,
    outbox: &crate::task_inquiry::Outbox,
    id: &str,
    run: &str,
) -> Result<()> {
    let inquiry = outbox.get(id)?;
    let Ok(_claim) = queue.claim(&inquiry.task) else {
        return Ok(());
    };
    let task = queue.get(&inquiry.task)?;
    ensure!(task.repo == inquiry.repo, "resume task repository changed");
    let decision = inquiry.decision.context("inquiry is informational")?;
    if decision.status == crate::task_decision::Status::Resolved {
        return Ok(());
    }
    if resume_started(home, &task, id, run)? {
        outbox.update_decision(id, |d| {
            d.applied("exact resume execution-start or supersession receipt confirmed")
        })?;
    } else if !task.action_applied(id)
        && !task.dispatched_resumes.contains_key(id)
        && !task.superseded_resumes.contains_key(id)
        && !task
            .resume_override
            .as_ref()
            .is_some_and(|pin| pin.question_id == id)
    {
        outbox.update_decision(id, |d| {
            d.fail_before_effect("Resume was not published to the queue; the owner may retry the same request or cancel it. No operation was replayed.")
        })?;
    }
    Ok(())
}

fn abandonment_receipt(
    home: &Path,
    task: &Task,
    id: &str,
    run: &str,
    request: &str,
) -> Result<bool> {
    ensure!(
        task.runs.iter().any(|own| own == run),
        "abandon run ownership changed"
    );
    let state = crate::run::RunState::load_under(run, home)?;
    ensure!(state.id == run, "abandon run identity changed");
    ensure!(
        crate::git::same_checkout(&state.repo, &task.repo)?,
        "abandon run repository changed"
    );
    Ok(state
        .abandonment_receipts
        .get(id)
        .is_some_and(|receipt| receipt == request))
}

fn merge_receipt(
    home: &Path,
    chat: &str,
    action: &crate::chat_merge::Request,
) -> Result<Option<serde_json::Value>> {
    ensure!(
        crate::ask::valid_asset_name(chat) && crate::ask::valid_asset_name(&action.request),
        "invalid merge receipt identity"
    );
    let path = home
        .join("chat-controls")
        .join(chat)
        .join(format!("{}.json", action.request));
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let receipt: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(
        receipt["action"] == serde_json::to_value(action)?,
        "merge receipt names another operation"
    );
    Ok(Some(receipt))
}

#[derive(Debug, PartialEq, Eq)]
struct ApprovalEvidence {
    target: crate::merge_decision::Target,
    terminal: bool,
    successor: Option<(String, String)>,
}

impl ApprovalEvidence {
    fn obsolete_reason(&self, state: &str, head: &str) -> Option<String> {
        if self.terminal
            && let Some(reason) = obsolete_pr_reason(state, head, &self.target)
        {
            return Some(reason);
        }
        let (question, successor_head) = self.successor.as_ref()?;
        if state == "OPEN" && head == successor_head && head != self.target.head {
            return Some(format!(
                "Obsolete: approval for {} at {} was retired in favor of inquiry {question} at {head}",
                self.target.pr, self.target.head
            ));
        }
        None
    }
}

/// Read the exact source target and whether no effect can remain.
fn approval_target(
    home: &Path,
    queue: &Queue,
    inquiry: &crate::task_inquiry::Inquiry,
) -> Option<ApprovalEvidence> {
    use crate::task_decision::Status;
    let decision = inquiry.decision.as_ref()?;
    if decision.status == Status::Resolved || inquiry.task.is_empty() {
        return None;
    }
    let task = queue.get(&inquiry.task).ok()?;
    if task.id != inquiry.task || task.repo != inquiry.repo {
        return None;
    }
    let run_id = inquiry.run.as_ref()?;
    if !task.execution_runs().contains(run_id) {
        return None;
    }
    let q = crate::ask::Questions::at(home.join("questions"))
        .read_history(&inquiry.id)
        .ok()?;
    if inquiry.key != format!("question:{}", q.id)
        || q.node != crate::land::APPROVAL_NODE
        || q.run != *run_id
        || q.legacy_foreground
        || q.routed_task.as_ref().is_some_and(|id| id != &task.id)
        || crate::task_chat::task_of(&q, &queue.list()).as_ref() != Some(&task.id)
    {
        return None;
    }
    let no_reply = q.answer.is_none()
        || (q.resolution().as_deref() == Some(crate::land::APPROVE)
            && crate::task_chat::migration_sources(home)
                .is_ok_and(|ids| ids.is_some_and(|ids| ids.contains(&q.id)))
            && crate::task_chat::source_reply_needs_confirmation(home, &q));
    let target = q.merge_target.clone()?;
    let run = crate::run::RunState::load_under(run_id, home).ok()?;
    if run.id != *run_id
        || run.repo != task.repo
        || !task.assignment_accepts(&run)
        || run
            .origin
            .as_ref()
            .and_then(|o| o.task.as_ref())
            .is_some_and(|id| id != &task.id)
        || target.head.is_empty()
        || !run.pr.as_ref().is_some_and(|pr| pr.url == target.pr)
        || run.pr_publication_pending
    {
        return None;
    }
    let safe_retry = decision.retry_safe
        && decision.request.as_deref() == Some("decision: merge")
        && q.resolution().as_deref() == Some(crate::land::APPROVE)
        && decision.source_answer_at.is_some()
        && decision.source_answer_at == q.answered_at;
    let unstarted = ((decision.request.is_none() && no_reply) || safe_retry)
        && !task.blocked_by.contains(&q.id)
        && task.status != TaskStatus::Held;
    let terminal = unstarted
        && task.status == TaskStatus::Done
        && matches!(
            run.status,
            crate::run::RunStatus::Merged | crate::run::RunStatus::Ready
        );
    let successor = if unstarted && q.status == crate::ask::QuestionStatus::Abandoned {
        superseding_approval(home, inquiry, &run, &target)
    } else {
        None
    };
    Some(ApprovalEvidence {
        target,
        terminal,
        successor,
    })
}

fn superseding_approval(
    home: &Path,
    old: &crate::task_inquiry::Inquiry,
    run: &crate::run::RunState,
    target: &crate::merge_decision::Target,
) -> Option<(String, String)> {
    let binding = run.land_approval.as_ref()?;
    if binding.question == old.id || binding.head == target.head {
        return None;
    }
    let q = crate::ask::Questions::at(home.join("questions"))
        .read_history(&binding.question)
        .ok()?;
    if q.run != run.id
        || q.node != crate::land::APPROVAL_NODE
        || !q.status.open()
        || q.routed_task.as_ref().is_some_and(|task| task != &old.task)
        || !q
            .merge_target
            .as_ref()
            .is_some_and(|next| next.pr == target.pr && next.head == binding.head)
    {
        return None;
    }
    let next = crate::task_inquiry::Outbox::at(home).get(&q.id).ok()?;
    if next.task != old.task
        || next.repo != old.repo
        || next.run != old.run
        || next.key != format!("question:{}", q.id)
        || next
            .decision
            .as_ref()
            .is_none_or(|d| d.status == crate::task_decision::Status::Resolved)
    {
        return None;
    }
    Some((binding.question.clone(), binding.head.clone()))
}

/// Finite retrospective scan. Forge observations are made before taking any
/// execution or queue claim, and never authorize a command.
pub(crate) async fn retire_obsolete_decisions(queue: &Queue, home: &Path) -> Result<()> {
    retire_obsolete_with(queue, home, |repo, pr| async move {
        observe_decision_pr(&repo, &pr).await
    })
    .await
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DecisionCursor {
    cursor: String,
    high_water: String,
}

async fn retire_obsolete_with<F, Fut>(queue: &Queue, home: &Path, mut observe: F) -> Result<()>
where
    F: FnMut(std::path::PathBuf, String) -> Fut,
    Fut: Future<Output = Option<(String, String)>>,
{
    let outbox = crate::task_inquiry::Outbox::at(home);
    let (mut items, _) = outbox.list_readable()?;
    items.retain(|i| {
        i.decision
            .as_ref()
            .is_some_and(|d| d.status != crate::task_decision::Status::Resolved)
    });
    items.sort_by(|a, b| a.id.cmp(&b.id));
    let cursor_path = home.join("decision-reconcile-cursor");
    let Some(last) = items.last() else {
        return Ok(());
    };
    let fresh = || DecisionCursor {
        cursor: String::new(),
        high_water: last.id.clone(),
    };
    let mut cycle = std::fs::read(&cursor_path)
        .ok()
        .and_then(|body| serde_json::from_slice::<DecisionCursor>(&body).ok())
        .filter(|c| c.cursor <= c.high_water)
        .unwrap_or_else(fresh);
    let range = |cycle: &DecisionCursor| {
        items.partition_point(|i| i.id <= cycle.cursor)
            ..items.partition_point(|i| i.id <= cycle.high_water)
    };
    if range(&cycle).is_empty() {
        cycle = fresh();
    }
    let range = range(&cycle);
    let mut observations = std::collections::BTreeMap::new();
    for inquiry in items[range].iter().take(32) {
        if let Some(evidence) = approval_target(home, queue, inquiry) {
            let target = evidence.target;
            let key = (inquiry.repo.clone(), target.pr.clone());
            if !observations.contains_key(&key) {
                if observations.len() == 5 {
                    break;
                }
                let result = observe(key.0.clone(), key.1.clone()).await;
                observations.insert(key.clone(), result);
            }
            if let Ok(_execution) = outbox.execution_claim(&inquiry.id)
                && let Ok(_claim) = queue.claim(&inquiry.task)
                && let Ok(_task_write) = queue.lock_task(&inquiry.task)
                && let Some(run) = &inquiry.run
                && let Ok(_owner) = crate::pr_head::owner_lock(home, run)
            {
                let questions = crate::ask::Questions::at(home.join("questions"));
                if let Err(error) = questions.try_inspect_history(&inquiry.id, || {
                    let current = outbox.get(&inquiry.id)?;
                    if current != *inquiry {
                        return Ok(());
                    }
                    let Some(current_evidence) = approval_target(home, queue, &current) else {
                        return Ok(());
                    };
                    if current_evidence.target != target {
                        return Ok(());
                    }
                    let observed = observations.get(&key).and_then(Option::as_ref);
                    let observation = target_observation(&target, observed);
                    let reason = observed
                        .and_then(|(state, head)| current_evidence.obsolete_reason(state, head));
                    outbox.try_update_decision(&inquiry.id, |d| {
                        if current.decision.as_ref() != Some(d) {
                            return Ok(false);
                        }
                        let changed = d.observe(observation);
                        if let Some(reason) = reason {
                            return Ok(d.retire_target(&reason)? || changed);
                        }
                        Ok(changed)
                    })
                }) {
                    tracing::debug!("decision {} reconciliation deferred: {error:#}", inquiry.id);
                }
            }
        }
        let temporary = cursor_path.with_extension("tmp");
        cycle.cursor.clone_from(&inquiry.id);
        std::fs::write(&temporary, serde_json::to_vec(&cycle)?)?;
        std::fs::rename(temporary, &cursor_path)?;
    }
    Ok(())
}

async fn observe_decision_pr(repo: &Path, pr: &str) -> Option<(String, String)> {
    use crate::proc::Quiet as _;
    let mut command = tokio::process::Command::new("gh");
    command
        .quiet()
        .args(["pr", "view", pr, "--json", "url,state,headRefOid"])
        .current_dir(repo)
        .env_remove("GH_REPO")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let snapshot: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let head = snapshot["headRefOid"].as_str()?;
    if snapshot["url"].as_str()? != pr || head.is_empty() {
        return None;
    }
    Some((snapshot["state"].as_str()?.to_owned(), head.to_owned()))
}

fn target_observation(
    target: &crate::merge_decision::Target,
    observed: Option<&(String, String)>,
) -> crate::task_decision::TargetObservation {
    use crate::task_decision::{TargetObservation, TargetState};
    let state = match observed.map(|(state, _)| state.as_str()) {
        Some("OPEN") => TargetState::Open,
        Some("MERGED") => TargetState::Merged,
        Some("CLOSED") => TargetState::Closed,
        _ => TargetState::Unknown,
    };
    TargetObservation {
        pr: target.pr.clone(),
        target_head: target.head.clone(),
        head: observed.map(|(_, head)| head.clone()),
        state,
    }
}

fn obsolete_pr_reason(
    state: &str,
    head: &str,
    target: &crate::merge_decision::Target,
) -> Option<String> {
    let outcome = match state {
        "MERGED" if head == target.head => "merged at the requested head",
        "MERGED" => "merged at a different head",
        _ => return None,
    };
    Some(format!(
        "Obsolete: {} is {outcome} (observed head {head}); no approval effect remains. This does not confirm application of a request.",
        target.pr
    ))
}

#[cfg(test)]
#[test]
fn obsolete_pr_requires_terminal_forge_state() {
    let target = crate::merge_decision::Target {
        pr: "https://github.com/example/project/pull/42".into(),
        head: "old-head".into(),
        language: "en".into(),
    };
    assert!(obsolete_pr_reason("OPEN", "new-head", &target).is_none());
    assert!(obsolete_pr_reason("UNKNOWN", "old-head", &target).is_none());
    assert!(
        obsolete_pr_reason("MERGED", "old-head", &target)
            .unwrap()
            .contains("requested head")
    );
    assert!(
        obsolete_pr_reason("MERGED", "new-head", &target)
            .unwrap()
            .contains("different head")
    );
    assert!(obsolete_pr_reason("CLOSED", "old-head", &target).is_none());
}

#[cfg(test)]
#[tokio::test]
async fn obsolete_approval_needs_original_run_and_unaccepted_source() {
    use crate::{
        ask::{Question, Questions},
        queue::Source,
        run::{RunState, RunStatus},
    };
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let queue = Queue::at(home.join("queue"));
    let mut task = Task::new("work".into(), "work".into(), home.into(), Source::Human);
    task.status = TaskStatus::Done;
    queue.put(&mut task).unwrap();
    let mut run = RunState::new(
        home.into(),
        "main".into(),
        "base".into(),
        "work".into(),
        crate::config::Config::default(),
    );
    run.reserve_under(home).unwrap();
    let mut q = Question::new(
        run.id.clone(),
        crate::land::APPROVAL_NODE.into(),
        "land".into(),
        "Merge?".into(),
        String::new(),
        vec!["merge".into()],
    );
    let target = crate::merge_decision::Target {
        pr: "https://github.com/example/project/pull/42".into(),
        head: "old-head".into(),
        language: "en".into(),
    };
    q.merge_target = Some(target.clone());
    Questions::at(home.join("questions")).put(&mut q).unwrap();
    task.runs.push(run.id.clone());
    queue.put(&mut task).unwrap();
    let mut inquiry = crate::task_chat::live_record(home, &task, &q);
    assert!(approval_target(home, &queue, &inquiry).is_none());
    run.status = RunStatus::Merged;
    run.pr = Some(crate::run::PrRecord {
        url: target.pr.clone(),
        number: 42,
        state: "merged".into(),
        checks: "green".into(),
        round: 1,
        rounds: 1,
        red_at_merge: vec![],
    });
    run.save_under(home).unwrap();
    assert_eq!(
        approval_target(home, &queue, &inquiry),
        Some(ApprovalEvidence {
            target: target.clone(),
            terminal: true,
            successor: None
        })
    );
    let outbox = crate::task_inquiry::Outbox::at(home);
    let id = inquiry.id.clone();
    outbox.enqueue(inquiry.clone()).unwrap();
    retire_obsolete_with(&queue, home, |_, _| async { None })
        .await
        .unwrap();
    let observed = outbox.get(&id).unwrap().decision.unwrap();
    assert_eq!(
        observed.attention(false),
        crate::task_decision::Attention::ReceiptCheck
    );
    assert_ne!(observed.status, crate::task_decision::Status::Resolved);
    retire_obsolete_with(&queue, home, |_, _| async {
        Some(("CLOSED".into(), "old-head".into()))
    })
    .await
    .unwrap();
    let closed = outbox.get(&id).unwrap().decision.unwrap();
    assert_eq!(
        closed.attention(false),
        crate::task_decision::Attention::StaleTarget
    );
    assert!(!closed.source_retired);
    retire_obsolete_with(&queue, home, |_, _| async {
        Some(("OPEN".into(), "old-head".into()))
    })
    .await
    .unwrap();
    let reopened = outbox.get(&id).unwrap().decision.unwrap();
    assert_eq!(
        reopened.attention(false),
        crate::task_decision::Attention::OwnerChoice
    );
    assert!(!reopened.source_retired);
    retire_obsolete_with(&queue, home, |_, _| async {
        Some(("OPEN".into(), "new-head".into()))
    })
    .await
    .unwrap();
    let observed = outbox.get(&id).unwrap().decision.unwrap();
    assert_eq!(
        observed.attention(false),
        crate::task_decision::Attention::StaleTarget
    );
    assert_ne!(observed.status, crate::task_decision::Status::Resolved);
    let claim = outbox.execution_claim(&id).unwrap();
    retire_obsolete_with(&queue, home, |_, _| async {
        Some(("MERGED".into(), "new-head".into()))
    })
    .await
    .unwrap();
    assert_eq!(outbox.get(&id).unwrap().decision.unwrap(), observed);
    drop(claim);
    let question_lock = home.join("questions").join(format!("{id}.lock"));
    let leftover = std::fs::File::create(&question_lock).unwrap();
    retire_obsolete_with(&queue, home, |_, _| async {
        Some(("MERGED".into(), "new-head".into()))
    })
    .await
    .unwrap();
    assert_eq!(outbox.get(&id).unwrap().decision.unwrap(), observed);
    leftover
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
        .unwrap();
    drop(leftover);
    retire_obsolete_with(&Queue::at(home.join("queue")), home, |_, _| async {
        Some(("MERGED".into(), "new-head".into()))
    })
    .await
    .unwrap();
    let retired = outbox.get(&id).unwrap().decision.unwrap();
    assert_eq!(
        retired.closure,
        Some(crate::task_decision::Closure::Obsolete)
    );
    assert!(retired.source_retired);
    assert!(!question_lock.exists());
    assert!(
        Questions::at(home.join("questions"))
            .read_history(&q.id)
            .unwrap()
            .answer
            .is_none()
    );
    let questions = crate::ask::Questions::at(home.join("questions"));
    assert!(
        questions
            .update(&q.id, |q| q
                .answer(crate::ask::Answer::Choice("merge".into())))
            .is_err()
    );
    retire_obsolete_with(&queue, home, |_, _| async {
        panic!("resolved inquiry was queried again")
    })
    .await
    .unwrap();
    assert_eq!(outbox.get(&id).unwrap().decision.unwrap(), retired);
    inquiry
        .decision
        .as_mut()
        .unwrap()
        .accept("decision: merge")
        .unwrap();
    assert_eq!(
        approval_target(home, &queue, &inquiry),
        Some(ApprovalEvidence {
            target: target.clone(),
            terminal: false,
            successor: None
        })
    );
    let replacement = ApprovalEvidence {
        target: target.clone(),
        terminal: false,
        successor: Some(("successor".into(), "new-head".into())),
    };
    assert!(replacement.obsolete_reason("OPEN", "other-head").is_none());
    assert!(replacement.obsolete_reason("UNKNOWN", "new-head").is_none());
    assert!(
        replacement
            .obsolete_reason("OPEN", "new-head")
            .unwrap()
            .contains("successor")
    );
    // A finite high-water pass shares the same PR observation and resumes
    // from disk. One accepted effect and one missing target stay unresolved.
    let mut legacy = None;
    for index in 0..34 {
        let mut source = q.clone();
        source.id = format!("approval-{index:02}");
        if index == 1 {
            source
                .answer(crate::ask::Answer::Choice("merge".into()))
                .unwrap();
            legacy = Some(source.id.clone());
        }
        if index == 33 {
            source.merge_target = None;
        }
        questions.put(&mut source).unwrap();
        let mut record = crate::task_chat::live_record(home, &task, &source);
        if index == 0 {
            record
                .decision
                .as_mut()
                .unwrap()
                .accept("decision: merge")
                .unwrap();
        }
        if index == 1 {
            record
                .decision
                .as_mut()
                .unwrap()
                .fail("historical response has no receipt")
                .unwrap();
        }
        outbox.enqueue(record).unwrap();
    }
    let journal = home.join("notifications/task-chat-migration-v1");
    std::fs::create_dir_all(&journal).unwrap();
    std::fs::write(
        journal.join("state.json"),
        serde_json::to_vec(&serde_json::json!({
            "schema": 1, "pending": [], "sources": [legacy.unwrap()]
        }))
        .unwrap(),
    )
    .unwrap();
    let calls = std::cell::Cell::new(0);
    let observe = |_, _| {
        calls.set(calls.get() + 1);
        async { Some(("MERGED".into(), "old-head".into())) }
    };
    retire_obsolete_with(&queue, home, observe).await.unwrap();
    assert_eq!(calls.get(), 1);
    assert_eq!(
        outbox
            .list_readable()
            .unwrap()
            .0
            .iter()
            .filter(|i| i
                .decision
                .as_ref()
                .is_some_and(|d| d.status != crate::task_decision::Status::Resolved))
            .count(),
        3
    );
    retire_obsolete_with(&Queue::at(home.join("queue")), home, observe)
        .await
        .unwrap();
    assert_eq!(calls.get(), 2);
    let pending = outbox
        .list_readable()
        .unwrap()
        .0
        .into_iter()
        .filter(|i| {
            i.decision
                .as_ref()
                .is_some_and(|d| d.status != crate::task_decision::Status::Resolved)
        })
        .map(|i| i.id)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        pending,
        ["approval-00".into(), "approval-33".into()]
            .into_iter()
            .collect()
    );
    let legacy = questions.read_history("approval-01").unwrap();
    assert_eq!(legacy.resolution().as_deref(), Some("merge"));
    assert!(questions.held_reply("approval-01"));
    assert_eq!(
        outbox.get("approval-01").unwrap().decision.unwrap().closure,
        Some(crate::task_decision::Closure::Obsolete)
    );
}

/// Repair the decision projection from independently durable command receipts.
/// This starts no workers and retries no operation.
pub fn reconcile_decisions(queue: &Queue, home: &Path) -> Result<()> {
    let outbox = crate::task_inquiry::Outbox::at(home);
    let (inquiries, unreadable) = outbox.list_readable()?;
    let mut errors = Vec::new();
    if unreadable != 0 {
        errors.push(format!("{unreadable} unreadable inquiry record(s)"));
    }
    for inquiry in inquiries {
        let id = inquiry.id.clone();
        let task_id = inquiry.task.clone();
        let before = inquiry.decision.clone();
        if let Err(error) = reconcile_inquiry(queue, home, &outbox, inquiry) {
            let message = format!(
                "Decision receipt reconciliation failed: {error:#}. Inspect this inquiry's receipt before retrying."
            );
            tracing::warn!("decision {id}: {message}");
            // Reacquire the consumer fence and compare the entire lifecycle:
            // an intervening retry, receipt or settlement owns its new state.
            if let Ok(_execution) = outbox.execution_claim(&id)
                && let Ok(_claim) = queue.claim(&task_id)
                && let Err(error) = outbox.try_update_decision(&id, |d| {
                    if before.as_ref() != Some(d)
                        || d.status == crate::task_decision::Status::Resolved
                    {
                        return Ok(false);
                    }
                    if d.retry_safe {
                        return d.fail_before_effect(&message);
                    }
                    d.fail(&message)
                })
            {
                tracing::warn!(
                    "decision {id} reconciliation error persistence deferred: {error:#}"
                );
            }
            errors.push(format!("{id}: {message}"));
        }
    }
    ensure!(
        errors.is_empty(),
        "{} decision reconciliation problem(s): {}",
        errors.len(),
        errors.join("; ")
    );
    Ok(())
}

fn reconcile_inquiry(
    queue: &Queue,
    home: &Path,
    outbox: &crate::task_inquiry::Outbox,
    inquiry: crate::task_inquiry::Inquiry,
) -> Result<()> {
    use crate::task_decision::Status;
    let Some(decision) = inquiry.decision else {
        return Ok(());
    };
    if decision.status == Status::Resolved {
        return Ok(());
    }
    let Some(request) = decision.request else {
        return Ok(());
    };
    let Ok(command) = serde_json::from_str::<Operation>(&request) else {
        return Ok(());
    };
    if let Operation::Resume { run } = &command {
        return reconcile_resume_decision(queue, home, outbox, &inquiry.id, run);
    }
    let Ok(_execution) = outbox.execution_claim(&inquiry.id) else {
        return Ok(());
    };
    let Ok(_claim) = queue.claim(&inquiry.task) else {
        return Ok(());
    };
    let current = outbox.get(&inquiry.id)?;
    let Some(decision) = current.decision else {
        return Ok(());
    };
    if decision.status == Status::Resolved || decision.request.as_ref() != Some(&request) {
        return Ok(());
    }
    let task = queue.get(&inquiry.task)?;
    ensure!(task.repo == inquiry.repo, "decision repository changed");
    if let Some(receipt) = task.decision_effects.get(&inquiry.id) {
        ensure!(
            receipt == &request,
            "decision receipt binds another command"
        );
        outbox.update_decision(&inquiry.id, |d| {
            d.applied("exact task command receipt confirmed after restart")
        })?;
        return Ok(());
    }
    let mut pending_external = false;
    let receipt = match command {
        Operation::Abandon { run } => {
            abandonment_receipt(home, &task, &inquiry.id, &run, &request)?
                .then(|| format!("run {run}: exact abandonment receipt committed"))
        }
        Operation::RerunChecks {
            request,
            run,
            head,
            workflows,
        } => {
            let chat = inquiry.delivered_to.as_deref().unwrap_or_default();
            let path = home
                .join("chat-controls")
                .join(chat)
                .join(format!("{request}.json"));
            let state = crate::run::RunState::load_under(&run, home)?;
            let action = serde_json::json!({
                "run": run, "repo": state.repo,
                "pr": state.pr.as_ref().map(|pr| pr.url.as_str()),
                "head": head, "runs": workflows,
            });
            std::fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .filter(|receipt| receipt["status"] == "applied" && receipt["action"] == action)
                .map(|_| format!("chat-controls/{chat}/{request}.json: applied"))
        }
        Operation::MergePr {
            repo,
            number,
            head,
            request,
        } => {
            let action = crate::chat_merge::Request {
                repo,
                number,
                head,
                request,
            };
            let chat = inquiry
                .delivered_to
                .as_deref()
                .context("merge decision has no chat")?;
            let receipt = merge_receipt(home, chat, &action)?;
            pending_external = receipt
                .as_ref()
                .is_some_and(|receipt| receipt["status"] == "pending");
            if let Some(receipt) = &receipt
                && receipt["status"] != "merged"
                && receipt["status"] != "pending"
            {
                outbox.update_decision(&inquiry.id, |d| d.fail(&format!("Merge outcome requires reconciliation: {}. Reuse the same request ID to check only.", receipt["detail"])))?;
            }
            receipt
                .filter(|receipt| receipt["status"] == "merged")
                .map(|receipt| format!("confirmed merge receipt: {}", receipt["detail"]))
        }
        _ => None,
    };
    if let Some(receipt) = receipt {
        outbox.update_decision(&inquiry.id, |d| d.applied(&receipt))?;
    } else if decision.status == Status::InProgress
        && !pending_external
        && outbox
            .get(&inquiry.id)?
            .decision
            .as_ref()
            .is_some_and(|d| d.status == Status::InProgress)
    {
        let talks = Talks::at(home.join("talks"));
        let chat = inquiry
            .delivered_to
            .as_deref()
            .context("executing decision has no chat")?;
        if !talks.turn_held(chat) && !crate::chat_worker::turn_worker_active(&talks, chat) {
            outbox.update_decision(&inquiry.id, |d| d.fail("Execution ended without a confirmed effect receipt. Inspect the operation before retrying; restart did not replay it."))?;
        }
    }
    Ok(())
}

/// Record the owner's choice for a decision from an open standing chat. The
/// chat agent interprets the owner's request directly, a merge included; no
/// quote, consent phrase or task ownership is required. See [`record_decision`].
pub fn decide(
    talks: &Talks,
    home: &Path,
    talk: &str,
    question: &str,
    choice: &str,
) -> Result<crate::ask::Question> {
    authorize(talks, talk, crate::queue::CHAT_NODE)?;
    record_decision(home, question, choice, None)
}

/// Answer an open decision whose answer the machinery consumes
/// ([`crate::task_chat::awaits_decision`]: a merge or release approval, the
/// posting gate, triage, a divergence reconcile, a structured choice action).
/// The question must still be open and `choice` one of its offered choices;
/// the consumer behind it keeps its own state and transition checks.
fn record_decision(
    home: &Path,
    question: &str,
    choice: &str,
    title: Option<&str>,
) -> Result<crate::ask::Question> {
    use crate::ask::{Answer, Questions};
    let questions = Questions::at(home.join("questions"));
    let id = questions.resolve_id(question)?;
    let q = questions.get(&id)?;
    let queue = Queue::at(home.join("queue"));
    let _claims = decision_claims(&queue, &q)?;
    for task in queue.list() {
        if q.run == task.id
            || task.runs.contains(&q.run)
            || q.routed_task.as_deref() == Some(&task.id)
        {
            ensure!(
                !task.stale_question(&q),
                "question predates task repository reassignment; inspect the current task and release it for fresh execution"
            );
        }
    }
    ensure!(
        crate::task_chat::awaits_decision(&q),
        "question {} is not a decision the machinery waits on; answer it with `magi answer`",
        q.short()
    );
    let (q, ()) = questions.update(&q.id, |r| {
        if crate::task_chat::saved_reply_requires_confirmation(home, r) {
            ensure!(
                crate::task_inquiry::Outbox::at(home)
                    .get(&r.id)?
                    .decision
                    .is_some_and(
                        |decision| decision.status != crate::task_decision::Status::Resolved
                    ),
                "saved decision is settled; no effect remains necessary"
            );
            r.status = crate::ask::QuestionStatus::Open;
            r.answer = None;
            r.answered_at = None;
            r.answer_authority = None;
        }
        ensure!(
            r.status.open(),
            "question {} is already {}",
            r.short(),
            r.status.as_str()
        );
        let reply = r.resolve_reply(choice)?.to_owned();
        ensure!(
            crate::land::approval(Some(&reply)) != crate::land::Approval::Merge || r.merge_target.is_some()
                || !(r.node == crate::land::APPROVAL_NODE || (r.node == crate::bump::NOTICE_NODE && r.seat == "release-watch")),
            "approval has no recorded PR/head; recover its target or discuss a non-merge operation in chat"
        );
        let replacement =
            r.node == crate::github_text::ASK_NODE && reply == crate::github_text::USE_MY_TEXT;
        ensure!(
            replacement || title.is_none(),
            "--title is only valid for a publication decision's `use my text` choice"
        );
        let title = if replacement {
            let title =
                title.context("use my text needs --title with the literal replacement title")?;
            ensure!(
                !title.trim().is_empty(),
                "replacement title must not be empty"
            );
            Some(title.to_owned())
        } else {
            None
        };
        let answer = if r.free_text() {
            Answer::Text(reply)
        } else {
            Answer::Choice(reply)
        };
        r.publication_title = title;
        r.answer(answer)?;
        Ok(())
    })?;
    Ok(q)
}

/// Fence idle built-in triage answers with grant admission and worker writes.
/// Live drivers must remain answerable (grant admission refuses them). Other
/// question consumers keep their own claims, including synchronous dismissal.
/// Every grant also rechecks answered-but-unsettled effects before acceptance.
pub(crate) fn decision_claims(
    queue: &Queue,
    q: &crate::ask::Question,
) -> Result<Vec<crate::queue::Claim>> {
    let mut owners: Vec<_> = queue
        .list()
        .into_iter()
        .filter(|task| {
            q.run == task.id
                || task.runs.contains(&q.run)
                || q.routed_task.as_deref() == Some(&task.id)
        })
        .map(|task| task.id)
        .collect();
    owners.sort();
    let mut claims = Vec::new();
    if matches!(
        q.node.as_str(),
        crate::triage::NODE | crate::triage::DEPS_NODE
    ) {
        for id in &owners {
            if queue.get(id)?.status != TaskStatus::Running {
                claims.push(queue.claim(id)?);
            }
        }
    }
    for id in owners {
        ensure!(
            !crate::repair_budget::reconcile::superseded_question(&queue.get(&id)?, q),
            "question was superseded by explicit repair receipt recovery; inspect the reconciliation receipt"
        );
    }
    Ok(claims)
}

/// The conversation this process speaks for, or why it may not act.
pub fn authorize(talks: &Talks, run: &str, node: &str) -> Result<Talk> {
    if node != crate::queue::CHAT_NODE || run.trim().is_empty() {
        bail!("task control requires MAGI_NODE=chat and MAGI_RUN from a standing chat");
    }
    let talk = talks.get(run)?;
    if talk.id != run || !talk.status.open() {
        bail!("task control requires the exact id of an open conversation");
    }
    Ok(talk)
}

/// The task that recorded `run` (a full run id).
fn run_task(queue: &Queue, run: &str) -> Result<Task> {
    ensure!(
        crate::run::is_run_id(run),
        "an execution command needs the full run id"
    );
    queue
        .list()
        .into_iter()
        .find(|t| t.runs.iter().any(|r| r == run))
        .with_context(|| format!("run {run} belongs to no task"))
}

/// Claim a task from a full or unambiguous-prefix id and read it under the
/// claim, never from a lookup made before it.
fn claimed(queue: &Queue, reference: &str) -> Result<(crate::queue::Claim, Task)> {
    let id = queue.resolve_id(reference)?;
    let claim = queue
        .claim(&id)
        .with_context(|| format!("task {id} is claimed by a running daemon"))?;
    let task = queue.get(&id)?;
    Ok((claim, task))
}

fn claimed_for_chat(
    queue: &Queue,
    reference: &str,
    talks: &Talks,
    chat: &str,
) -> Result<(crate::queue::Claim, Task)> {
    let claimed = claimed(queue, reference)?;
    if let crate::chat_goal::Source::Goal { id, generation } = crate::chat_goal::current_source() {
        let talk = talks.get(chat)?;
        let goal = talk
            .goals
            .iter()
            .find(|goal| goal.id == id)
            .context("unknown goal")?;
        goal.admit(generation)?;
        let task = &claimed.1;
        ensure!(
            goal.tasks.contains(&task.id),
            "effect targets a task outside this goal"
        );
        crate::chat_goal::require_repo(
            "task",
            &task.id,
            &task.repo,
            goal.effective_repo(&talk.repo),
        )?;
    }
    Ok(claimed)
}

fn check_hold_release(task: &Task, operation: &str) -> Result<()> {
    match task.status {
        TaskStatus::Queued
        | TaskStatus::Held
        | TaskStatus::Failed
        | TaskStatus::Blocked
        | TaskStatus::Parked => Ok(()),
        TaskStatus::Done => bail!(
            "cannot {operation} task {} (done): completed work must not be restarted; create a new task instead",
            task.id
        ),
        TaskStatus::Running => bail!(
            "cannot {operation} task {} (running): its run may still be active; use resume or abandon for the existing run instead",
            task.id
        ),
    }
}

/// Mark a task complete as a terminal caller, using the audited close transition.
pub async fn done(
    queue: &Queue,
    home: &Path,
    reference: &str,
    reason: Option<String>,
    discard: bool,
) -> Result<Task> {
    crate::task_completion::close(
        queue,
        home,
        reference,
        crate::queue::CompletionActor::Cli,
        reason,
        discard,
    )
    .await
}

/// Change priority under the same claim and state check as the terminal route.
pub fn set_priority(queue: &Queue, reference: &str, priority: i32) -> Result<Task> {
    priority_claimed(queue, claimed(queue, reference)?, priority)
}

fn priority_claimed(
    queue: &Queue,
    (_claim, mut task): (crate::queue::Claim, Task),
    priority: i32,
) -> Result<Task> {
    task.set_priority(priority)?;
    queue.put(&mut task)?;
    Ok(task)
}

/// Hold a task for the owner.
pub fn hold(queue: &Queue, reference: &str, reason: &str) -> Result<Task> {
    hold_claimed(queue, claimed(queue, reference)?, reason)
}

fn hold_claimed(
    queue: &Queue,
    (_claim, mut task): (crate::queue::Claim, Task),
    reason: &str,
) -> Result<Task> {
    check_hold_release(&task, "hold")?;
    let reason = reason.trim();
    task.hold_manual((!reason.is_empty()).then(|| reason.to_owned()));
    queue.put(&mut task)?;
    Ok(task)
}

/// Release a task (the same transition as `magi task release`: the attempt
/// count restarts, the history stays). An operator hold is released too: the
/// owner asked for it.
pub fn release(queue: &Queue, reference: &str) -> Result<Task> {
    release_claimed(queue, claimed(queue, reference)?)
}

fn release_claimed(queue: &Queue, (_claim, mut task): (crate::queue::Claim, Task)) -> Result<Task> {
    check_hold_release(&task, "release")?;
    crate::base_sync_recovery::ensure_generic_release(queue, &task)?;
    let run = task.execution_runs().last().cloned();
    let preserved = match run {
        Some(run) => crate::repair_budget::queue_resumption(queue, &mut task, &run)?,
        None => false,
    };
    if !preserved {
        task.release_operator("chat", None);
    }
    queue.put(&mut task)?;
    Ok(task)
}

/// Change a queued or held task's instruction and queue it again, in one
/// save under one claim. Only what [`Task::edit`] allows can be retried; the
/// attempt count follows [`Task::release`] (restarts), while runs, passes and
/// the resumption history are kept.
pub fn retry(
    queue: &Queue,
    reference: &str,
    title: Option<String>,
    instruction: &str,
) -> Result<Task> {
    retry_claimed(queue, claimed(queue, reference)?, title, instruction)
}

fn retry_claimed(
    queue: &Queue,
    (_claim, mut task): (crate::queue::Claim, Task),
    title: Option<String>,
    instruction: &str,
) -> Result<Task> {
    ensure!(
        !instruction.trim().is_empty(),
        "the new instruction is empty"
    );
    if let Some(state) = crate::base_sync_recovery::held_run(queue, &task)
        && state
            .base_sync_recovery
            .stop
            .as_ref()
            .is_some_and(|stop| stop.kind == crate::base_sync_recovery::StopKind::Conflict)
    {
        anyhow::bail!(
            "retry cannot authorize editing a retained base-sync stop. {}",
            state.base_sync_next_action()
        );
    }
    crate::base_sync_recovery::ensure_generic_release(queue, &task)?;
    let title = title.unwrap_or_else(|| crate::queue::title_from(instruction, 72));
    task.edit(title, instruction.to_owned())?;
    task.release_operator("chat", None);
    queue.put(&mut task)?;
    Ok(task)
}

/// Resume a stopped, blocked or parked run (its task's latest). Only queues
/// the pinned resume; returns the owning task.
pub fn resume(queue: &Queue, home: &Path, run: &str) -> Result<Task> {
    let task = run_task(queue, run)?;
    ensure!(
        task.execution_runs().last().map(String::as_str) == Some(run),
        "only the task's latest run can be resumed"
    );
    crate::resume::validate(home, run)?;
    ensure!(
        crate::resume::pin_queued(queue, run, None, None)?,
        "no queued task owns run {run}"
    );
    queue.get(&task.id)
}

// These reads and input checks cannot start an effect. Keep them shared by
// decision acceptance and execution so invalid input never pins a new request.
fn rerun_preflight(
    queue: &Queue,
    home: &Path,
    run: &str,
    request: &str,
) -> Result<crate::run::RunState> {
    run_task(queue, run)?;
    let state = crate::run::RunState::load_under(run, home)?;
    ensure!(state.pr.is_some(), "the run recorded no pull request");
    ensure!(
        crate::ask::valid_asset_name(request),
        "request must be a safe filename of at most 64 bytes"
    );
    Ok(state)
}

/// チャットのリクエスト単位で受付記録を残し、共通遷移でチェックを再実行する。
pub async fn rerun_checks(
    queue: &Queue,
    home: &Path,
    talk: &str,
    run: &str,
    request: &str,
    head: &str,
    workflows: &[String],
) -> Result<Vec<String>> {
    let state = rerun_preflight(queue, home, run, request).map_err(BeforeEffect)?;
    let dir = home.join("chat-controls").join(talk);
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{request}.lock")))?;
    crate::pr_head::try_lock_file(&lock).map_err(|error| BeforeEffect(error.into()))?;
    let path = dir.join(format!("{request}.json"));
    let pr = &state
        .pr
        .as_ref()
        .context("the run recorded no pull request")?
        .url;
    let action = serde_json::json!({
        "run": run, "repo": state.repo, "pr": pr, "head": head, "runs": workflows
    });
    if path.exists() {
        let prior: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        if prior["action"] != action {
            return Err(BeforeEffect(anyhow::anyhow!(
                "request ID already binds a different operation"
            ))
            .into());
        }
        ensure!(
            prior["status"] == "applied",
            "previous request has an uncertain result; inspect its receipt before a new request"
        );
        return Ok(workflows.to_vec());
    }
    let record = |status: &str| -> Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(
            &tmp,
            serde_json::to_vec(&serde_json::json!({
                "action": action, "status": status
            }))?,
        )?;
        std::fs::rename(tmp, &path)?;
        Ok(())
    };
    let operation = format!("chat:{talk}:{request}");
    let started = std::sync::atomic::AtomicBool::new(false);
    crate::daemon::rerun_checks_once(home, &operation, &state.repo, pr, head, workflows, || {
        // Once a receipt exists, failure must remain uncertain even if the
        // external command has not returned yet.
        started.store(true, std::sync::atomic::Ordering::SeqCst);
        record("started")
    })
    .await
    .map_err(|error| {
        if started.load(std::sync::atomic::Ordering::SeqCst) {
            error
        } else {
            anyhow::Error::new(BeforeEffect(error))
        }
    })?;
    record("applied")?;
    Ok(workflows.to_vec())
}

/// Abandon a recorded run whose driver is proven gone. No confirmation phrase
/// is needed; an unknown or live driver is refused by
/// [`crate::driver::abandon_proven_dead`], so a working driver is never broken.
pub fn abandon(queue: &Queue, home: &Path, run: &str) -> Result<()> {
    run_task(queue, run)?;
    crate::driver::abandon_proven_dead(home, run)
}

/// One line a person or agent can read after a successful command.
pub fn describe(task: &Task, what: &str) -> String {
    let status = match task.status {
        TaskStatus::Queued => "queued",
        _ => task.status.as_str(),
    };
    format!("{what} {} {} ({status})", task.short(), task.title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Source;
    use jiff::Timestamp;

    fn talk(talks: &Talks, id: &str) -> Talk {
        let mut t: Talk = serde_json::from_value(serde_json::json!({
            "schema":1,"id":id,"repo":".","agent":"worker","status":"open","turns":[],
            "created_at":Timestamp::now(),"updated_at":Timestamp::now(),
            "seat":crate::agent::SeatState::new("talk","worker",1)
        }))
        .unwrap();
        talks.put(&mut t).unwrap();
        t
    }

    fn filed(queue: &Queue, talk: &str, text: &str) -> Task {
        let mut t = Task::new(
            text.into(),
            text.into(),
            ".".into(),
            Source::Agent {
                run: talk.into(),
                node: crate::queue::CHAT_NODE.into(),
            },
        );
        queue.put(&mut t).unwrap();
        t
    }

    #[tokio::test]
    async fn bulk_settlement_requires_an_owner_turn_and_only_closes_stale_unanswered_decisions() {
        use crate::chat_goal::Source as TurnSource;
        use crate::task_decision::{Closure, Status};
        use crate::task_inquiry::HistoryResolution;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let talks = Talks::at(home.join("talks"));
        let queue = Queue::at(home.join("queue"));
        let caller = talk(&talks, "owner-chat");
        let mut other = talk(&talks, "old-chat");
        crate::talk::close(&mut other, &talks).unwrap();
        let mut done = filed(&queue, &other.id, "done");
        done.status = TaskStatus::Done;
        queue.put(&mut done).unwrap();
        let live = filed(&queue, &other.id, "live");
        let mut missing = live.clone();
        missing.id = "missing-task".into();
        let mut corrupt = live.clone();
        corrupt.id = "corrupt-task".into();
        std::fs::write(queue.path_of(&corrupt.id), b"{").unwrap();

        let outbox = crate::task_inquiry::Outbox::at(home);
        let templates = crate::task_inquiry::Outbox::at(&home.join("templates"));
        let file = |task: &Task, id: &str| {
            let mut inquiry = templates.file(task, None, "test".into(), id, "").unwrap();
            inquiry.id = id.into();
            inquiry.delivered_to = Some(other.id.clone());
            outbox
                .reclassify_history(inquiry.clone(), HistoryResolution::Retired)
                .unwrap();
            inquiry
        };
        let finished = file(&done, "finished");
        let absent = file(&missing, "absent");
        let active = file(&live, "active");
        let unreadable = file(&corrupt, "unreadable");
        let accepted = file(&done, "accepted");
        outbox
            .update_decision(&accepted.id, |d| d.accept("existing operation"))
            .unwrap();
        let busy = file(&done, "busy");
        let claim = outbox.execution_claim(&busy.id).unwrap();
        let _active_claim = queue.claim(&live.id).unwrap();

        let operation = || Operation::SettleStaleDecisions {
            reason: "owner no longer needs these decisions".into(),
        };
        let run =
            |source| execute_authenticated(&queue, home, &talks, &caller.id, source, operation());
        for source in [TurnSource::Automatic, TurnSource::External] {
            assert!(run(source).await.is_err());
            assert_eq!(
                outbox.get(&finished.id).unwrap().decision.unwrap().status,
                Status::AwaitingOwner
            );
        }
        let result = run(TurnSource::Input { turn: 0 }).await.unwrap();
        assert!(result.contains("Closed 2 stale decisions; 2 could not be checked"));
        for inquiry in [&finished, &absent] {
            let current = outbox.get(&inquiry.id).unwrap();
            assert_eq!(current.delivered_to.as_deref(), Some(other.id.as_str()));
            let decision = current.decision.unwrap();
            assert_eq!(decision.closure, Some(Closure::Obsolete));
            assert!(decision.source_retired);
            assert!(decision.request.is_none());
        }
        for inquiry in [&active, &unreadable, &busy] {
            assert_eq!(outbox.get(&inquiry.id).unwrap(), *inquiry);
        }
        assert_eq!(
            outbox.get(&accepted.id).unwrap().decision.unwrap().status,
            Status::Queued
        );
        assert_eq!(queue.get(&done.id).unwrap().status, TaskStatus::Done);
        assert!(!talks.get(&other.id).unwrap().status.open());
        assert!(result.contains("busy:"));
        assert!(result.contains("unreadable:"));
        drop(claim);
        assert!(
            run(TurnSource::Input { turn: 0 })
                .await
                .unwrap()
                .contains("Closed 1 stale decision")
        );
        assert!(
            run(TurnSource::Input { turn: 0 })
                .await
                .unwrap()
                .contains("Closed 0 stale decisions")
        );

        let more: Vec<_> = (0..20)
            .map(|i| file(&done, &format!("extra-{i:02}")))
            .collect();
        let result = run(TurnSource::Input { turn: 0 }).await.unwrap();
        assert!(result.contains("Closed 20 stale decisions"));
        assert!(result.contains("4 additional closures"));
        assert!(!result.contains("extra-19"));
        for inquiry in more {
            assert_eq!(
                outbox.get(&inquiry.id).unwrap().decision.unwrap().status,
                Status::Resolved
            );
        }
    }

    #[test]
    fn bulk_settlement_preserves_the_release_watchers_current_approval() {
        use crate::{
            ask::{Question, Questions},
            release_watch::{HOLD, WatchState},
            task_decision::Status,
            task_inquiry::Outbox,
        };

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let queue = Queue::at(home.join("queue"));
        let talks = Talks::at(home.join("talks"));
        let caller = talk(&talks, "owner-chat");
        let mut task = filed(&queue, &caller.id, "released");
        task.status = TaskStatus::Done;
        let run = "release-origin";
        task.runs.push(run.into());
        queue.put(&mut task).unwrap();

        let questions = Questions::at(home.join("questions"));
        let outbox = Outbox::at(home);
        let approval = || {
            let mut q = Question::new(
                String::new(),
                crate::bump::NOTICE_NODE.into(),
                "release-watch".into(),
                "Release approval".into(),
                String::new(),
                vec![crate::land::APPROVE.into(), HOLD.into()],
            );
            questions.put(&mut q).unwrap();
            outbox
                .enqueue(crate::task_chat::live_record(home, &task, &q))
                .unwrap();
            q.id
        };
        let active = approval();
        let unlinked = approval();
        let watches = home.join("release-watch");
        std::fs::create_dir(&watches).unwrap();
        let state_path = watches.join(format!(
            "{}.json",
            crate::notices::id_of("example/project#42")
        ));
        std::fs::write(&state_path, b"{").unwrap();
        let settle = || outbox.settle_stale(&queue, "obsolete decisions");
        assert!(settle().unwrap().contains("Closed 0 stale decisions; 2"));
        std::fs::write(
            state_path,
            serde_json::to_vec(&WatchState {
                local: true,
                run: Some(run.into()),
                question: Some(active.clone()),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        assert!(settle().unwrap().contains("Closed 1 stale decision"));
        assert_eq!(
            outbox.get(&unlinked).unwrap().decision.unwrap().status,
            Status::Resolved
        );
        assert_eq!(
            outbox.get(&active).unwrap().decision.unwrap().status,
            Status::AwaitingOwner
        );
        decide(&talks, home, &caller.id, &active, HOLD).unwrap();
        assert_eq!(
            questions
                .get_for_effects(&active)
                .unwrap()
                .resolution()
                .as_deref(),
            Some(HOLD)
        );
    }

    #[test]
    fn bulk_settlement_serializes_with_legacy_source_answers() {
        use crate::{
            ask::{Answer, Question, Questions},
            task_inquiry::Outbox,
        };

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let queue = Queue::at(home.join("queue"));
        let talks = Talks::at(home.join("talks"));
        let caller = talk(&talks, "owner-chat");
        let mut task = filed(&queue, "other-chat", "finished");
        task.status = TaskStatus::Done;
        queue.put(&mut task).unwrap();
        let outbox = Outbox::at(home);
        let questions = Questions::at(home.join("questions"));
        let file = || {
            let mut q = Question::new(
                task.id.clone(),
                crate::reconcile::NODE.into(),
                crate::reconcile::SEAT.into(),
                "Continue?".into(),
                String::new(),
                vec!["hold".into()],
            );
            questions.put(&mut q).unwrap();
            outbox
                .enqueue(crate::task_chat::live_record(home, &task, &q))
                .unwrap();
            q.id
        };
        let answer_first = file();
        let retire_first = file();
        let settle = || outbox.settle_stale(&queue, "obsolete decisions");

        questions
            .update(&answer_first, |q| {
                q.answer(Answer::Choice("hold".into()))?;
                let result = settle()?;
                assert!(result.contains("Closed 1 stale decisions; 1"), "{result}");
                assert!(result.contains(&format!("{answer_first}:")));
                Ok(())
            })
            .unwrap();

        assert!(settle().unwrap().contains("Closed 0 stale decisions"));
        assert_eq!(
            questions
                .get_for_effects(&answer_first)
                .unwrap()
                .resolution()
                .as_deref(),
            Some("hold")
        );
        let error = decide(&talks, home, &caller.id, &retire_first, "hold").unwrap_err();
        assert!(error.to_string().contains("approval target is obsolete"));
        assert!(
            questions
                .read_history(&retire_first)
                .unwrap()
                .answer
                .is_none()
        );
    }

    #[tokio::test]
    async fn direct_chat_completion_supersedes_the_earlier_blocked_run() {
        use crate::run::{RunState, RunStatus};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let talks = Talks::at(home.join("talks"));
        let queue = Queue::at(home.join("queue"));
        let talk = talk(&talks, "talk-a");
        let mut task = filed(&queue, &talk.id, "deliver");
        for status in [RunStatus::Blocked, RunStatus::Merged] {
            let mut run = RunState::new(
                task.repo.clone(),
                "main".into(),
                "base".into(),
                task.instruction.clone(),
                crate::config::Config::default(),
            );
            run.status = status;
            if status == RunStatus::Merged {
                run.merge = Some(crate::run::MergeOutcome {
                    mode: crate::config::MergeMode::Pr,
                    ok: true,
                    detail: "merged".into(),
                    empty: false,
                });
            }
            run.driver_exited = true;
            run.reserve_under(home).unwrap();
            task.link_run(&run.id);
        }
        queue.put(&mut task).unwrap();
        execute(
            &queue,
            home,
            &talks,
            &talk.id,
            Operation::Done {
                task: task.id.clone(),
                reason: None,
                result: None,
                discard: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            RunState::load_under(&task.runs[0], home).unwrap().status,
            RunStatus::Superseded
        );
    }

    #[test]
    fn ownerless_import_reconciliation_requires_effect_evidence_not_saved_consent() {
        use crate::ask::{Answer, Question, Questions};
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let queue = Queue::at(home.join("queue"));
        let talks = Talks::at(home.join("talks"));
        let questions = Questions::at(home.join("questions"));
        let mut q = Question::new(
            String::new(),
            crate::bump::NOTICE_NODE.into(),
            "release-watch".into(),
            "Historical release hold".into(),
            String::new(),
            vec!["hold".into()],
        );
        q.answer(Answer::Choice("hold".into())).unwrap();
        q.answer_delivered = true;
        questions.put(&mut q).unwrap();
        let source = std::fs::read(questions.path_of(&q.id)).unwrap();
        crate::task_chat::sweep(&queue, &talks, &questions, home);
        assert!(reconcile_task_decision(&queue, home, "authorized-chat", &q.id).is_err());
        let outbox = crate::task_inquiry::Outbox::at(home);
        assert_eq!(
            outbox.get(&q.id).unwrap().decision.unwrap().status,
            crate::task_decision::Status::RetryNeeded
        );
        let dir = home.join("release-watch-receipts");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{}.json", q.id)),
            serde_json::to_vec(&crate::release_watch::WatchState {
                applied: vec![q.id.clone()],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        for _ in 0..2 {
            reconcile_task_decision(&queue, home, "authorized-chat", &q.id).unwrap();
        }
        let decision = outbox.get(&q.id).unwrap().decision.unwrap();
        assert_eq!(decision.status, crate::task_decision::Status::Resolved);
        assert!(decision.request.is_none());
        assert!(decision.source_answer_at.is_none());
        assert_eq!(std::fs::read(questions.path_of(&q.id)).unwrap(), source);
        assert!(queue.list().is_empty());
        assert!(talks.list().is_empty());
    }

    #[test]
    fn receipt_reconciliation_error_is_visible_after_restart() {
        use crate::task_decision::{Attention, Status};
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let queue = Queue::at(home.join("queue"));
        let task = filed(&queue, "talk-a", "work");
        let outbox = crate::task_inquiry::Outbox::at(home);
        let inquiry = outbox
            .file(&task, None, "merge".into(), "Merge?", "")
            .unwrap();
        let request = serde_json::to_string(&Operation::MergePr {
            repo: "example/project".into(),
            number: 42,
            head: "head".into(),
            request: "request-a".into(),
        })
        .unwrap();
        outbox
            .update_decision(&inquiry.id, |d| {
                d.accept(&request)?;
                d.start()
            })
            .unwrap();
        // No delivered chat: receipt ownership cannot be established.
        assert!(reconcile_decisions(&queue, home).is_err());
        let failed = outbox.get(&inquiry.id).unwrap().decision.unwrap();
        assert_eq!(failed.status, Status::RetryNeeded);
        assert_eq!(failed.attention(false), Attention::ReceiptCheck);
        assert!(
            failed
                .error
                .as_deref()
                .unwrap()
                .contains("merge decision has no chat")
        );
        assert_eq!(failed.request.as_deref(), Some(request.as_str()));
        assert!(!failed.retry_safe);
        assert!(reconcile_decisions(&queue, home).is_err());
        assert_eq!(outbox.get(&inquiry.id).unwrap().decision.unwrap(), failed);
    }

    #[test]
    fn resume_recovery_waits_for_the_inquiry_publisher() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        let mut task = filed(&queue, "talk-a", "work");
        let mut state = crate::run::RunState::new(
            task.repo.clone(),
            "main".into(),
            "base".into(),
            "work".into(),
            crate::config::Config::default(),
        );
        state.status = crate::run::RunStatus::Blocked;
        state.driver_exited = true;
        state.save_under(tmp.path()).unwrap();
        task.runs.push(state.id.clone());
        queue.put(&mut task).unwrap();
        let outbox = crate::task_inquiry::Outbox::at(tmp.path());
        let inquiry = outbox
            .file(
                &task,
                Some(state.id.clone()),
                "resume".into(),
                "Resume?",
                "",
            )
            .unwrap();
        let request = serde_json::to_string(&Operation::Resume {
            run: state.id.clone(),
        })
        .unwrap();
        outbox
            .update_decision(&inquiry.id, |d| {
                d.accept(&request)?;
                d.start()
            })
            .unwrap();
        let before = outbox.get(&inquiry.id).unwrap().decision.unwrap();
        let publisher = outbox.execution_claim(&inquiry.id).unwrap();
        reconcile_decisions(&queue, tmp.path()).unwrap();
        assert_eq!(outbox.get(&inquiry.id).unwrap().decision.unwrap(), before);
        drop(publisher);
        reconcile_decisions(&queue, tmp.path()).unwrap();
        let recovered = outbox.get(&inquiry.id).unwrap().decision.unwrap();
        assert_eq!(recovered.status, crate::task_decision::Status::RetryNeeded);
        assert!(recovered.retry_safe);
    }

    #[tokio::test]
    async fn resume_receipt_matches_checkout_root_not_filing_directory() {
        use crate::task_decision::Status;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let repo = home.join("checkout");
        let subdir = repo.join("src");
        let foreign = home.join("foreign");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir(&foreign).unwrap();
        for checkout in [&repo, &foreign] {
            crate::git::git(checkout, &["init", "-q"]).await.unwrap();
        }
        let queue = Queue::at(home.join("queue"));
        let mut task = Task::new("work".into(), "work".into(), subdir, Source::Human);
        let mut state = crate::run::RunState::new(
            repo,
            "main".into(),
            "base".into(),
            "work".into(),
            crate::config::Config::default(),
        );
        state.reserve_under(home).unwrap();
        task.runs.push(state.id.clone());
        queue.put(&mut task).unwrap();
        let outbox = crate::task_inquiry::Outbox::at(home);
        let inquiry = outbox
            .file(
                &task,
                Some(state.id.clone()),
                "resume".into(),
                "Resume?",
                "",
            )
            .unwrap();
        let request = serde_json::to_string(&Operation::Resume {
            run: state.id.clone(),
        })
        .unwrap();
        outbox
            .update_decision(&inquiry.id, |d| {
                d.accept(&request)?;
                d.start()
            })
            .unwrap();
        task.dispatched_resumes
            .insert(inquiry.id.clone(), state.id.clone());
        queue.put(&mut task).unwrap();
        reconcile_decisions(&queue, home).unwrap();
        assert_eq!(
            outbox.get(&inquiry.id).unwrap().decision.unwrap().status,
            Status::InProgress
        );

        state.carry_dispatched_resumes(&task);
        state.begin_pass();
        state.save_under(home).unwrap();
        let mut reassigned = task.clone();
        reassigned.repo = foreign;
        assert!(resume_started(home, &reassigned, &inquiry.id, &state.id).is_err());
        reconcile_decisions(&queue, home).unwrap();
        assert_eq!(
            outbox.get(&inquiry.id).unwrap().decision.unwrap().status,
            Status::Resolved
        );
    }

    #[test]
    fn only_the_chat_seat_of_an_open_talk_is_authorized() {
        let tmp = tempfile::tempdir().unwrap();
        let talks = Talks::at(tmp.path().join("talks"));
        let t = talk(&talks, "talk-a");
        assert!(authorize(&talks, &t.id, "chat").is_ok());
        assert!(authorize(&talks, &t.id, "deputy").is_err());
        assert!(authorize(&talks, &t.id, "").is_err());
        assert!(authorize(&talks, "", "chat").is_err());
        assert!(
            authorize(&talks, "talk-", "chat").is_err(),
            "prefix is not an id"
        );
    }

    #[test]
    fn tasks_of_any_origin_are_controlled_on_request() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        let theirs = filed(&queue, "talk-b", "theirs");
        let mut hand = Task::new("h".into(), "h".into(), ".".into(), Source::Human);
        hand.hold_manual(Some("operator".into()));
        queue.put(&mut hand).unwrap();
        // Another chat's task and an operator-held human task are the owner's
        // work too: the request goes through without any ownership scope.
        assert_eq!(
            hold(&queue, &theirs.id, "wait").unwrap().status,
            TaskStatus::Held
        );
        assert_eq!(
            release(&queue, &hand.id).unwrap().status,
            TaskStatus::Queued
        );
        let again = retry(&queue, &theirs.id, None, "new").unwrap();
        assert_eq!(again.instruction, "new");
        assert_eq!(again.status, TaskStatus::Queued);
    }

    #[test]
    fn hold_then_release_keeps_history_and_restarts_attempts() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        let mut t = filed(&queue, "talk-a", "work");
        t.attempts = 3;
        t.runs.push("20260101-000000-aaaa".into());
        queue.put(&mut t).unwrap();
        let held = hold(&queue, &t.id, "owner asked").unwrap();
        assert_eq!(held.status, TaskStatus::Held);
        assert_eq!(held.hold_reason.as_deref(), Some("owner asked"));
        let back = release(&queue, &t.id).unwrap();
        assert_eq!(back.status, TaskStatus::Queued);
        assert_eq!(back.attempts, 0);
        assert_eq!(back.runs, t.runs);
        assert!(back.resumption.is_some());
    }

    #[test]
    fn hold_and_release_refuse_done_and_running_without_saving() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        for status in [TaskStatus::Done, TaskStatus::Running] {
            let mut t = filed(&queue, "talk-a", "work");
            t.start("20260101-000000-aaaa".into());
            if status == TaskStatus::Done {
                t.succeed(crate::queue::CompletionContext::new(
                    crate::queue::CompletionActor::Cli,
                    None,
                    tmp.path(),
                    &t,
                ));
            }
            queue.put(&mut t).unwrap();
            let before = std::fs::read(queue.path_of(&t.id)).unwrap();
            for operation in ["hold", "release"] {
                let error = if operation == "hold" {
                    hold(&queue, &t.id, "owner asked")
                } else {
                    release(&queue, &t.id)
                }
                .unwrap_err()
                .to_string();
                assert!(error.contains(operation), "{error}");
                assert!(error.contains(&t.id), "{error}");
                assert!(error.contains(status.as_str()), "{error}");
                let guidance = if status == TaskStatus::Done {
                    "create a new task"
                } else {
                    "use resume or abandon"
                };
                assert!(error.contains(guidance), "{error}");
                assert_eq!(std::fs::read(queue.path_of(&t.id)).unwrap(), before);
            }
        }
    }

    #[test]
    fn hold_and_release_allow_unfinished_inactive_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        for status in [
            TaskStatus::Queued,
            TaskStatus::Held,
            TaskStatus::Failed,
            TaskStatus::Blocked,
            TaskStatus::Parked,
        ] {
            for operation in ["hold", "release"] {
                let mut t = filed(&queue, "talk-a", "work");
                t.status = status;
                t.hold_reason = Some("old reason".into());
                t.attempts = 3;
                t.runs.push("20260101-000000-aaaa".into());
                queue.put(&mut t).unwrap();
                let changed = if operation == "hold" {
                    let held = hold(&queue, &t.id, " new reason ").unwrap();
                    assert_eq!(held.status, TaskStatus::Held);
                    assert_eq!(held.hold_reason.as_deref(), Some("new reason"));
                    assert_eq!(held.attempts, t.attempts);
                    held
                } else {
                    let released = release(&queue, &t.id).unwrap();
                    assert_eq!(released.status, TaskStatus::Queued);
                    assert_eq!(released.attempts, 0);
                    assert_eq!(released.resumption.as_ref().unwrap().source, "chat");
                    released
                };
                assert_eq!(changed.runs, t.runs);
                assert_eq!(queue.get(&t.id).unwrap().status, changed.status);
            }
        }
    }

    #[test]
    fn retry_edits_and_requeues_in_one_save() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        let mut t = filed(&queue, "talk-a", "old text");
        t.runs.push("20260101-000000-aaaa".into());
        t.attempts = 2;
        t.hold_manual(Some("stopped".into()));
        queue.put(&mut t).unwrap();
        let again = retry(&queue, &t.id, None, "new text").unwrap();
        assert_eq!(again.instruction, "new text");
        assert_eq!(again.status, TaskStatus::Queued);
        assert_eq!(again.attempts, 0);
        assert_eq!(again.runs, t.runs, "run history is kept");
        assert_eq!(again.resumption.as_ref().unwrap().source, "chat");
        assert_eq!(again.resumption.as_ref().unwrap().instruction, "new text");
        // A running task cannot be edited: nothing is changed.
        let mut running = filed(&queue, "talk-a", "busy");
        running.start("20260101-000000-bbbb".into());
        queue.put(&mut running).unwrap();
        assert!(retry(&queue, &running.id, None, "x").is_err());
        assert_eq!(queue.get(&running.id).unwrap().instruction, "busy");
        assert!(retry(&queue, &t.id, None, "  ").is_err());
    }

    #[test]
    fn execution_commands_need_the_full_id_of_a_recorded_run() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        let mut t = filed(&queue, "talk-b", "work");
        t.runs.push("20260101-000000-aaaa".into());
        queue.put(&mut t).unwrap();
        assert_eq!(
            run_task(&queue, "20260101-000000-aaaa").unwrap().id,
            t.id,
            "any chat may address another chat's run"
        );
        assert!(run_task(&queue, "aaaa").is_err());
        assert!(run_task(&queue, "20260101-000000-bbbb").is_err());
        assert!(resume(&queue, tmp.path(), "aaaa").is_err());
    }

    #[test]
    fn abandon_needs_no_phrase_but_refuses_unrecorded_and_unknown_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        let mut t = filed(&queue, "talk-b", "work");
        t.runs.push("20260101-000000-aaaa".into());
        queue.put(&mut t).unwrap();
        // A run no task recorded is refused before liveness is judged.
        assert!(abandon(&queue, tmp.path(), "20260101-000000-bbbb").is_err());
        // A recorded run whose driver is not proven dead (here: no state to
        // judge at all) is never abandoned.
        assert!(abandon(&queue, tmp.path(), "20260101-000000-aaaa").is_err());
    }
}

#[cfg(test)]
mod goal_admission_tests {
    use super::*;

    #[tokio::test]
    async fn goal_effects_require_current_generation_scope_and_no_new_owner_input() {
        let tmp = tempfile::tempdir().unwrap();
        let talks = Talks::at(tmp.path().join("talks"));
        let queue = Queue::at(tmp.path().join("queue"));
        let target = tmp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        crate::git::git(&target, &["init", "-q"]).await.unwrap();
        let mut talk = crate::talk::seeded_for_test("goal-effect", tmp.path().into());
        talk.turns.push(
            serde_json::from_value(serde_json::json!({
                "sender": "operator", "who": "operator", "body": "Follow this task through",
                "at": jiff::Timestamp::now()
            }))
            .unwrap(),
        );
        talks.put(&mut talk).unwrap();
        let mut task = Task::new(
            "work".into(),
            "work".into(),
            target.clone(),
            crate::queue::Source::Agent {
                run: talk.id.clone(),
                node: crate::queue::CHAT_NODE.into(),
            },
        );
        queue.put(&mut task).unwrap();
        let mut unrelated = Task::new(
            "other".into(),
            "other".into(),
            target.clone(),
            crate::queue::Source::Agent {
                run: talk.id.clone(),
                node: crate::queue::CHAT_NODE.into(),
            },
        );
        queue.put(&mut unrelated).unwrap();
        crate::chat_goal::apply(
            &queue,
            tmp.path(),
            &talks,
            &talk.id,
            &crate::chat_goal::Source::Input { turn: 0 },
            crate::chat_goal::Command::Establish {
                id: "g".into(),
                purpose: "Deliver this task".into(),
                scope: "This task only".into(),
                condition: "Verified delivery".into(),
                completion: crate::chat_goal::Completion::TasksDone,
                repo: Some(target),
                tasks: vec![task.id.clone()],
                runs: vec![],
                watches: vec![],
                after_tasks: vec![],
                after_crates: vec![],
            },
        )
        .await
        .unwrap();
        talks
            .mutate(&talk.id, |talk| {
                let boundary = talk.turns.len();
                let goal = &mut talk.goals[0];
                goal.wake = 1;
                goal.started = Some(1);
                goal.launch_turns = Some(boundary);
                Ok(())
            })
            .unwrap();
        let source = crate::chat_goal::Source::Goal {
            id: "g".into(),
            generation: 1,
        };
        assert!(
            execute_authenticated(
                &queue,
                tmp.path(),
                &talks,
                &talk.id,
                source.clone(),
                Operation::Priority {
                    task: unrelated.id.clone(),
                    priority: 8
                }
            )
            .await
            .is_err()
        );
        execute_authenticated(
            &queue,
            tmp.path(),
            &talks,
            &talk.id,
            source.clone(),
            Operation::Priority {
                task: task.id.clone(),
                priority: 3,
            },
        )
        .await
        .unwrap();
        let hold = Operation::Hold {
            task: task.id.clone(),
            reason: "pause".into(),
        };
        crate::chat_goal::with_source(source.clone(), async {
            // Reassignment publishes under this same claim, between the first
            // admission and the mutation's claim acquisition.
            admit_goal_operation(&queue, tmp.path(), &talks, &talk.id, &hold).unwrap();
            let original = task.repo.clone();
            {
                let claim = queue.claim(&task.id).unwrap();
                task = queue.get(&task.id).unwrap();
                task.repo = talk.repo.clone();
                queue.put(&mut task).unwrap();
                drop(claim);
            }
            let result = claimed_for_chat(&queue, &task.id, &talks, &talk.id)
                .and_then(|claimed| hold_claimed(&queue, claimed, "pause"));
            assert!(result.unwrap_err().to_string().contains(&task.id));
            assert_eq!(queue.get(&task.id).unwrap().status, TaskStatus::Queued);
            task.repo = original;
            queue.put(&mut task).unwrap();
        })
        .await;
        let error = execute_authenticated(
            &queue,
            tmp.path(),
            &talks,
            &talk.id,
            source.clone(),
            Operation::Done {
                task: task.id.clone(),
                reason: Some("discard unfinished work".into()),
                result: None,
                discard: true,
            },
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("explicit owner turn"),
            "{error:#}"
        );
        assert_eq!(queue.get(&task.id).unwrap().status, TaskStatus::Queued);
        assert!(queue.get(&task.id).unwrap().completion_history.is_empty());
        assert!(
            execute_authenticated(
                &queue,
                tmp.path(),
                &talks,
                &talk.id,
                source.clone(),
                Operation::Done {
                    task: unrelated.id.clone(),
                    reason: None,
                    result: None,
                    discard: false,
                },
            )
            .await
            .is_err()
        );
        // Goal task completion requires a confirmed landing or investigation findings.
        // Mark as an investigation so the subsequent reopen check in this test has no
        // merged run blocking reopen.
        queue
            .modify(&task.id, |t| {
                t.investigation = true;
                true
            })
            .unwrap();
        execute_authenticated(
            &queue,
            tmp.path(),
            &talks,
            &talk.id,
            source.clone(),
            Operation::Done {
                task: task.id.clone(),
                reason: Some("goal work finished".into()),
                result: Some("goal findings recorded".into()),
                discard: false,
            },
        )
        .await
        .unwrap();
        let error = execute_authenticated(
            &queue,
            tmp.path(),
            &talks,
            &talk.id,
            source.clone(),
            Operation::Reopen {
                task: task.id.clone(),
                reason: "recover unfinished work".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("explicit owner turn"),
            "{error:#}"
        );
        assert_eq!(queue.get(&task.id).unwrap().status, TaskStatus::Done);
        execute_authenticated(
            &queue,
            tmp.path(),
            &talks,
            &talk.id,
            crate::chat_goal::Source::Input { turn: 0 },
            Operation::Reopen {
                task: task.id.clone(),
                reason: "recover unfinished work".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(queue.get(&task.id).unwrap().status, TaskStatus::Held);
        talks
            .mutate(&talk.id, |talk| {
                talk.turns.push(serde_json::from_value(serde_json::json!({
                    "sender": "operator", "who": "operator", "body": "Stop",
                    "at": jiff::Timestamp::now()
                }))?);
                Ok(())
            })
            .unwrap();
        assert!(
            execute_authenticated(
                &queue,
                tmp.path(),
                &talks,
                &talk.id,
                source.clone(),
                Operation::Priority {
                    task: task.id.clone(),
                    priority: 9
                }
            )
            .await
            .is_err()
        );
        talks
            .mutate(&talk.id, |talk| {
                talk.turns.pop();
                talk.goals[0].state = crate::chat_goal::State::Stopped;
                talk.goals[0].wake = 2;
                talk.goals[0].started = None;
                Ok(())
            })
            .unwrap();
        assert!(
            execute_authenticated(
                &queue,
                tmp.path(),
                &talks,
                &talk.id,
                source,
                Operation::Priority {
                    task: task.id.clone(),
                    priority: 9
                }
            )
            .await
            .is_err()
        );
        assert_eq!(queue.get(&task.id).unwrap().priority, 3);
    }
}
