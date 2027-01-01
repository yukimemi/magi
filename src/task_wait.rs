//! `magi task wait`: block until a task needs its filer's attention.
//!
//! How a task ended is reported in a chat ([`crate::chat_notify`]). Whoever
//! filed it from a terminal, a person or an agent CLI running there, hears
//! nothing. This is the way back to them: run it in the background and its
//! exit is the notice.
//!
//! Read-only. It claims nothing, answers nothing and delivers nothing, so
//! ending it loses nothing: the task's state stays in the queue and a new wait
//! picks it up.

use std::cell::OnceCell;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::Serialize;
use tokio::time::Instant;

use crate::ask::Questions;
use crate::blockers::Inventory;
use crate::queue::{CompletionAction, Queue, Task, TaskStatus};
use crate::run::RunStatus;
use crate::task_chat::InquiryOwnership;
use crate::task_decision::Attention;
use crate::task_inquiry::Outbox;
use crate::triage::RecoveryIndex;

/// Tasks take minutes to hours; a faster poll only costs disk reads.
const POLL: Duration = Duration::from_secs(2);

/// Why the wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The task is finished. Not proof of a merge: see [`Report::pr_state`].
    Done,
    /// The task is held, and magi will not resume it by itself.
    Held,
    /// The owner has an open decision to make about the task.
    Decision,
    /// The task waits on other tasks that nothing will run.
    Blocked,
    /// The task was deleted while it was being waited for.
    Removed,
    /// magi was updated and rewrote the task in a form this process cannot
    /// read. Says nothing about the task: a new wait picks it up.
    Outdated,
    /// The timeout elapsed first; the task itself is unaffected.
    Timeout,
}

/// A decision the owner still has to make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingDecision {
    /// Inquiry id.
    pub id: String,
    /// What is being asked.
    pub reason: String,
    /// The conversation it was delivered to, once it was.
    pub chat: Option<String>,
}

/// What was true of the task when the wait ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// Full task id.
    pub task: String,
    /// Why the wait ended.
    pub status: Outcome,
    /// The task's own queue status; absent when its record is gone or unreadable.
    pub state: Option<&'static str>,
    /// Task title.
    pub title: Option<String>,
    /// Recorded reason for the completion, hold or block.
    pub reason: Option<String>,
    /// Latest execution run.
    pub run: Option<String>,
    /// That run's status, as the completion recorded it.
    pub run_status: Option<RunStatus>,
    /// Pull request of the latest execution run.
    pub pr: Option<String>,
    /// The pull request's state, as the completion recorded it.
    pub pr_state: Option<String>,
    /// The winning candidate's summary.
    pub summary: Option<String>,
    /// Findings of an investigation task.
    pub result: Option<String>,
    /// Open owner decisions, whatever ended the wait.
    pub decisions: Vec<PendingDecision>,
}

impl Report {
    fn new(home: &Path, task: &Task, status: Outcome, decisions: Vec<PendingDecision>) -> Self {
        let completion = (task.status == TaskStatus::Done)
            .then(|| {
                task.completion_history
                    .iter()
                    .rev()
                    .find(|event| event.action == CompletionAction::Complete)
            })
            .flatten();
        let reason = match task.status {
            TaskStatus::Done => completion.and_then(|event| event.reason.clone()),
            TaskStatus::Held => task.hold_reason.clone().or_else(|| task.last_error.clone()),
            TaskStatus::Blocked => task.block_reason.clone(),
            TaskStatus::Parked => task.park_reason.clone(),
            TaskStatus::Failed => task.last_error.clone(),
            TaskStatus::Queued | TaskStatus::Running => None,
        };
        let run = task.execution_runs().last();
        let facts = run.map_or_else(Default::default, |run| {
            crate::chat_notify::run_facts(home, run)
        });
        let recorded = completion
            .and_then(|event| event.run.as_ref())
            .filter(|snapshot| Some(&snapshot.id) == run);
        Self {
            task: task.id.clone(),
            status,
            state: Some(task.status.as_str()),
            title: Some(task.title.clone()),
            reason,
            run: run.cloned(),
            run_status: recorded.and_then(|snapshot| snapshot.status),
            pr: facts.pr,
            pr_state: recorded.and_then(|snapshot| snapshot.pr_state.clone()),
            summary: facts.summary,
            result: task.current_investigation_result().map(str::to_owned),
            decisions,
        }
    }

