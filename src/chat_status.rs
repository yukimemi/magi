//! List-level conversation status for the Chat list.
//!
//! Display and triage only: nothing here grants authority, resolves a decision,
//! or controls a task. Evidence is gathered once per store revision into an
//! [`Inventory`] keyed by conversation; [`derive`] is a pure function of that
//! evidence plus the conversation's own cheap facts. Transcript prose, titles,
//! notifications, a bare goal and a `Done` task are never evidence of approval
//! or of active execution.
use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Serialize;

use crate::{
    ask::{Question, QuestionStatus},
    queue::{Task, TaskStatus},
    task_decision::Status as DecisionStatus,
    task_inquiry::Outbox,
};

/// Coarse state shown on a Chat list row, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// An unresolved owner decision or an explicit owner wait / manual hold.
    NeedsOwner,
    /// A failure or a decision effect that needs reconciliation.
    NeedsAttention,
    /// Evidence is unreadable or incomplete; nothing is assumed.
    Unknown,
    /// Verified current turn / task activity.
    Working,
    /// Queued, blocked or otherwise waiting without an owner.
    Waiting,
    /// Closed by hand with nothing outstanding.
    Closed,
    /// Recorded work finished and nothing is outstanding.
    Completed,
    /// Open and just discussing.
    Idle,
}

/// Where a status can be examined further. Rendered as a hash route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Link {
    /// `decision`, `task` or `run`.
    pub kind: &'static str,
    /// Full identity of the target.
    pub id: String,
}

/// One supporting line under a row's status: why it is in that state or what
/// else is still open. Never grants authority and never replaces the state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Detail {
    /// `deferred_decision`, `blocker`, `progress`, `monitoring_paused` or `unknown`.
    pub role: &'static str,
    /// Human-readable reason.
    pub text: String,
    /// Where this particular line can be examined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
}

/// The wire projection of one row's status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChatStatus {
    /// Coarse state.
    pub kind: Kind,
    /// Short phrase, empty when the label says it all.
    pub reason: String,
    /// Number of actionable unresolved owner decisions (`needs_owner` only).
    pub owner_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Where to look further, when there is a single obvious place.
    pub link: Option<Link>,
    /// Supporting lines: blockers, linked progress and uncertain evidence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<Detail>,
}

/// Per-conversation goal facts, counted from the saved goals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Goals {
    /// Goals waiting for a fresh owner decision.
    pub owner: usize,
    /// Goals with a turn eligible to run.
    pub runnable: usize,
    /// Goals paused on interrupted or uncertain execution.
    pub paused: usize,
    /// Goals whose end condition was observed.
    pub completed: usize,
    /// Waiting goals: no activity is inferred from them.
    pub waiting: usize,
    /// Paused goals whose only reason is an exhausted evidence-recheck budget:
    /// observation stopped, nothing was interrupted. Not counted in `paused`.
    pub monitoring_paused: usize,
}

