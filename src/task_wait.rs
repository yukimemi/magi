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

use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::Serialize;
use tokio::time::Instant;

use crate::ask::Questions;
use crate::blockers::Inventory;
use crate::queue::{CompletionAction, Queue, Task, TaskStatus};
use crate::run::RunStatus;
use crate::task_decision::Attention;
use crate::task_inquiry::{Inquiry, Outbox};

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
    /// The task's own queue status; absent once it was deleted.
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

    fn removed(task: String) -> Self {
        Self {
            task,
            status: Outcome::Removed,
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

/// This task's inquiries, re-read only when the outbox changed.
#[derive(Default)]
struct Inquiries {
    revision: Option<SystemTime>,
    of_task: Vec<Inquiry>,
}

impl Inquiries {
    fn refresh(&mut self, outbox: &Outbox, task: &str) -> Result<()> {
        // Taken before the read: a write in between is read again next time.
        let revision = outbox.revision()?;
        if revision != self.revision {
            self.of_task = outbox.list_readable()?.0;
            self.of_task.retain(|inquiry| inquiry.task == task);
            self.revision = revision;
        }
        Ok(())
    }

    fn pending(&self, task: &Task) -> Vec<PendingDecision> {
        self.of_task
            .iter()
            .filter(|inquiry| {
                !inquiry.archived
                    && inquiry.attention() == Some(Attention::OwnerChoice)
                    && !inquiry.superseded_for(task)
            })
            .filter_map(|inquiry| {
                Some(PendingDecision {
                    id: inquiry.id.clone(),
                    reason: inquiry.decision.as_ref()?.reason.clone(),
                    chat: inquiry.delivered_to.clone(),
                })
            })
            .collect()
    }
}

/// Is every task this one is frozen behind really out of magi's reach?
fn stuck(queue: &Queue, home: &Path, task: &Task, now: Timestamp) -> bool {
    let questions = Questions::at(home.join("questions"));
    let roots = Inventory::load_for(queue, &questions, task).stuck_roots(task);
    !roots.is_empty()
        && !roots.iter().any(|id| {
            queue.get(id).is_ok_and(|root| {
                root.status == TaskStatus::Held && crate::triage::magi_retries(queue, &root, now)
            })
        })
}

/// `None` while magi can still move the task on without anybody's help.
fn settled(
    queue: &Queue,
    home: &Path,
    task: &Task,
    decisions: &[PendingDecision],
    now: Timestamp,
) -> Option<Outcome> {
    match task.status {
        TaskStatus::Done => Some(Outcome::Done),
        TaskStatus::Held if !crate::triage::magi_retries(queue, task, now) => Some(Outcome::Held),
        _ if !decisions.is_empty() => Some(Outcome::Decision),
        TaskStatus::Blocked if stuck(queue, home, task, now) => Some(Outcome::Blocked),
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
    let deadline = timeout
        .map(|timeout| {
            Instant::now()
                .checked_add(timeout)
                .context("timeout exceeds the monotonic clock range")
        })
        .transpose()?;
    let mut inquiries = Inquiries::default();
    loop {
        let task = match queue.get(&id) {
            Ok(task) => task,
            Err(_) if queue.was_deleted(&id) => return Ok(Report::removed(id)),
            Err(error) => return Err(error),
        };
        inquiries.refresh(&outbox, &id)?;
        let decisions = inquiries.pending(&task);
        if let Some(outcome) = settled(queue, home, &task, &decisions, Timestamp::now()) {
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
    async fn changes_made_during_the_wait_end_it() {
        let home = Home::new();
        let questions = Questions::at(home.dir.path().join("questions"));

        let mut finishing = home.task(|t| t.status = TaskStatus::Running);
        let finishing_id = finishing.id.clone();
        let removed = home.task(|_| {});
        let asking = home.task(|t| t.status = TaskStatus::Running);
        // An existing record, so the first poll has a revision to compare with.
        home.inquire(&asking, "informational", |i| i.decision = None);
        let limit = Some(Duration::from_secs(60));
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
            }
        );
        assert_eq!(done.unwrap().status, Outcome::Done);
        let gone = gone.unwrap();
        assert_eq!((gone.status, gone.state), (Outcome::Removed, None));
        assert_eq!(asked.unwrap().status, Outcome::Decision);
    }
}