    fn without_record(task: String, status: Outcome) -> Self {
        Self {
            task,
            status,
            state: None,
            title: None,
            reason: None,
            run: None,
            run_status: None,
            pr: None,
            pr_state: None,
            summary: None,
            result: None,
            decisions: Vec::new(),
        }
    }
}

fn pending_decisions(
    outbox: &Outbox,
    questions: &Questions,
    task: &Task,
) -> Result<Vec<PendingDecision>> {
    let stale = |key: &str| {
        key.strip_prefix("question:")
            .and_then(|id| {
                questions
                    .observe_effect_in(id, &InquiryOwnership::default())
                    .ok()
            })
            .is_some_and(|question| task.stale_question(&question))
    };
    Ok(outbox
        .list_readable()?
        .0
        .into_iter()
        .filter(|inquiry| {
            inquiry.task == task.id
                && !inquiry.archived
                && inquiry.attention() == Some(Attention::OwnerChoice)
                && !inquiry.superseded_for(task)
                && !stale(&inquiry.key)
        })
        .filter_map(|inquiry| {
            Some(PendingDecision {
                id: inquiry.id,
                reason: inquiry.decision?.reason,
                chat: inquiry.delivered_to,
            })
        })
        .collect())
}

/// Is every task this one is frozen behind really out of magi's reach?
fn stuck(
    queue: &Queue,
    questions: &Questions,
    task: &Task,
    root_can_advance: impl Fn(&Task) -> bool,
) -> bool {
    let inventory = Inventory::load_for(queue, questions, task);
    let roots = inventory.stuck_roots(task);
    !roots.is_empty()
        && !roots
            .iter()
            .any(|id| inventory.task(id).is_some_and(&root_can_advance))
}

/// `None` while magi can still move the task on without anybody's help.
fn settled(
    queue: &Queue,
    questions: &Questions,
    task: &Task,
    decisions: &[PendingDecision],
    now: Timestamp,
) -> Option<Outcome> {
    let recovery = OnceCell::new();
    let observe = || recovery.get_or_init(|| RecoveryIndex::observe(questions));
    let retries = |task: &Task| crate::triage::magi_retries(queue, task, now, observe);
    let root_can_advance = |root: &Task| {
        (root.status == TaskStatus::Held && retries(root)) || observe().answer_advances(queue, root)
    };
    match task.status {
        TaskStatus::Done => Some(Outcome::Done),
        TaskStatus::Held if !root_can_advance(task) => Some(Outcome::Held),
        _ if !decisions.is_empty() => Some(Outcome::Decision),
        TaskStatus::Blocked if stuck(queue, questions, task, root_can_advance) => {
            Some(Outcome::Blocked)
        }
        // `Failed` and `Parked` are runnable: the loop tries them again.
        _ => None,
    }
}