impl Goals {
    /// Count the saved goals by state.
    pub fn of(goals: &[crate::chat_goal::Goal]) -> Self {
        use crate::chat_goal::State;
        let mut out = Self::default();
        for goal in goals {
            match goal.state {
                State::Owner => out.owner += 1,
                State::Runnable => out.runnable += 1,
                State::Paused
                    if goal.rechecks >= crate::chat_goal::RECHECK_BUDGET
                        && goal.step == crate::chat_goal::RECHECK_PAUSE_STEP =>
                {
                    out.monitoring_paused += 1
                }
                State::Paused => out.paused += 1,
                State::Completed => out.completed += 1,
                State::Waiting => out.waiting += 1,
                State::Stopped => {}
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default)]
struct Item {
    reason: String,
    link: Option<Link>,
}

/// Everything durable that points at one conversation.
#[derive(Debug, Clone, Default)]
pub struct Evidence {
    /// Actionable owner decisions.
    owner: Vec<Item>,
    /// Blocker / progress / unknown lines gathered from decisions' tasks.
    details: Vec<Detail>,
    attention: Vec<Item>,
    working: Vec<Item>,
    waiting: Vec<Item>,
    tasks: usize,
    tasks_done: usize,
}

/// Evidence for every conversation, built once per store revision.
#[derive(Debug, Default)]
pub struct Inventory {
    chats: HashMap<String, Evidence>,
    busy_chats: HashSet<String>,
    /// Records that exist but could not be read or attributed to a chat.
    unattributed_unreadable: bool,
}

fn chat_of(task: &Task) -> Option<&str> {
    task.chat
        .as_deref()
        .or_else(|| task.filed_by_chat())
        .or(task.origin_chat.as_deref())
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

impl Inventory {
    /// Chats with an actionable owner decision, whatever their open state.
    pub fn needs_owner(&self) -> HashSet<&str> {
        self.chats
            .iter()
            .filter(|(_, e)| !e.owner.is_empty())
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Closed chats with unresolved requests must remain discoverable even
    /// when none of their choices is actionable yet.
    pub fn open_decisions(&self) -> HashSet<&str> {
        self.chats
            .iter()
            .filter(|(_, e)| {
                !e.owner.is_empty() || e.details.iter().any(|d| d.role == "deferred_decision")
            })
            .map(|(id, _)| id.as_str())
            .collect()
    }

    fn evidence(&mut self, chat: &str) -> &mut Evidence {
        self.chats.entry(chat.to_owned()).or_default()
    }

    /// Read-only gather. A failure of one store degrades to explicit unknown
    /// rather than to an empty (healthy-looking) answer.
    pub fn collect(home: &Path, tasks: &[Task], questions: &[Question]) -> Self {
        let mut inv = Self::default();
        let talks = crate::talk::Talks::at(home.join("talks"));
        match crate::worker::observe_active(home) {
            Ok(jobs) => {
                for job in jobs.iter().filter(|job| job.kind == "chat") {
                    if let Some(chat) = job.payload.get("talk").and_then(serde_json::Value::as_str)
                    {
                        // A resident omp session keeps its worker for as long
                        // as it stays; the row's turn lease and live snapshot
                        // say whether it is working, not the job.
                        if crate::omp_rpc::read_live(&crate::talk::live_path(&talks, chat))
                            .is_some_and(|live| live.resident)
                        {
                            continue;
                        }
                        inv.busy_chats.insert(chat.to_owned());
                        // A reservation protects admission but is not proof
                        // of a running turn. The row's turn lease supplies that.
                        inv.evidence(chat).waiting.push(Item {
                            reason: "reply queued".into(),
                            link: None,
                        });
                    } else {
                        inv.mark_unreadable();
                    }
                }
            }
            Err(_) => inv.mark_unreadable(),
        }
        let by_id: HashMap<&str, &Task> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
        let by_question: HashMap<&str, &Question> =
            questions.iter().map(|q| (q.id.as_str(), q)).collect();
        let running: HashMap<_, _> = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Running)
            .map(|t| (t.id.as_str(), running_status(home, t)))
            .collect();
        let mut mirrored: HashSet<String> = HashSet::new();

        match Outbox::at(home).list_readable() {
            Ok((items, unreadable)) => {
                if unreadable > 0 {
                    inv.unattributed_unreadable = true;
                }
                for inquiry in items {
                    if let Some(id) = inquiry.key.strip_prefix("question:") {
                        mirrored.insert(id.to_owned());
                    }
                    let Some(decision) = inquiry.decision.as_ref() else {
                        continue;
                    };
                    if inquiry.archived || decision.status == DecisionStatus::Resolved {
                        continue;
                    }
                    let task = by_id.get(inquiry.task.as_str()).copied();
                    // A decision filed under an earlier repository assignment
                    // belongs to history, not to the task's current work.
                    if task.is_some_and(|t| {
                        t.repo != inquiry.repo
                            || inquiry
                                .key
                                .strip_prefix("question:")
                                .and_then(|id| by_question.get(id))
                                .is_some_and(|q| t.stale_question(q))
                            || t.reassignments
                                .last()
                                .is_some_and(|r| inquiry.created_at <= r.at)
                            || inquiry
                                .run
                                .as_ref()
                                .is_some_and(|run| !t.execution_run(run))
                    }) {
                        continue;
                    }
                    let Some(chat) = inquiry
                        .delivered_to
                        .as_deref()
                        .or_else(|| task.and_then(chat_of))
                    else {
                        inv.unattributed_unreadable = true;
                        continue;
                    };
                    let link = Some(Link {
                        kind: "decision",
                        id: inquiry.id.clone(),
                    });
                    let item = |reason: &str| Item {
                        reason: reason.to_owned(),
                        link: link.clone(),
                    };
                    let ev = inv.evidence(chat);
                    use crate::task_decision::Attention;
                    match inquiry.attention().expect("decision exists") {
                        Attention::OwnerChoice => {
                            let owner = Item {
                                reason: decision.reason.clone(),
                                link: link.clone(),
                            };
                            let own = [
                                inquiry.id.as_str(),
                                inquiry.key.strip_prefix("question:").unwrap_or(""),
                            ];
                            let deferred = decision.status == DecisionStatus::AwaitingOwner
                                && decision.prerequisite.as_ref().is_some_and(|p| {
                                    task.is_some_and(|origin| {
                                        !origin.blocked_by.iter().any(|b| own.contains(&b.as_str()))
                                            && by_id.get(p.task.as_str()).is_some_and(|dep| {
                                                crate::task_decision::DecisionPrerequisite::capture(
                                                    origin, dep,
                                                )
                                                .as_ref()
                                                    == Some(p)
                                                    && (dep.status == TaskStatus::Queued
                                                        || running
                                                            .get(dep.id.as_str())
                                                            .is_some_and(|(kind, _)| {
                                                                matches!(
                                                                    kind,
                                                                    Kind::Working | Kind::Waiting
                                                                )
                                                            }))
                                            })
                                    })
                                });
                            if let Some(task) = task {
                                for detail in
                                    blocker_details(task, own, tasks, &by_id, &running, deferred)
                                {
                                    if !ev.details.contains(&detail) {
                                        ev.details.push(detail);
                                    }
                                }
                            }
                            if deferred {
                                ev.details.push(Detail {
                                    role: "deferred_decision",
                                    text: owner.reason,
                                    link: owner.link,
                                });
                                ev.waiting.push(item("waiting on decision prerequisite"));
                            } else {
                                ev.owner.push(owner);
                            }
                        }
                        Attention::InFlight => ev.waiting.push(item("decision effect in flight")),
                        Attention::ReleaseFollowup => {
                            ev.waiting.push(item("release follow-up remains"))
                        }
                        Attention::ReceiptCheck => ev
                            .attention
                            .push(item("decision needs receipt verification")),
                        Attention::StaleTarget => {
                            ev.attention.push(item("decision target changed or closed"))
                        }
                        Attention::Resolved => {}
                    }
                }
            }
            Err(error) => {
                tracing::warn!("chat status: inquiries unreadable: {error:#}");
                inv.unattributed_unreadable = true;
            }
        }

        // Legacy approvals that are still operative and not mirrored natively.
        for q in questions {
            if q.status != QuestionStatus::Open
                || q.node != crate::land::APPROVAL_NODE
                || mirrored.contains(&q.id)
            {
                continue;
            }
            let Some(task) = tasks
                .iter()
                .find(|t| t.execution_runs().last() == Some(&q.run))
            else {
                continue;
            };
            if task.stale_question(q) {
                continue;
            }
            let Some(chat) = chat_of(task) else {
                continue;
            };
            match crate::run::RunState::load_under(&q.run, home) {
                Ok(run)
                    if task.assignment_accepts(&run)
                        && run.status == crate::run::RunStatus::Landing
                        && !run.released()
                        && run.retired_to.is_none()
                        && !run.merge_decision.as_ref().is_some_and(|d| d.closed)
                        && run
                            .land_approval
                            .as_ref()
                            .is_some_and(|a| a.question == q.id) => {}
                Ok(_) => continue,
                Err(_) => {
                    inv.mark_unreadable();
                    continue;
                }
            }
            let task_id = task.id.clone();
            inv.evidence(chat).owner.push(Item {
                reason: "merge approval".into(),
                link: Some(Link {
                    kind: "task",
                    id: task_id,
                }),
            });
        }

        for task in tasks {
            let Some(chat) = chat_of(task) else { continue };
            let link = Some(Link {
                kind: "task",
                id: task.id.clone(),
            });
            let reason = |what: &str| Item {
                reason: format!("task {} {what}", short(&task.id)),
                link: link.clone(),
            };
            let ev = inv.evidence(chat);
            ev.tasks += 1;
            match task.status {
                TaskStatus::Done => {
                    ev.tasks_done += 1;
                    if let Some(detail) = task.stale_pr_attention(home) {
                        ev.attention.push(reason(&detail));
                    }
                }
                TaskStatus::Running => {
                    let (kind, word) = running[task.id.as_str()];
                    match kind {
                        Kind::Working => ev.working.push(reason(word)),
                        Kind::Waiting => ev.waiting.push(reason(word)),
                        _ => ev.attention.push(reason(word)),
                    }
                }
                TaskStatus::Queued | TaskStatus::Parked => ev.waiting.push(reason("queued")),
                TaskStatus::Blocked => ev.waiting.push(reason("blocked")),
                TaskStatus::Failed => ev.attention.push(reason("failed")),
                TaskStatus::Held if task.operator_held() => ev.owner.push(reason("on hold")),
                TaskStatus::Held
                    if task.has_disk_capacity_cause()
                        || task
                            .hold_reason
                            .as_deref()
                            .is_some_and(|r| r.starts_with(crate::cache::RESOURCE_HOLD)) =>
                {
                    ev.waiting.push(reason("waiting for resources"))
                }
                TaskStatus::Held => ev.attention.push(reason("held")),
            }
        }
        inv
    }

    /// Mark incomplete source inventories without treating absence as idle.
    pub fn mark_unreadable(&mut self) {
        self.unattributed_unreadable = true;
    }

    /// A chat worker has reserved this conversation.
    pub fn busy(&self, chat: &str) -> bool {
        self.busy_chats.contains(chat)
    }
}

fn running_status(home: &Path, task: &Task) -> (Kind, &'static str) {
    use crate::run::{Liveness, RunState, RunStatus};
    match task
        .execution_runs()
        .last()
        .and_then(|id| RunState::load_under(id, home).ok())
    {
        Some(run) if task.assignment_accepts(&run) => match run.liveness_under(home, false) {
            Liveness::Live
                if run.resource_wait.is_some()
                    || (run.status == RunStatus::Landing && run.active.is_empty()) =>
            {
                (Kind::Waiting, "waiting")
            }
            Liveness::Live => (Kind::Working, "running"),
            Liveness::Dead => (Kind::NeedsAttention, "execution stopped"),
            Liveness::Unknown => (Kind::NeedsAttention, "execution unverified"),
        },
        _ => (Kind::NeedsAttention, "execution evidence unavailable"),
    }
}

fn status_word(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Done => "done",
        TaskStatus::Running => "running",
        TaskStatus::Queued => "queued",
        TaskStatus::Parked => "parked",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Failed => "failed",
        TaskStatus::Held => "held",
    }
}

fn task_detail(label: &str, task: &Task, running: &HashMap<&str, (Kind, &'static str)>) -> Detail {
    Detail {
        role: "progress",
        text: format!(
            "{label} {}: {}",
            short(&task.id),
            running
                .get(task.id.as_str())
                .map_or_else(|| status_word(task.status), |(_, word)| word)
        ),
        link: Some(Link {
            kind: "task",
            id: task.id.clone(),
        }),
    }
}

/// Task relationships support progress display, not decision deferral on their own.
fn blocker_details(
    task: &Task,
    own: [&str; 2],
    tasks: &[Task],
    by_id: &HashMap<&str, &Task>,
    running: &HashMap<&str, (Kind, &'static str)>,
    deferred: bool,
) -> Vec<Detail> {
    let mut details = Vec::new();
    match task.status {
        TaskStatus::Blocked => {
            if task.blocked_by.iter().any(|b| own.contains(&b.as_str())) {
                return details;
            }
            let reason = task
                .block_reason
                .as_deref()
                .filter(|r| !r.trim().is_empty())
                .unwrap_or("waiting on a dependency");
            details.push(Detail {
                role: "blocker",
                text: reason.to_owned(),
                link: Some(Link {
                    kind: "task",
                    id: task.id.clone(),
                }),
            });
            for dep in &task.blocked_by {
                if let Some(dep) = by_id.get(dep.as_str()) {
                    details.push(task_detail("dependency task", dep, running));
                }
            }
        }
        TaskStatus::Held if !task.operator_held() => {
            let reason = task
                .hold_reason
                .as_deref()
                .filter(|r| !r.trim().is_empty())
                .unwrap_or("machine hold");
            details.push(Detail {
                role: "blocker",
                text: reason.to_owned(),
                link: Some(Link {
                    kind: "task",
                    id: task.id.clone(),
                }),
            });
            for repair in tasks.iter().filter(|t| {
                t.followup.as_ref().and_then(|f| f.origin_task.as_deref()) == Some(task.id.as_str())
            }) {
                details.push(task_detail("follow-up task", repair, running));
            }
        }
        _ => {}
    }
    if !deferred && !details.is_empty() {
        details.push(Detail {
            role: "unknown",
            text: "whether the open decision can wait is unverified".into(),
            link: None,
        });
    }
    details
}

fn pick(items: &[Item], label: &str) -> (String, Option<Link>) {
    let first = items.first();
    let reason = match items.len() {
        0 => String::new(),
        1 => first.map(|i| i.reason.clone()).unwrap_or_default(),
        n => format!("{n} {label}"),
    };
    (reason, first.and_then(|i| i.link.clone()))
}

/// Pure status decision. Precedence: needs owner, attention / unknown, working,
/// waiting, closed, completed, idle. Blockers, linked progress, uncertain
/// decision timing and paused monitoring ride along as [`ChatStatus::details`].
pub fn derive(
    open: bool,
    ev: Option<&Evidence>,
    goals: Goals,
    thinking: bool,
    unattributed_unreadable: bool,
) -> ChatStatus {
    let mut status = primary(open, ev, goals, thinking, unattributed_unreadable);
    let mut details = Vec::new();
    if let Some(ev) = ev {
        details.extend(ev.details.iter().cloned());
    }
    if goals.monitoring_paused > 0 {
        details.push(Detail {
            role: "monitoring_paused",
            text: "goal monitoring paused: evidence recheck budget used".into(),
            link: None,
        });
    }
    if unattributed_unreadable && status.kind != Kind::Unknown {
        details.push(Detail {
            role: "unknown",
            text: "some status records are unreadable".into(),
            link: None,
        });
    }
    status.details = details;
    status
}

fn primary(
    open: bool,
    ev: Option<&Evidence>,
    goals: Goals,
    thinking: bool,
    unattributed_unreadable: bool,
) -> ChatStatus {
    let empty = Evidence::default();
    let ev = ev.unwrap_or(&empty);
    let status = |kind, reason: String, owner_count, link| ChatStatus {
        kind,
        reason,
        owner_count,
        link,
        details: Vec::new(),
    };

    let owner = ev.owner.len() + goals.owner;
    if owner > 0 {
        let (reason, link) = if ev.owner.is_empty() {
            ("goal needs your decision".to_owned(), None)
        } else {
            pick(&ev.owner, "decisions")
        };
        let reason = if owner > 1 && !ev.owner.is_empty() {
            format!("{owner} decisions")
        } else {
            reason
        };
        return status(Kind::NeedsOwner, reason, owner, link);
    }
    let only_monitoring =
        goals.monitoring_paused > 0 && ev.working.is_empty() && ev.waiting.is_empty() && !thinking;
    if !ev.attention.is_empty() || goals.paused > 0 || only_monitoring {
        let (reason, link) = if ev.attention.is_empty() {
            let why = if goals.paused > 0 {
                "goal paused"
            } else {
                "goal monitoring paused"
            };
            (why.to_owned(), None)
        } else {
            pick(&ev.attention, "need attention")
        };
        return status(Kind::NeedsAttention, reason, 0, link);
    }
    if unattributed_unreadable {
        return status(
            Kind::Unknown,
            "some status records are unreadable".into(),
            0,
            None,
        );
    }
    if thinking || !ev.working.is_empty() {
        let (reason, link) = if ev.working.is_empty() {
            ("replying".to_owned(), None)
        } else {
            pick(&ev.working, "running")
        };
        return status(Kind::Working, reason, 0, link);
    }
    if !ev.waiting.is_empty() || goals.runnable > 0 {
        let (reason, link) = if ev.waiting.is_empty() {
            ("goal turn queued".to_owned(), None)
        } else {
            pick(&ev.waiting, "waiting")
        };
        return status(Kind::Waiting, reason, 0, link);
    }
    if !open {
        return status(Kind::Closed, String::new(), 0, None);
    }
    let done = (ev.tasks > 0 && ev.tasks_done == ev.tasks && goals.waiting == 0)
        || (goals.completed > 0 && goals.waiting == 0 && ev.tasks_done == ev.tasks);
    if done {
        return status(Kind::Completed, String::new(), 0, None);
    }
    status(Kind::Idle, String::new(), 0, None)
}

impl ChatStatus {
    /// Cached rows carry this until the per-request status is filled in.
    pub fn placeholder() -> Self {
        Self {
            kind: Kind::Idle,
            reason: String::new(),
            owner_count: 0,
            link: None,
            details: Vec::new(),
        }
    }
}

impl Inventory {
    /// Status of one conversation from the shared evidence.
    pub fn status_of(&self, id: &str, open: bool, goals: Goals, thinking: bool) -> ChatStatus {
        derive(
            open,
            self.chats.get(id),
            goals,
            thinking,
            self.unattributed_unreadable,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(reason: &str) -> Item {
        Item {
            reason: reason.into(),
            link: None,
        }
    }

    #[test]
    fn owner_decision_outranks_work_and_closure() {
        let ev = Evidence {
            owner: vec![item("approve")],
            working: vec![item("task running")],
            ..Evidence::default()
        };
        let s = derive(false, Some(&ev), Goals::default(), true, false);
        assert_eq!(s.kind, Kind::NeedsOwner);
        assert_eq!(s.owner_count, 1);
    }

    #[test]
    fn precedence_walks_down_the_ladder() {
        let g = Goals::default();
        let mut ev = Evidence {
            attention: vec![item("failed")],
            working: vec![item("run")],
            waiting: vec![item("queued")],
            ..Evidence::default()
        };
        assert_eq!(
            derive(true, Some(&ev), g, false, false).kind,
            Kind::NeedsAttention
        );
        ev.attention.clear();
        assert_eq!(derive(true, Some(&ev), g, false, false).kind, Kind::Working);
        ev.working.clear();
        assert_eq!(derive(true, Some(&ev), g, false, false).kind, Kind::Waiting);
        ev.waiting.clear();
        assert_eq!(derive(true, Some(&ev), g, true, false).kind, Kind::Working);
        assert_eq!(derive(true, Some(&ev), g, false, false).kind, Kind::Idle);
        assert_eq!(derive(false, Some(&ev), g, false, false).kind, Kind::Closed);
    }

    #[test]
    fn done_task_or_waiting_goal_alone_is_not_activity() {
        let ev = Evidence {
            tasks: 1,
            tasks_done: 1,
            ..Evidence::default()
        };
        assert_eq!(
            derive(true, Some(&ev), Goals::default(), false, false).kind,
            Kind::Completed
        );
        let waiting = Goals {
            waiting: 1,
            ..Goals::default()
        };
        assert_eq!(derive(true, None, waiting, false, false).kind, Kind::Idle);
    }

    #[test]
    fn goal_owner_state_needs_owner_and_unreadable_evidence_is_unknown() {
        let g = Goals {
            owner: 1,
            ..Goals::default()
        };
        assert_eq!(derive(false, None, g, false, false).kind, Kind::NeedsOwner);
        assert_eq!(
            derive(true, None, Goals::default(), false, true).kind,
            Kind::Unknown
        );
        // Unreadable evidence never hides a proven owner decision.
        let ev = Evidence {
            owner: vec![item("a"), item("b")],
            ..Evidence::default()
        };
        let s = derive(true, Some(&ev), Goals::default(), false, true);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 2));
    }

    fn task(chat: &str, repo: &str, status: TaskStatus) -> Task {
        let mut t = Task::new(
            format!("work {chat} {repo}"),
            "text".into(),
            repo.into(),
            crate::queue::Source::Human,
        );
        t.chat = Some(chat.into());
        t.status = status;
        t
    }

    #[test]
    fn collect_counts_distinct_live_decisions_and_skips_stale_or_resolved() {
        let home = tempfile::TempDir::new().unwrap();
        let outbox = Outbox::at(home.path());
        let a = task("chat-a", "/repo", TaskStatus::Running);
        let b = task("chat-a", "/repo", TaskStatus::Done);
        let moved = task("chat-b", "/new", TaskStatus::Queued);
        outbox.file(&a, None, "s".into(), "one", "d").unwrap();
        outbox.file(&b, None, "s".into(), "two", "d").unwrap();
        let resolved = outbox.file(&moved, None, "s".into(), "old", "d").unwrap();
        outbox
            .update_decision(&resolved.id, |d| d.settle("done by hand"))
            .unwrap();
        // Filed under an earlier assignment: the task has since moved repo.
        let mut earlier = moved.clone();
        earlier.repo = "/old".into();
        outbox
            .file(&earlier, None, "s".into(), "stale", "d")
            .unwrap();

        let inv = Inventory::collect(home.path(), &[a, b, moved], &[]);
        let s = inv.status_of("chat-a", false, Goals::default(), false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 2), "{s:?}");
        assert_eq!(s.link.unwrap().kind, "decision");
        assert!(inv.needs_owner().contains("chat-a"));
        let other = inv.status_of("chat-b", true, Goals::default(), false);
        assert_eq!(other.kind, Kind::Waiting, "{other:?}");
    }

    #[test]
    fn machine_wait_and_unverified_running_are_distinct() {
        let home = tempfile::TempDir::new().unwrap();
        let mut held = task("held", "/repo", TaskStatus::Queued);
        held.hold_machine(Some("[resource] cache busy".into()));
        let running = task("running", "/repo", TaskStatus::Running);
        let inv = Inventory::collect(home.path(), &[held, running], &[]);
        assert_eq!(
            inv.status_of("held", true, Goals::default(), false).kind,
            Kind::Waiting
        );
        assert_eq!(
            inv.status_of("running", true, Goals::default(), false).kind,
            Kind::NeedsAttention
        );
    }

    #[test]
    fn failed_release_is_attention_not_automatic_wait() {
        let home = tempfile::TempDir::new().unwrap();
        let mut t = task("chat", "/repo", TaskStatus::Queued);
        t.hold_machine(Some("[release] command failed".into()));
        let inv = Inventory::collect(home.path(), &[t], &[]);
        assert_eq!(
            inv.status_of("chat", true, Goals::default(), false).kind,
            Kind::NeedsAttention
        );
    }

    #[test]
    fn only_current_landing_approval_counts() {
        let home = tempfile::TempDir::new().unwrap();
        let mut t = task("chat", "/repo", TaskStatus::Parked);
        let mut run = crate::run::RunState::new(
            t.repo.clone(),
            "main".into(),
            "base".into(),
            "task".into(),
            crate::config::Config::default(),
        );
        run.status = crate::run::RunStatus::Landing;
        t.runs.push(run.id.clone());
        let question = |summary: &str| {
            Question::new(
                run.id.clone(),
                crate::land::APPROVAL_NODE.into(),
                "approval".into(),
                summary.into(),
                String::new(),
                vec!["merge".into()],
            )
        };
        let mut old = question("old");
        old.id = "old".into();
        let mut current = question("current");
        current.id = "current".into();
        run.land_approval = Some(crate::run::LandApproval {
            question: current.id.clone(),
            head: "head".into(),
        });
        run.save_under(home.path()).unwrap();
        let inv = Inventory::collect(home.path(), &[t], &[old, current]);
        let status = inv.status_of("chat", true, Goals::default(), false);
        assert_eq!((status.kind, status.owner_count), (Kind::NeedsOwner, 1));
    }

    #[test]
    fn returning_to_same_repo_does_not_revive_old_decision() {
        let home = tempfile::TempDir::new().unwrap();
        let mut t = task("chat", "/repo", TaskStatus::Queued);
        let inquiry = Outbox::at(home.path())
            .file(&t, None, "s".into(), "old", "d")
            .unwrap();
        t.reassignments.push(crate::queue::Reassignment {
            from: "/other".into(),
            to: t.repo.clone(),
            actor: "operator".into(),
            at: inquiry.created_at,
            run_boundary: 0,
        });
        let inv = Inventory::collect(home.path(), &[t], &[]);
        assert_eq!(
            inv.status_of("chat", true, Goals::default(), false).kind,
            Kind::Waiting
        );
    }

    #[test]
    fn unreadable_inquiry_is_explicit_unknown_not_idle() {
        let home = tempfile::TempDir::new().unwrap();
        let root = home.path().join("notifications/task-inquiries");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("broken.json"), "{").unwrap();
        let inv = Inventory::collect(home.path(), &[], &[]);
        assert_eq!(
            inv.status_of("any", true, Goals::default(), false).kind,
            Kind::Unknown
        );
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    fn task(chat: &str, status: TaskStatus) -> Task {
        let mut t = Task::new(
            format!("work {chat} {status:?}"),
            "text".into(),
            "/repo".into(),
            crate::queue::Source::Human,
        );
        t.chat = Some(chat.into());
        t.status = status;
        t
    }

    fn repair_of(origin: &Task, status: TaskStatus) -> Task {
        let mut t = task("chat", status);
        t.followup = Some(crate::queue::FollowUp {
            run: "run".into(),
            origin_task: Some(origin.id.clone()),
            pr: "pr".into(),
            findings: vec![],
            generation: 1,
        });
        t
    }

    fn held_original() -> Task {
        let mut t = task("chat", TaskStatus::Queued);
        t.hold_machine(Some("PR ownership unresolved".into()));
        t
    }

    fn roles(s: &ChatStatus) -> Vec<&'static str> {
        s.details.iter().map(|d| d.role).collect()
    }

    fn collect(tasks: &[Task]) -> Inventory {
        let home = tempfile::TempDir::new().unwrap();
        let outbox = Outbox::at(home.path());
        outbox
            .file(&tasks[0], None, "s".into(), "Ctrl-Break policy", "d")
            .unwrap();
        Inventory::collect(home.path(), tasks, &[])
    }

    #[test]
    fn decision_beside_machine_hold_and_queued_followup_is_not_proven_deferred() {
        let original = held_original();
        let repair = repair_of(&original, TaskStatus::Queued);
        let inv = collect(&[original, repair]);
        let goals = Goals {
            monitoring_paused: 1,
            ..Goals::default()
        };
        let s = inv.status_of("chat", false, goals, false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));
        assert_eq!(
            roles(&s),
            ["blocker", "progress", "unknown", "monitoring_paused"],
            "{s:?}"
        );
        assert!(s.link.as_ref().is_some_and(|l| l.kind == "decision"));
        assert!(s.details[1].text.contains("queued"));
        assert_eq!(s.details[0].text, "PR ownership unresolved");
        assert!(s.details[2].text.contains("unverified"));
        assert!(inv.needs_owner().contains("chat"));
    }

    #[test]
    fn explicit_prerequisite_defers_only_its_own_decision_while_current() {
        let home = tempfile::TempDir::new().unwrap();
        let outbox = Outbox::at(home.path());
        let mut original = held_original();
        let mut repair = repair_of(&original, TaskStatus::Queued);
        let prerequisite =
            crate::task_decision::DecisionPrerequisite::capture(&original, &repair).unwrap();
        let inquiry = outbox
            .file_with_prerequisite(
                &original,
                None,
                "s".into(),
                ("policy", Some(prerequisite)),
                "Ctrl-Break policy",
                "Wait for ownership repair first",
            )
            .unwrap();
        let goals = Goals {
            monitoring_paused: 1,
            ..Goals::default()
        };
        let collect = |original: &Task, repair: &Task| {
            Inventory::collect(home.path(), &[original.clone(), repair.clone()], &[])
        };
        let inv = collect(&original, &repair);
        let s = inv.status_of("chat", false, goals, false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsAttention, 0));
        assert!(inv.needs_owner().is_empty());
        assert!(inv.open_decisions().contains("chat"));
        assert!(s.details.iter().any(|d| d.role == "deferred_decision"
            && d.link.as_ref().is_some_and(|l| l.id == inquiry.id)));
        assert!(roles(&s).contains(&"monitoring_paused"));
        assert!(roles(&s).contains(&"blocker"));
        assert!(
            s.details
                .iter()
                .any(|d| d.role == "progress" && d.text.contains("queued"))
        );

        // Missing execution evidence must neither claim progress nor hide the question.
        repair.status = TaskStatus::Running;
        let s = collect(&original, &repair).status_of("chat", true, goals, false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));
        assert!(
            s.details
                .iter()
                .any(|d| d.text.contains("execution evidence unavailable"))
        );
        assert!(!roles(&s).contains(&"deferred_decision"));