/// Wait until `selector`'s task is over or needs somebody, or for `timeout`.
/// A zero timeout reports the current state at once.
pub async fn wait(queue: &Queue, selector: &str, timeout: Option<Duration>) -> Result<Report> {
    let id = queue.resolve_id(selector)?;
    let home = queue.root().parent().context("queue has no home")?;
    let outbox = Outbox::at(home);
    let questions = Questions::at(home.join("questions"));
    let deadline = timeout
        .map(|timeout| {
            Instant::now()
                .checked_add(timeout)
                .context("timeout exceeds the monotonic clock range")
        })
        .transpose()?;
    loop {
        let task = match queue.get(&id) {
            Ok(task) => task,
            Err(_) if queue.was_deleted(&id) => {
                return Ok(Report::without_record(id, Outcome::Removed));
            }
            Err(_) if queue.written_by_newer(&id) => {
                return Ok(Report::without_record(id, Outcome::Outdated));
            }
            Err(error) => return Err(error),
        };
        let decisions = pending_decisions(&outbox, &questions, &task)?;
        if let Some(outcome) = settled(queue, &questions, &task, &decisions, Timestamp::now()) {
            return Ok(Report::new(home, &task, outcome, decisions));
        }
        let now = Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return Ok(Report::new(home, &task, Outcome::Timeout, decisions));
        }
        let next = now + POLL;
        tokio::time::sleep_until(deadline.map_or(next, |deadline| next.min(deadline))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{CompletionActor, CompletionContext, LOOP_LIMIT, Source};
    use crate::task_decision::Decision;
    use crate::task_inquiry::Inquiry;

    struct Home {
        dir: tempfile::TempDir,
        queue: Queue,
    }

    impl Home {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let queue = Queue::at(dir.path().join("queue"));
            Self { dir, queue }
        }

        fn task(&self, change: impl FnOnce(&mut Task)) -> Task {
            let repo = self.dir.path().join("repo");
            let mut task = Task::new("title".into(), "work".into(), repo, Source::Human);
            change(&mut task);
            self.queue.put(&mut task).unwrap();
            task
        }

        fn complete(&self, task: &mut Task) {
            let actor = CompletionActor::DaemonSettle;
            let context =
                CompletionContext::new(actor, Some("merged".into()), self.dir.path(), task);
            task.succeed(context);
        }

        fn inquire(&self, task: &Task, id: &str, change: impl FnOnce(&mut Inquiry)) {
            let mut inquiry = Inquiry {
                schema: 1,
                id: id.into(),
                task: task.id.clone(),
                run: None,
                repo: task.repo.clone(),
                source: "land:approval".into(),
                occurrence: None,
                text: "text".into(),
                display: "display".into(),
                key: format!("inquiry:{id}"),
                evidence: None,
                created_at: Timestamp::now(),
                delivered_to: None,
                decision: Some(Decision::awaiting("merge it?".into())),
                delivery_error: None,
                archived: false,
            };
            change(&mut inquiry);
            Outbox::at(self.dir.path()).enqueue(inquiry).unwrap();
        }

        async fn now(&self, task: &Task) -> Report {
            wait(&self.queue, &task.id, Some(Duration::ZERO))
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn runnable_states_keep_waiting_and_final_ones_end_it() {
        let home = Home::new();
        for status in [
            TaskStatus::Queued,
            TaskStatus::Running,
            TaskStatus::Failed,
            TaskStatus::Parked,
        ] {
            let task = home.task(|t| t.status = status);
            let report = home.now(&task).await;
            assert_eq!(report.status, Outcome::Timeout, "{status:?}");
            assert_eq!(report.state, Some(status.as_str()));
        }
        let held = home.task(|t| t.hold_manual(Some("later".into())));
        let report = home.now(&held).await;
        assert_eq!(report.status, Outcome::Held);
        assert_eq!(report.reason.as_deref(), Some("later"));
        let done = home.task(|t| home.complete(t));
        let report = home.now(&done).await;
        assert_eq!(report.status, Outcome::Done);
        assert_eq!(report.reason.as_deref(), Some("merged"));
    }

    #[tokio::test]
    async fn a_machine_stop_ends_the_wait_only_once_magi_stops_retrying() {
        let home = Home::new();
        let mut task = home.task(|t| {
            t.hold_machine(Some(format!(
                "{}Startup failed: no such file",
                crate::daemon::STARTUP_RETRY
            )));
        });
        assert_eq!(home.now(&task).await.status, Outcome::Timeout);

        let questions = Questions::at(home.dir.path().join("questions"));
        crate::triage::run_once(&home.queue, &questions, None, Timestamp::now());
        task = home.queue.get(&task.id).unwrap();
        assert_eq!(home.now(&task).await.status, Outcome::Timeout, "backoff");

        task.auto_recovery.as_mut().expect("noted").streak = LOOP_LIMIT;
        home.queue.put(&mut task).unwrap();
        assert_eq!(home.now(&task).await.status, Outcome::Held);
    }

    #[tokio::test]
    async fn manual_hold_takes_precedence_over_saved_cache_timeout() {
        let home = Home::new();
        let repo = home.dir.path().join("repo");
        let checkout = home.dir.path().join("checkout");
        std::fs::create_dir(&repo).unwrap();
        crate::git::git(&repo, &["init"]).await.unwrap();
        crate::git::git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .await
        .unwrap();
        crate::git::worktree_add_detached(&repo, &checkout, "HEAD")
            .await
            .unwrap();
        let target = crate::build_target::resolve(home.dir.path(), &checkout).unwrap();
        let mut run = crate::run::RunState::new(
            repo,
            "main".into(),
            "base".into(),
            "work".into(),
            crate::config::Config::default(),
        );
        run.resource_block = Some(crate::run::ResourceBlock {
            node: "implement".into(),
            kind: crate::build_target::KIND.into(),
            cause: crate::run::ResourceBlockCause::IsolatedCacheTimeout {
                target,
                waited_secs: 1,
                limit_secs: 1,
            },
            detail: "busy cache".into(),
            at: Timestamp::now(),
        });
        run.save_under(home.dir.path()).unwrap();
        let reason = format!("{}busy cache", crate::cache::RESOURCE_HOLD);
        let mut task = home.task(|t| {
            t.link_run(&run.id);
            t.hold_machine(Some(reason.clone()));
        });
        assert_eq!(home.now(&task).await.status, Outcome::Timeout);

        task.hold_manual(None);
        home.queue.put(&mut task).unwrap();
        let report = home.now(&task).await;
        assert_eq!(report.status, Outcome::Held);
        assert_eq!(report.reason.as_deref(), Some(reason.as_str()));
    }

    #[tokio::test]
    async fn only_a_current_open_owner_decision_ends_the_wait() {
        let home = Home::new();
        let task = home.task(|t| t.status = TaskStatus::Running);
        let other = home.task(|_| {});
        home.inquire(&other, "other-task", |_| {});
        home.inquire(&task, "informational", |i| i.decision = None);
        home.inquire(&task, "archived", |i| i.archived = true);
        home.inquire(&task, "other-repo", |i| i.repo = "elsewhere".into());
        home.inquire(&task, "in-flight", |i| {
            i.decision.as_mut().unwrap().accept("merge").unwrap();
        });
        assert_eq!(home.now(&task).await.status, Outcome::Timeout);

        home.inquire(&task, "open", |_| {});
        let report = home.now(&task).await;
        assert_eq!(report.status, Outcome::Decision);
        assert_eq!(
            report.decisions,
            [PendingDecision {
                id: "open".into(),
                reason: "merge it?".into(),
                chat: None,
            }]
        );
    }

    #[tokio::test]
    async fn a_dependency_ends_the_wait_only_when_nothing_will_run_it() {
        let home = Home::new();
        let mut dependency = home.task(|_| {});
        let task = home.task(|t| t.block(vec![dependency.id.clone()], Some("first".into())));
        assert_eq!(home.now(&task).await.status, Outcome::Timeout);

        dependency.hold_machine(Some(format!(
            "{}Startup failed: no such file",
            crate::daemon::STARTUP_RETRY
        )));
        home.queue.put(&mut dependency).unwrap();
        assert_eq!(home.now(&task).await.status, Outcome::Timeout, "retried");

        dependency.hold_manual(Some("later".into()));
        home.queue.put(&mut dependency).unwrap();
        let report = home.now(&task).await;
        assert_eq!(report.status, Outcome::Blocked);
        assert_eq!(report.reason.as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn a_dependency_question_stops_waiting_until_release_is_accepted() {
        let home = Home::new();
        let dependency = home.task(|t| {
            t.hold_machine(Some(format!(
                "{}Startup failed: no such file",
                crate::daemon::STARTUP_RETRY
            )));
        });
        let task = home.task(|t| t.block(vec![dependency.id.clone()], Some("first".into())));
        assert_eq!(home.now(&task).await.status, Outcome::Timeout);

        let questions = Questions::at(home.dir.path().join("questions"));
        let triage = crate::triage::run_once(&home.queue, &questions, None, Timestamp::now());
        assert_eq!(triage.asked, std::slice::from_ref(&dependency.id));
        assert_eq!(home.now(&task).await.status, Outcome::Blocked);
        assert_eq!(home.now(&dependency).await.status, Outcome::Held);

        let question = questions.list().pop().unwrap();
        questions
            .update(&question.id, |q| {
                q.answer(crate::ask::Answer::Choice(q.choices[0].clone()))
            })
            .unwrap();
        assert_eq!(home.now(&task).await.status, Outcome::Timeout);
        assert_eq!(home.now(&dependency).await.status, Outcome::Timeout);
        let triage = crate::triage::run_once(&home.queue, &questions, None, Timestamp::now());
        assert_eq!(triage.answered, std::slice::from_ref(&dependency.id));
        assert_eq!(
            home.queue.get(&dependency.id).unwrap().status,
            TaskStatus::Queued
        );
    }

    #[tokio::test]
    async fn an_answered_hold_question_is_waited_out_until_applied() {
        let home = Home::new();
        let questions = Questions::at(home.dir.path().join("questions"));
        for (choice, status, outcome) in [
            (0, TaskStatus::Queued, Outcome::Timeout),
            (1, TaskStatus::Held, Outcome::Held),
        ] {
            let task = home.task(|t| t.hold_machine(Some("unknown stop".into())));
            crate::triage::run_once(&home.queue, &questions, None, Timestamp::now());
            assert_eq!(home.now(&task).await.status, Outcome::Held);

            let question = questions.list().into_iter().find(|q| q.run == task.id);
            questions
                .update(&question.unwrap().id, |q| {
                    q.answer(crate::ask::Answer::Choice(q.choices[choice].clone()))
                })
                .unwrap();
            assert_eq!(home.now(&task).await.status, Outcome::Timeout);

            crate::triage::run_once(&home.queue, &questions, None, Timestamp::now());
            assert_eq!(home.queue.get(&task.id).unwrap().status, status);
            assert_eq!(home.now(&task).await.status, outcome);
        }
    }

    #[tokio::test]
    async fn a_question_from_before_a_reassignment_is_not_a_pending_decision() {
        let home = Home::new();
        let questions = Questions::at(home.dir.path().join("questions"));
        let reassigned = Timestamp::now() - jiff::SignedDuration::from_secs(60);
        for (asked_after, outcome) in [(-1, Outcome::Timeout), (1, Outcome::Decision)] {
            let task = home.task(|t| {
                t.reassignments.push(crate::queue::Reassignment {
                    from: "elsewhere".into(),
                    to: t.repo.clone(),
                    actor: "operator".into(),
                    at: reassigned,
                    run_boundary: 0,
                });
            });
            let mut question = crate::ask::Question::new(
                task.id.clone(),
                "implement".into(),
                "seat".into(),
                "Which one?".into(),
                String::new(),
                vec!["a".into()],
            );
            question.asked_at = reassigned + jiff::SignedDuration::from_secs(asked_after);
            questions.put(&mut question).unwrap();
            // Mirrored only now, so the inquiry's own date always looks current.
            home.inquire(&task, &format!("mirrored-{}", question.id), |i| {
                i.key = format!("question:{}", question.id);
            });
            assert_eq!(home.now(&task).await.status, outcome, "{asked_after}");
        }
    }

    #[tokio::test]
    async fn a_record_from_a_newer_magi_is_reported_not_an_error() {
        let home = Home::new();
        let task = home.task(|t| t.status = TaskStatus::Running);
        let newer = serde_json::json!({"schema": u32::MAX, "status": "not invented yet"});
        std::fs::write(home.queue.path_of(&task.id), newer.to_string()).unwrap();
        let report = home.now(&task).await;
        assert_eq!((report.status, report.state), (Outcome::Outdated, None));

        std::fs::write(home.queue.path_of(&task.id), "{").unwrap();
        let broken = wait(&home.queue, &task.id, Some(Duration::ZERO)).await;
        assert!(broken.is_err());
    }

    #[tokio::test]
    async fn waiting_on_a_legacy_approval_does_not_rewrite_it() {
        let home = Home::new();
        let questions = Questions::at(home.dir.path().join("questions"));
        let mut question = crate::ask::Question::new(
            String::new(),
            crate::bump::NOTICE_NODE.into(),
            "release-watch".into(),
            "Approve the release?".into(),
            String::new(),
            vec![crate::land::APPROVE.into()],
        );
        questions.put(&mut question).unwrap();
        let watch = crate::release_watch::WatchState {
            question: Some(question.id.clone()),
            url: "https://github.com/example/repo/pull/1".into(),
            asked_head: Some("recorded-head".into()),
            ..Default::default()
        };
        let dir = home.dir.path().join("release-watch");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("release.json"),
            serde_json::to_vec(&watch).unwrap(),
        )
        .unwrap();
        let task = home.task(|t| t.block(vec![question.id.clone()], None));
        let path = questions.path_of(&question.id);
        let before = std::fs::read(&path).unwrap();
        assert_eq!(home.now(&task).await.status, Outcome::Timeout);
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let upgraded = questions.get(&question.id).unwrap();
        assert_eq!(upgraded.merge_target.unwrap().head, "recorded-head");
    }

    #[tokio::test]
    async fn changes_made_during_the_wait_end_it() {
        let home = Home::new();
        let questions = Questions::at(home.dir.path().join("questions"));

        let mut finishing = home.task(|t| t.status = TaskStatus::Running);
        let finishing_id = finishing.id.clone();
        let removed = home.task(|_| {});
        let asking = home.task(|t| t.status = TaskStatus::Running);
        let other = home.task(|_| {});
        home.inquire(&other, "other-task", |_| {});
        let inquiry_dir = home.dir.path().join("notifications").join("task-inquiries");
        let older = std::time::UNIX_EPOCH + Duration::from_secs(60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(inquiry_dir.join("other-task.json"))
            .unwrap()
            .set_modified(older + Duration::from_secs(60))
            .unwrap();
        let limit = Some(Duration::from_secs(5));
        let (done, gone, asked, ()) = tokio::join!(
            wait(&home.queue, &finishing_id, limit),
            wait(&home.queue, &removed.id, limit),
            wait(&home.queue, &asking.id, limit),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                home.complete(&mut finishing);
                home.queue.put(&mut finishing).unwrap();
                home.queue.remove(&removed.id, false, &questions).unwrap();
                home.inquire(&asking, "open", |_| {});
                // Simulate a clock rollback without changing the process clock.
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(inquiry_dir.join("open.json"))
                    .unwrap()
                    .set_modified(older)
                    .unwrap();
            }
        );
        assert_eq!(done.unwrap().status, Outcome::Done);
        let gone = gone.unwrap();
        assert_eq!((gone.status, gone.state), (Outcome::Removed, None));
        assert_eq!(asked.unwrap().status, Outcome::Decision);
    }
}