        repair.status = TaskStatus::Queued;
        outbox
            .file(&original, None, "s".into(), "Independent approval", "")
            .unwrap();
        let s = collect(&original, &repair).status_of("chat", true, goals, false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));
        assert!(roles(&s).contains(&"deferred_decision"));

        original.hold_reason = Some("Different hold".into());
        let s = collect(&original, &repair).status_of("chat", true, goals, false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 2));
        assert!(!roles(&s).contains(&"deferred_decision"));
    }

    #[test]
    fn finished_or_failed_followup_does_not_change_owner_status() {
        for end in [TaskStatus::Done, TaskStatus::Failed] {
            let original = held_original();
            let repair = repair_of(&original, end);
            let inv = collect(&[original, repair]);
            let s = inv.status_of("chat", true, Goals::default(), false);
            assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));
            assert!(inv.needs_owner().contains("chat"));
        }
    }

    #[test]
    fn machine_hold_without_linked_repair_stays_actionable() {
        let inv = collect(&[held_original()]);
        let s = inv.status_of("chat", true, Goals::default(), false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));
        assert_eq!(roles(&s), ["blocker", "unknown"]);
    }

    #[test]
    fn independent_decision_beside_running_work_stays_needs_owner() {
        let mut asking = task("chat", TaskStatus::Running);
        asking.runs.clear();
        let inv = collect(&[asking]);
        let s = inv.status_of("chat", true, Goals::default(), false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));
        assert!(s.details.is_empty(), "{s:?}");
    }

    #[test]
    fn blocked_on_the_decision_itself_or_unverifiable_blocker_is_not_deferred() {
        let mut waits = task("chat", TaskStatus::Queued);
        waits.blocked_by = vec!["missing-task".into()];
        waits.status = TaskStatus::Blocked;
        let inv = collect(&[waits]);
        let s = inv.status_of("chat", true, Goals::default(), false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));
        assert!(roles(&s).contains(&"unknown"), "{s:?}");

        let home = tempfile::TempDir::new().unwrap();
        let mut own = task("chat", TaskStatus::Queued);
        let other = task("chat", TaskStatus::Queued);
        let inquiry = Outbox::at(home.path())
            .file(&own, None, "s".into(), "q", "d")
            .unwrap();
        own.status = TaskStatus::Blocked;
        own.blocked_by = vec![inquiry.id.clone(), other.id.clone()];
        let inv = Inventory::collect(home.path(), &[own, other], &[]);
        let s = inv.status_of("chat", true, Goals::default(), false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));

        // Even a live prerequisite does not establish the purpose of a
        // separate approval on the blocked task.
        let mut waiting = task("chat", TaskStatus::Blocked);
        let dependency = task("chat", TaskStatus::Queued);
        waiting.blocked_by = vec![dependency.id.clone()];
        let inv = collect(&[waiting, dependency]);
        let s = inv.status_of("chat", true, Goals::default(), false);
        assert_eq!((s.kind, s.owner_count), (Kind::NeedsOwner, 1));
        assert_eq!(roles(&s), ["blocker", "progress", "unknown"]);
        assert!(inv.needs_owner().contains("chat"));
    }

    #[test]
    fn budget_paused_goal_is_monitoring_not_owner_and_stays_visible() {
        let mut goal: crate::chat_goal::Goal = serde_json::from_value(serde_json::json!({
            "id":"goal","purpose":"deliver the requested patch","scope":"one task",
            "condition":{"description":"merge the reviewed head","kind":"runs_merged"},
            "state":"paused","step":crate::chat_goal::RECHECK_PAUSE_STEP,
            "source_turn":0,"owner_input":"land this patch",
            "tasks":[],"runs":["run"],"watches":[],"evidence":"","wake":0,"handled":0,
            "started":null,"wakes":0,"last_checked":null,"fingerprint":"",
            "rechecks":crate::chat_goal::RECHECK_BUDGET
        }))
        .unwrap();
        let g = Goals::of(std::slice::from_ref(&goal));
        let waiting = Evidence {
            waiting: vec![Item {
                reason: "queued".into(),
                link: None,
            }],
            ..Evidence::default()
        };
        let s = derive(true, Some(&waiting), g, false, false);
        assert_eq!(s.kind, Kind::Waiting);
        assert_eq!(roles(&s), ["monitoring_paused"]);
        let alone = derive(true, None, g, false, false);
        assert_eq!(alone.kind, Kind::NeedsAttention);
        assert_eq!(alone.reason, "goal monitoring paused");

        goal.step = "Continuation failed; inspect the retained result before retrying".into();
        let g = Goals::of(&[goal]);
        let s = derive(true, Some(&waiting), g, false, false);
        assert_eq!(s.kind, Kind::NeedsAttention);
        assert_eq!(s.reason, "goal paused");
        assert!(!roles(&s).contains(&"monitoring_paused"));
    }

    #[test]
    fn unreadable_records_are_listed_beside_an_actionable_decision() {
        let ev = Evidence {
            owner: vec![Item {
                reason: "approve".into(),
                link: None,
            }],
            ..Evidence::default()
        };
        let s = derive(true, Some(&ev), Goals::default(), false, true);
        assert_eq!(s.kind, Kind::NeedsOwner);
        assert_eq!(roles(&s), ["unknown"]);
    }

    #[test]
    fn wire_shape_omits_empty_detail_fields() {
        let json = serde_json::to_value(ChatStatus::placeholder()).unwrap();
        assert!(json.get("details").is_none());
    }
}
