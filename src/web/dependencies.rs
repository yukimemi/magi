//! Read-only projection for the Dependencies web UI (`GET /api/dependencies`).
//!
//! Built directly from [`crate::blockers::Inventory`] so reference resolution,
//! status classification, decision routing, and destinations never diverge
//! from the server's authoritative rules. Scheduling and dependency semantics
//! are never mutated here.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::*;
use crate::ask::QuestionStatus;
use crate::blockers::{BlockerView, Inventory, ResolvedBlocker};
use crate::queue::{HoldSource, Task, TaskStatus};
use crate::triage::RecoveryIndex;

#[derive(Debug, Serialize)]
pub(super) struct DependenciesView {
    complete: bool,
    generated_at: String,
    summary: DependencySummary,
    components: Vec<ComponentSummary>,
    cycles: Vec<CycleSummary>,
    roots: Vec<RootBlockerView>,
    nodes: Vec<DependencyNode>,
    edges: Vec<DependencyEdge>,
}

#[derive(Debug, Default, Serialize)]
struct DependencySummary {
    blocked_tasks: usize,
    total_nodes: usize,
    task_nodes: usize,
    question_nodes: usize,
    issue_nodes: usize,
    edge_count: usize,
    root_count: usize,
    action_root_count: usize,
    progressing_root_count: usize,
    settling_root_count: usize,
    cycle_count: usize,
    component_count: usize,
    repos: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ComponentSummary {
    id: usize,
    anchor: String,
    blocked_count: usize,
    node_count: usize,
    root_keys: Vec<String>,
    has_cycle: bool,
    has_action_needed: bool,
    repos: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CycleSummary {
    key: String,
    component_id: usize,
    members: Vec<String>,
    external_blockers: Vec<String>,
    direct_dependents: Vec<String>,
    all_affected: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RootBlockerView {
    key: String,
    kind: &'static str,
    bucket: &'static str,
    status: String,
    title: String,
    short_id: String,
    repo: Option<String>,
    repo_path: Option<String>,
    reason: Option<String>,
    hold_source: Option<String>,
    next: String,
    resolves_itself: bool,
    destination: Option<DestinationView>,
    question_routing: Option<&'static str>,
    component_id: usize,
    node_keys: Vec<String>,
    external_blockers: Vec<String>,
    direct_dependents: Vec<String>,
    all_affected: Vec<String>,
    direct_affected: usize,
    total_affected: usize,
    stuck_affected: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct DestinationView {
    route: &'static str,
    id: String,
    href: String,
    label: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct RecoveryDecisionView {
    id: String,
    short_id: String,
    status: String,
    summary: String,
    next: String,
    resolves_itself: bool,
    destination: Option<DestinationView>,
}

#[derive(Debug, Serialize)]
struct DependencyNode {
    key: String,
    id: String,
    short_id: String,
    kind: &'static str,
    status: String,
    title: String,
    repo: Option<String>,
    repo_path: Option<String>,
    reason: Option<String>,
    hold_source: Option<String>,
    next: String,
    resolves_itself: bool,
    destination: Option<DestinationView>,
    question_routing: Option<&'static str>,
    recovery_decisions: Vec<RecoveryDecisionView>,
    component_id: usize,
    cycle_id: Option<String>,
    is_root_blocker: bool,
    root_bucket: Option<&'static str>,
    is_stuck: bool,
    stuck_roots: Vec<String>,
    upstream_ids: Vec<String>,
    downstream_ids: Vec<String>,
    upstream_count: usize,
    downstream_count: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct DependencyEdge {
    from: String,
    to: String,
    raw_ref: String,
    in_cycle: bool,
}

struct NodeDraft {
    key: String,
    id: String,
    short_id: String,
    kind: &'static str,
    status: String,
    title: String,
    repo: Option<String>,
    repo_path: Option<String>,
    reason: Option<String>,
    hold_source: Option<String>,
    next: String,
    resolves_itself: bool,
    destination: Option<DestinationView>,
    question_routing: Option<&'static str>,
    recovery_decisions: Vec<RecoveryDecisionView>,
}

/// `GET /api/dependencies` - read-only root-blocker overview and relationship
/// projection over the live queue and question stores.
pub(super) async fn dependencies_get(
    State(ui): State<Arc<Ui>>,
) -> ApiResult<Json<DependenciesView>> {
    blocking(move || {
        let inv = Inventory::load(&ui.queue, &ui.questions);
        let unreadable = inv.overview_unreadable(&ui.queue, &ui.questions)?;
        let mut view =
            build_from_inventory(&inv, Some(&ui.questions), Timestamp::now().to_string());
        view.complete &= unreadable == 0;
        Ok(Json(view))
    })
    .await
}

fn short_id(id: &str) -> String {
    id.split('-').next_back().unwrap_or(id).to_owned()
}

fn repo_display(path: &std::path::Path) -> Option<String> {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty());
    name.or_else(|| {
        let s = path.to_string_lossy().into_owned();
        (!s.is_empty()).then_some(s)
    })
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

fn task_title(task: &Task) -> String {
    let trimmed = task.title.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    first_non_empty_line(&task.instruction)
        .unwrap_or_else(|| format!("Task {}", short_id(&task.id)))
}

fn destination_view(dest: Option<(&'static str, String)>) -> Option<DestinationView> {
    let (route, id) = dest?;
    let label = match route {
        "tasks" => "Open task",
        "questions" => "Open question",
        "chat" => "Open owning chat",
        _ => "Open details",
    };
    let href = id_links::page_href(route, &id);
    Some(DestinationView {
        route,
        id,
        href,
        label,
    })
}

fn task_hold_source(task: &Task) -> Option<String> {
    if task.status != TaskStatus::Held {
        return None;
    }
    if task.has_disk_capacity_cause() || crate::triage::disk_wait_eligible(task) {
        return Some("disk_wait".to_owned());
    }
    task.hold_source.map(|s| s.label().to_owned())
}

fn task_reason(task: &Task) -> Option<String> {
    let candidate = match task.status {
        TaskStatus::Blocked => task.block_reason.as_deref(),
        TaskStatus::Held => task.hold_reason.as_deref().or(task.last_error.as_deref()),
        TaskStatus::Parked => task.park_reason.as_deref(),
        TaskStatus::Failed => task.last_error.as_deref(),
        _ => None,
    };
    candidate
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn task_next(task: &Task, in_cycle: bool) -> (bool, String) {
    if in_cycle {
        return (
            false,
            "Dependency cycle: inspect the linked task and use task triage or its owning chat to correct the wait. A cycle cannot complete on its own.".to_owned(),
        );
    }
    match task.status {
        TaskStatus::Done => (
            true,
            "Completed; waiting for the scheduler to reconcile this dependency.".to_owned(),
        ),
        TaskStatus::Queued | TaskStatus::Running | TaskStatus::Failed | TaskStatus::Parked => (
            true,
            "This dependency is still progressing or awaiting scheduler retry. No operator action is needed for this blocker; wait for it to complete.".to_owned(),
        ),
        TaskStatus::Held => {
            let msg = match task.hold_source {
                Some(HoldSource::Manual) => "Manual hold: inspect the task and explicitly release it when ready.",
                Some(HoldSource::Machine)
                    if task.has_disk_capacity_cause() || crate::triage::disk_wait_eligible(task) =>
                {
                    "Disk wait (automatically monitored): resumes when disk floors and output reservations permit, unless a recovery decision is pending."
                }
                Some(HoldSource::Machine) => {
                    "Machine hold: inspect the task or resolve its recovery decision in the owning task chat."
                }
                None => "Held task: inspect the recorded reason and recovery controls before releasing.",
            };
            (false, msg.to_owned())
        }
        TaskStatus::Blocked => {
            if task.blocked_by.is_empty() {
                (
                    false,
                    "Task is marked blocked with no recorded dependencies. Inspect the task or run task triage.".to_owned(),
                )
            } else {
                (
                    false,
                    "Waiting on upstream prerequisites listed above before this task can resume.".to_owned(),
                )
            }
        }
    }
}

fn recovery_decisions_for(
    task: &Task,
    recovery: Option<&RecoveryIndex>,
) -> Vec<RecoveryDecisionView> {
    let Some(recovery) = recovery else {
        return Vec::new();
    };
    if !matches!(task.status, TaskStatus::Held | TaskStatus::Blocked) {
        return Vec::new();
    }
    Inventory::recovery_views(task, recovery)
        .into_iter()
        .map(|view| RecoveryDecisionView {
            short_id: short_id(&view.id),
            id: view.id,
            status: view.state,
            summary: view
                .reason
                .unwrap_or_else(|| "Recovery decision".to_owned()),
            next: view.next,
            resolves_itself: view.resolves_itself,
            destination: destination_view(view.destination),
        })
        .collect()
}

fn make_task_draft(task: &Task, recovery: Option<&RecoveryIndex>) -> NodeDraft {
    let (resolves_itself, next) = task_next(task, false);
    NodeDraft {
        key: task.id.clone(),
        id: task.id.clone(),
        short_id: short_id(&task.id),
        kind: "task",
        status: task.status.as_str().to_owned(),
        title: task_title(task),
        repo: repo_display(&task.repo),
        repo_path: Some(task.repo.display().to_string()),
        reason: task_reason(task),
        hold_source: task_hold_source(task),
        next,
        resolves_itself,
        destination: destination_view(Some(("tasks", task.id.clone()))),
        question_routing: None,
        recovery_decisions: recovery_decisions_for(task, recovery),
    }
}

fn make_decision_draft(
    key: String,
    id: String,
    status: QuestionStatus,
    summary: String,
    routed_task: Option<String>,
    routed_chat: Option<String>,
    view: BlockerView,
) -> NodeDraft {
    let routing = if routed_task.is_some() {
        if routed_chat.is_some() {
            Some("routed_chat")
        } else {
            Some("pending_delivery")
        }
    } else {
        Some("direct")
    };
    let title = if summary.trim().is_empty() {
        format!("Question {}", short_id(&id))
    } else {
        summary.trim().to_owned()
    };
    NodeDraft {
        key,
        short_id: short_id(&id),
        id,
        kind: "question",
        status: status.as_str().to_owned(),
        title,
        repo: None,
        repo_path: None,
        reason: None,
        hold_source: None,
        next: view.next,
        resolves_itself: view.resolves_itself,
        destination: destination_view(view.destination),
        question_routing: routing,
        recovery_decisions: Vec::new(),
    }
}

fn make_missing_draft(raw_ref: &str) -> NodeDraft {
    NodeDraft {
        key: format!("missing:{raw_ref}"),
        id: raw_ref.to_owned(),
        short_id: short_id(raw_ref),
        kind: "missing",
        status: "missing".to_owned(),
        title: format!("Missing reference: {raw_ref}"),
        repo: None,
        repo_path: None,
        reason: Some(format!("No task or question matches `{raw_ref}`.")),
        hold_source: None,
        next: "Inspect the dependency reference with magi task triage; missing records cannot safely be treated as resolved.".to_owned(),
        resolves_itself: false,
        destination: None,
        question_routing: None,
        recovery_decisions: Vec::new(),
    }
}

fn make_unavailable_draft(raw_ref: &str, ambiguous: bool, complete: bool) -> NodeDraft {
    let (prefix, status, title, reason) = if ambiguous {
        (
            "ambiguous",
            "ambiguous",
            format!("Ambiguous reference: {raw_ref}"),
            format!(
                "Short reference `{raw_ref}` matches more than one record across queue/question stores."
            ),
        )
    } else if !complete {
        (
            "unavailable",
            "unavailable",
            format!("Unresolved reference (partial scan): {raw_ref}"),
            format!("Store scan was incomplete, so `{raw_ref}` cannot be verified safely."),
        )
    } else {
        (
            "unavailable",
            "unavailable",
            format!("Unavailable reference: {raw_ref}"),
            format!("Referenced record `{raw_ref}` is unreadable or removed."),
        )
    };
    NodeDraft {
        key: format!("{prefix}:{raw_ref}"),
        id: raw_ref.to_owned(),
        short_id: short_id(raw_ref),
        kind: "unavailable",
        status: status.to_owned(),
        title,
        repo: None,
        repo_path: None,
        reason: Some(reason),
        hold_source: None,
        next: "Inspect the dependency reference with magi task triage; unavailable or ambiguous records cannot safely be treated as resolved.".to_owned(),
        resolves_itself: false,
        destination: None,
        question_routing: None,
        recovery_decisions: Vec::new(),
    }
}

fn root_bucket_for_node(draft: &NodeDraft) -> &'static str {
    match draft.kind {
        "missing" | "unavailable" => "action",
        "question" => match draft.status.as_str() {
            "answered" => "settling",
            _ => "action",
        },
        "task" => match draft.status.as_str() {
            "done" => "settling",
            "queued" | "running" | "failed" | "parked" => "progressing",
            _ => "action",
        },
        _ => "action",
    }
}

fn bucket_rank(bucket: &str) -> u8 {
    match bucket {
        "action" => 0,
        "progressing" => 1,
        "settling" => 2,
        _ => 3,
    }
}

fn kind_rank(kind: &str) -> u8 {
    match kind {
        "cycle" => 0,
        "missing" => 1,
        "unavailable" => 2,
        "question" => 3,
        "task" => 4,
        _ => 5,
    }
}

/// Tarjan's strongly connected components over a deterministic adjacency map.
fn tarjan_sccs(nodes: &[String], out_edges: &BTreeMap<String, Vec<String>>) -> Vec<Vec<String>> {
    struct State<'a> {
        index: usize,
        indices: BTreeMap<&'a str, usize>,
        lowlink: BTreeMap<&'a str, usize>,
        on_stack: BTreeSet<&'a str>,
        stack: Vec<&'a str>,
        out: Vec<Vec<String>>,
    }

    fn strongconnect<'a>(
        v: &'a str,
        out_edges: &'a BTreeMap<String, Vec<String>>,
        st: &mut State<'a>,
    ) {
        let idx = st.index;
        st.index += 1;
        st.indices.insert(v, idx);
        st.lowlink.insert(v, idx);
        st.stack.push(v);
        st.on_stack.insert(v);

        if let Some(neighbors) = out_edges.get(v) {
            for w in neighbors {
                let w_str = w.as_str();
                if !st.indices.contains_key(w_str) {
                    strongconnect(w_str, out_edges, st);
                    let low_w = st.lowlink[w_str];
                    let low_v = st.lowlink.get_mut(v).expect("visited");
                    if low_w < *low_v {
                        *low_v = low_w;
                    }
                } else if st.on_stack.contains(w_str) {
                    let idx_w = st.indices[w_str];
                    let low_v = st.lowlink.get_mut(v).expect("visited");
                    if idx_w < *low_v {
                        *low_v = idx_w;
                    }
                }
            }
        }

        if st.lowlink[v] == st.indices[v] {
            let mut comp = Vec::new();
            while let Some(w) = st.stack.pop() {
                st.on_stack.remove(w);
                comp.push(w.to_owned());
                if w == v {
                    break;
                }
            }
            comp.sort();
            st.out.push(comp);
        }
    }

    let mut st = State {
        index: 0,
        indices: BTreeMap::new(),
        lowlink: BTreeMap::new(),
        on_stack: BTreeSet::new(),
        stack: Vec::new(),
        out: Vec::new(),
    };
    for node in nodes {
        if !st.indices.contains_key(node.as_str()) {
            strongconnect(node.as_str(), out_edges, &mut st);
        }
    }
    st.out
}

/// Compute the auxiliary stuck indicator on the condensed graph. Tarjan emits
/// prerequisites before their dependents, so each component is evaluated once.
fn stuck_components(
    sccs: &[Vec<String>],
    out_edges: &BTreeMap<String, Vec<String>>,
    drafts: &BTreeMap<String, NodeDraft>,
    cycle_of: &BTreeMap<String, String>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut stuck: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for members in sccs {
        let first = &members[0];
        if drafts[first].kind != "task" || drafts[first].status != "blocked" {
            continue;
        }
        let mut roots = BTreeSet::new();
        if cycle_of.contains_key(first) {
            roots.insert(first.clone());
        }
        let mut moving = false;
        for key in members {
            for target in &out_edges[key] {
                if members.binary_search(target).is_ok() {
                    continue;
                }
                let dep = &drafts[target];
                match (dep.kind, dep.status.as_str()) {
                    ("task", "done") | ("question", "answered") => {}
                    ("task", "held") => {
                        roots.insert(dep.id.clone());
                    }
                    ("task", "blocked") => match stuck.get(target) {
                        Some(upstream) => roots.extend(upstream.iter().cloned()),
                        None => moving = true,
                    },
                    _ => moving = true,
                }
            }
        }
        if !moving && !roots.is_empty() {
            for key in members {
                stuck.insert(key.clone(), roots.clone());
            }
        }
    }
    stuck
}

fn reachable_excluding_start(start: &str, adj: &BTreeMap<String, Vec<String>>) -> BTreeSet<String> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    let mut self_loop = false;
    if let Some(nexts) = adj.get(start) {
        for next in nexts {
            if next == start {
                self_loop = true;
            } else if visited.insert(next.clone()) {
                queue.push_back(next.clone());
            }
        }
    }
    while let Some(cur) = queue.pop_front() {
        if let Some(nexts) = adj.get(&cur) {
            for next in nexts {
                if next != start && visited.insert(next.clone()) {
                    queue.push_back(next.clone());
                }
            }
        }
    }
    if self_loop {
        visited.insert(start.to_owned());
    }
    visited
}

fn affected_blocked_tasks(
    seeds: &[String],
    in_edges: &BTreeMap<String, Vec<String>>,
    drafts: &BTreeMap<String, NodeDraft>,
) -> BTreeSet<String> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    let mut affected = BTreeSet::new();
    for seed in seeds {
        if visited.insert(seed.clone()) {
            queue.push_back(seed.clone());
        }
        if drafts
            .get(seed)
            .is_some_and(|n| n.kind == "task" && n.status == "blocked")
        {
            affected.insert(seed.clone());
        }
    }
    while let Some(cur) = queue.pop_front() {
        if let Some(parents) = in_edges.get(&cur) {
            for p in parents {
                if drafts
                    .get(p)
                    .is_some_and(|n| n.kind == "task" && n.status == "blocked")
                {
                    affected.insert(p.clone());
                }
                if visited.insert(p.clone()) {
                    queue.push_back(p.clone());
                }
            }
        }
    }
    affected
}

pub(crate) fn build_from_inventory(
    inv: &Inventory,
    questions: Option<&ask::Questions>,
    generated_at: String,
) -> DependenciesView {
    let recovery = questions.map(RecoveryIndex::load);
    let mut drafts: BTreeMap<String, NodeDraft> = BTreeMap::new();
    let mut edge_map: BTreeMap<(String, String), String> = BTreeMap::new();

    // Only actively `blocked` tasks contribute outgoing wait edges; stale
    // `blocked_by` values left on non-blocked tasks never appear as active waits.
    for task in inv.tasks().values() {
        if task.status != TaskStatus::Blocked {
            continue;
        }
        drafts
            .entry(task.id.clone())
            .or_insert_with(|| make_task_draft(task, recovery.as_ref()));
        for raw_ref in &task.blocked_by {
            let target_key = match inv.resolve_blocker(raw_ref) {
                ResolvedBlocker::Task(dep) => {
                    drafts
                        .entry(dep.id.clone())
                        .or_insert_with(|| make_task_draft(dep, recovery.as_ref()));
                    dep.id.clone()
                }
                ResolvedBlocker::Decision(d) => {
                    let key = if inv.tasks().contains_key(&d.id) {
                        format!("question:{}", d.id)
                    } else {
                        d.id.clone()
                    };
                    drafts.entry(key.clone()).or_insert_with(|| {
                        make_decision_draft(
                            key.clone(),
                            d.id,
                            d.status,
                            d.summary,
                            d.routed_task,
                            d.routed_chat,
                            d.view,
                        )
                    });
                    key
                }
                ResolvedBlocker::Missing => {
                    let draft = make_missing_draft(raw_ref);
                    let key = draft.key.clone();
                    drafts.entry(key.clone()).or_insert(draft);
                    key
                }
                ResolvedBlocker::Ambiguous => {
                    let draft = make_unavailable_draft(raw_ref, true, inv.is_complete());
                    let key = draft.key.clone();
                    drafts.entry(key.clone()).or_insert(draft);
                    key
                }
                ResolvedBlocker::Unavailable => {
                    let draft = make_unavailable_draft(raw_ref, false, inv.is_complete());
                    let key = draft.key.clone();
                    drafts.entry(key.clone()).or_insert(draft);
                    key
                }
            };
            edge_map
                .entry((task.id.clone(), target_key))
                .or_insert_with(|| raw_ref.clone());
        }
    }

    if drafts.is_empty() {
        return DependenciesView {
            complete: inv.is_complete(),
            generated_at,
            summary: DependencySummary::default(),
            components: Vec::new(),
            cycles: Vec::new(),
            roots: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
        };
    }

    let node_keys: Vec<String> = drafts.keys().cloned().collect();
    let mut out_edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut in_edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in &node_keys {
        out_edges.insert(key.clone(), Vec::new());
        in_edges.insert(key.clone(), Vec::new());
    }
    for (from, to) in edge_map.keys() {
        out_edges.get_mut(from).expect("node").push(to.clone());
        in_edges.get_mut(to).expect("node").push(from.clone());
    }

    // 1. SCC detection for cycles (including self-loops).
    let sccs = tarjan_sccs(&node_keys, &out_edges);
    let mut cycle_of: BTreeMap<String, String> = BTreeMap::new();
    let mut cycle_members_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for comp in &sccs {
        let is_cycle = comp.len() > 1
            || (comp.len() == 1
                && out_edges
                    .get(&comp[0])
                    .is_some_and(|outs| outs.iter().any(|target| target == &comp[0])));
        if !is_cycle {
            continue;
        }
        let cycle_key = format!("cycle:{}", comp[0]);
        for member in comp {
            cycle_of.insert(member.clone(), cycle_key.clone());
        }
        cycle_members_map.insert(cycle_key, comp.clone());
    }

    // Update cycle member task guidance so `next` accurately names the cycle.
    for (key, draft) in &mut drafts {
        if cycle_of.contains_key(key)
            && draft.kind == "task"
            && let Some(task) = inv.tasks().get(&draft.id)
        {
            let (resolves, next) = task_next(task, true);
            draft.resolves_itself = resolves;
            draft.next = next;
        }
    }

    // 2. Weakly connected components.
    let mut raw_components: Vec<Vec<String>> = Vec::new();
    let mut seen_comp = BTreeSet::new();
    for start in &node_keys {
        if !seen_comp.insert(start.clone()) {
            continue;
        }
        let mut comp = Vec::new();
        let mut q = VecDeque::new();
        q.push_back(start.clone());
        while let Some(cur) = q.pop_front() {
            comp.push(cur.clone());
            for neighbor in out_edges[&cur].iter().chain(in_edges[&cur].iter()) {
                if seen_comp.insert(neighbor.clone()) {
                    q.push_back(neighbor.clone());
                }
            }
        }
        comp.sort();
        raw_components.push(comp);
    }

    // Determine whether each raw component has an action-needed root or cycle.
    let component_has_action = |members: &[String]| -> bool {
        members.iter().any(|k| {
            cycle_of.contains_key(k)
                || (out_edges[k].is_empty() && root_bucket_for_node(&drafts[k]) == "action")
        })
    };
    let component_blocked_count = |members: &[String]| -> usize {
        members
            .iter()
            .filter(|k| {
                let d = &drafts[*k];
                d.kind == "task" && d.status == "blocked"
            })
            .count()
    };

    raw_components.sort_by_key(|members| {
        (
            !component_has_action(members),
            Reverse(component_blocked_count(members)),
            members[0].clone(),
        )
    });

    let mut component_of: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, members) in raw_components.iter().enumerate() {
        let comp_id = idx + 1;
        for m in members {
            component_of.insert(m.clone(), comp_id);
        }
    }

    // 3. Auxiliary stuck indicator, without enumerating paths into cycles.
    let stuck_map = stuck_components(&sccs, &out_edges, &drafts, &cycle_of);

    // 4. Build CycleSummary and cycle RootBlockerViews.
    let mut cycles: Vec<CycleSummary> = Vec::new();
    let mut roots: Vec<RootBlockerView> = Vec::new();
    let mut root_keys_by_comp: BTreeMap<usize, Vec<String>> = BTreeMap::new();

    for (cycle_key, members) in &cycle_members_map {
        let member_set: BTreeSet<&str> = members.iter().map(String::as_str).collect();
        let mut external_blockers = BTreeSet::new();
        let mut direct_dependents = BTreeSet::new();
        for m in members {
            for target in &out_edges[m] {
                if !member_set.contains(target.as_str()) {
                    external_blockers.insert(target.clone());
                }
            }
            for dep in &in_edges[m] {
                if !member_set.contains(dep.as_str()) {
                    direct_dependents.insert(dep.clone());
                }
            }
        }
        let all_affected: Vec<String> = affected_blocked_tasks(members, &in_edges, &drafts)
            .into_iter()
            .collect();
        let comp_id = component_of[&members[0]];
        let external_vec: Vec<String> = external_blockers.into_iter().collect();
        let direct_vec: Vec<String> = direct_dependents.into_iter().collect();
        let stuck_affected = all_affected
            .iter()
            .filter(|id| stuck_map.contains_key(*id))
            .count();

        let first = &drafts[&members[0]];
        let title = if members.len() == 1 {
            format!("Self-dependency cycle: {}", first.title)
        } else {
            format!(
                "Dependency cycle ({} tasks): {}",
                members.len(),
                members
                    .iter()
                    .map(|k| drafts[k].short_id.as_str())
                    .collect::<Vec<_>>()
                    .join(" ↔ ")
            )
        };
        let reason = if external_vec.is_empty() {
            Some(
                "Circular wait: every task in this cycle waits on another member of the cycle."
                    .to_owned(),
            )
        } else {
            Some(format!(
                "Circular wait among {} tasks, plus {} external prerequisite(s) outside the cycle.",
                members.len(),
                external_vec.len()
            ))
        };
        let mut repos_in_cycle: Vec<String> = members
            .iter()
            .filter_map(|k| drafts[k].repo.clone())
            .collect();
        repos_in_cycle.sort();
        repos_in_cycle.dedup();
        let repo = match repos_in_cycle.len() {
            0 => None,
            1 => Some(repos_in_cycle[0].clone()),
            _ => Some(repos_in_cycle.join(", ")),
        };

        cycles.push(CycleSummary {
            key: cycle_key.clone(),
            component_id: comp_id,
            members: members.clone(),
            external_blockers: external_vec.clone(),
            direct_dependents: direct_vec.clone(),
            all_affected: all_affected.clone(),
        });

        roots.push(RootBlockerView {
            key: cycle_key.clone(),
            kind: "cycle",
            bucket: "action",
            status: "cycle".to_owned(),
            title,
            short_id: first.short_id.clone(),
            repo,
            repo_path: first.repo_path.clone(),
            reason,
            hold_source: None,
            next: "Dependency cycle: inspect the linked tasks and use task triage or an owning chat to break the wait. A cycle cannot complete on its own.".to_owned(),
            resolves_itself: false,
            destination: first.destination.clone(),
            question_routing: None,
            component_id: comp_id,
            node_keys: members.clone(),
            external_blockers: external_vec,
            direct_affected: members.len() + direct_vec.len(),
            total_affected: all_affected.len(),
            direct_dependents: direct_vec,
            all_affected,
            stuck_affected,
        });
    }

    // 5. Non-cycle sink root blockers (nodes with no outgoing wait edges).
    let mut node_root_bucket: BTreeMap<String, &'static str> = BTreeMap::new();
    for key in &node_keys {
        if cycle_of.contains_key(key) || !out_edges[key].is_empty() {
            continue;
        }
        let draft = &drafts[key];
        let bucket = root_bucket_for_node(draft);
        node_root_bucket.insert(key.clone(), bucket);

        let direct_dependents: Vec<String> = in_edges[key]
            .iter()
            .filter(|dep| {
                drafts
                    .get(*dep)
                    .is_some_and(|n| n.kind == "task" && n.status == "blocked")
            })
            .cloned()
            .collect();
        let all_affected: Vec<String> =
            affected_blocked_tasks(std::slice::from_ref(key), &in_edges, &drafts)
                .into_iter()
                .collect();
        let stuck_affected = all_affected
            .iter()
            .filter(|id| stuck_map.contains_key(*id))
            .count();
        let comp_id = component_of[key];

        roots.push(RootBlockerView {
            key: key.clone(),
            kind: draft.kind,
            bucket,
            status: draft.status.clone(),
            title: draft.title.clone(),
            short_id: draft.short_id.clone(),
            repo: draft.repo.clone(),
            repo_path: draft.repo_path.clone(),
            reason: draft.reason.clone(),
            hold_source: draft.hold_source.clone(),
            next: draft.next.clone(),
            resolves_itself: draft.resolves_itself,
            destination: draft.destination.clone(),
            question_routing: draft.question_routing,
            component_id: comp_id,
            node_keys: vec![key.clone()],
            external_blockers: Vec::new(),
            direct_affected: direct_dependents.len(),
            total_affected: all_affected.len(),
            direct_dependents,
            all_affected,
            stuck_affected,
        });
    }

    // Deterministic priority order: action -> progressing -> settling,
    // highest impact first within each bucket.
    roots.sort_by_key(|r| {
        (
            bucket_rank(r.bucket),
            Reverse(r.total_affected),
            kind_rank(r.kind),
            r.key.clone(),
        )
    });
    for root in &roots {
        root_keys_by_comp
            .entry(root.component_id)
            .or_default()
            .push(root.key.clone());
    }

    // 6. Component summaries.
    let mut components = Vec::with_capacity(raw_components.len());
    for (idx, members) in raw_components.iter().enumerate() {
        let comp_id = idx + 1;
        let mut repos: Vec<String> = members
            .iter()
            .filter_map(|k| drafts[k].repo.clone())
            .collect();
        repos.sort();
        repos.dedup();
        components.push(ComponentSummary {
            id: comp_id,
            anchor: members[0].clone(),
            blocked_count: component_blocked_count(members),
            node_count: members.len(),
            root_keys: root_keys_by_comp.remove(&comp_id).unwrap_or_default(),
            has_cycle: members.iter().any(|k| cycle_of.contains_key(k)),
            has_action_needed: component_has_action(members),
            repos,
        });
    }

    // 7. Edges with cycle tags.
    let edges: Vec<DependencyEdge> = edge_map
        .into_iter()
        .map(|((from, to), raw_ref)| {
            let in_cycle = cycle_of
                .get(&from)
                .is_some_and(|c| cycle_of.get(&to) == Some(c));
            DependencyEdge {
                from,
                to,
                raw_ref,
                in_cycle,
            }
        })
        .collect();

    // 8. Final DependencyNodes.
    let mut summary = DependencySummary {
        total_nodes: drafts.len(),
        edge_count: edges.len(),
        root_count: roots.len(),
        action_root_count: roots.iter().filter(|r| r.bucket == "action").count(),
        progressing_root_count: roots.iter().filter(|r| r.bucket == "progressing").count(),
        settling_root_count: roots.iter().filter(|r| r.bucket == "settling").count(),
        cycle_count: cycles.len(),
        component_count: components.len(),
        ..DependencySummary::default()
    };
    let mut all_repos = BTreeSet::new();

    let mut nodes = Vec::with_capacity(drafts.len());
    for (key, draft) in drafts {
        match draft.kind {
            "task" => {
                summary.task_nodes += 1;
                if draft.status == "blocked" {
                    summary.blocked_tasks += 1;
                }
            }
            "question" => summary.question_nodes += 1,
            _ => summary.issue_nodes += 1,
        }
        if let Some(ref repo) = draft.repo {
            all_repos.insert(repo.clone());
        }
        let up_direct = out_edges[&key].clone();
        let down_direct = in_edges[&key].clone();
        let upstream_count = reachable_excluding_start(&key, &out_edges).len();
        let downstream_count = reachable_excluding_start(&key, &in_edges).len();
        let stuck_roots: Vec<String> = stuck_map
            .get(&key)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        let is_stuck = !stuck_roots.is_empty();
        let root_bucket = node_root_bucket.get(&key).copied();
        let cycle_id = cycle_of.get(&key).cloned();

        nodes.push(DependencyNode {
            key: draft.key,
            id: draft.id,
            short_id: draft.short_id,
            kind: draft.kind,
            status: draft.status,
            title: draft.title,
            repo: draft.repo,
            repo_path: draft.repo_path,
            reason: draft.reason,
            hold_source: draft.hold_source,
            next: draft.next,
            resolves_itself: draft.resolves_itself,
            destination: draft.destination,
            question_routing: draft.question_routing,
            recovery_decisions: draft.recovery_decisions,
            component_id: component_of[&key],
            cycle_id,
            is_root_blocker: root_bucket.is_some(),
            root_bucket,
            is_stuck,
            stuck_roots,
            upstream_ids: up_direct,
            downstream_ids: down_direct,
            upstream_count,
            downstream_count,
        });
    }
    summary.repos = all_repos.into_iter().collect();

    DependenciesView {
        complete: inv.is_complete(),
        generated_at,
        summary,
        components,
        cycles,
        roots,
        nodes,
        edges,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask::Question;
    use crate::queue::Source;

    fn make_task(
        id: &str,
        repo: &str,
        title: &str,
        status: TaskStatus,
        blocked_by: &[&str],
    ) -> Task {
        let mut t = Task::new(
            title.to_owned(),
            format!("Instruction for {id}"),
            PathBuf::from(repo),
            Source::Human,
        );
        t.id = format!("2026-{id}");
        t.status = status;
        t.blocked_by = blocked_by.iter().map(|b| (*b).to_owned()).collect();
        t
    }

    #[test]
    fn groups_root_blockers_deduplicates_diamonds_and_separates_components() {
        let mut held = make_task(
            "held",
            "/work/alpha",
            "Database migration held",
            TaskStatus::Held,
            &[],
        );
        held.hold_reason = Some("Waiting on schema sign-off".into());
        held.hold_source = Some(HoldSource::Manual);

        let running = make_task(
            "run1",
            "/work/beta",
            "Build cache warm-up",
            TaskStatus::Running,
            &[],
        );
        let done = make_task(
            "done1",
            "/work/alpha",
            "Finished prerequisite",
            TaskStatus::Done,
            &[],
        );

        let mut mid_a = make_task(
            "mida",
            "/work/alpha",
            "Branch A",
            TaskStatus::Blocked,
            &["2026-held", "2026-done1"],
        );
        mid_a.block_reason = Some("Needs schema sign-off".into());
        let mut mid_b = make_task(
            "midb",
            "/work/alpha",
            "Branch B",
            TaskStatus::Blocked,
            &["2026-held"],
        );
        mid_b.block_reason = Some("Also needs schema sign-off".into());
        let top = make_task(
            "top1",
            "/work/alpha",
            "Diamond merge task",
            TaskStatus::Blocked,
            &["2026-mida", "2026-midb", "2026-held"],
        );
        let separate = make_task(
            "sep1",
            "/work/beta",
            "Separate component task",
            TaskStatus::Blocked,
            &["2026-run1"],
        );
        // Non-blocked task with stale blocked_by must never generate edges.
        let stale = make_task(
            "stale",
            "/work/beta",
            "Released task with stale ref",
            TaskStatus::Queued,
            &["2026-held"],
        );

        let inv = Inventory::new(
            vec![held, running, done, mid_a, mid_b, top, separate, stale],
            &[],
        );
        let view = build_from_inventory(&inv, None, "2026-11-26T00:00:00Z".into());

        assert!(view.complete);
        assert_eq!(view.summary.blocked_tasks, 4);
        assert_eq!(view.summary.component_count, 2);
        assert_eq!(view.summary.action_root_count, 1);
        assert_eq!(view.summary.progressing_root_count, 1);
        assert_eq!(view.summary.settling_root_count, 1);
        assert!(view.nodes.iter().all(|n| n.id != "2026-stale"));

        // Action root comes first; diamond top1 is counted once (mida, midb, top1 = 3).
        assert_eq!(view.roots[0].key, "2026-held");
        assert_eq!(view.roots[0].bucket, "action");
        assert_eq!(view.roots[0].direct_affected, 3);
        assert_eq!(view.roots[0].total_affected, 3);
        assert_eq!(view.roots[0].stuck_affected, 3);
        assert_eq!(view.roots[0].hold_source.as_deref(), Some("manual"));

        assert_eq!(view.roots[1].key, "2026-run1");
        assert_eq!(view.roots[1].bucket, "progressing");
        assert_eq!(view.roots[1].total_affected, 1);

        assert_eq!(view.roots[2].key, "2026-done1");
        assert_eq!(view.roots[2].bucket, "settling");
        assert!(view.roots[2].resolves_itself);
        assert_eq!(view.roots[2].total_affected, 2); // mida + top1
    }

    #[test]
    fn handles_cycles_self_loops_and_external_cycle_blockers_honestly() {
        let ext_held = make_task(
            "ext1",
            "/work/app",
            "External held blocker",
            TaskStatus::Held,
            &[],
        );
        let cyc_a = make_task(
            "cyca",
            "/work/app",
            "Cycle A",
            TaskStatus::Blocked,
            &["2026-cycb"],
        );
        let cyc_b = make_task(
            "cycb",
            "/work/app",
            "Cycle B",
            TaskStatus::Blocked,
            &["2026-cyca", "2026-ext1"],
        );
        let downstream = make_task(
            "down",
            "/work/app",
            "Downstream of cycle",
            TaskStatus::Blocked,
            &["2026-cyca"],
        );
        let self_loop = make_task(
            "self",
            "/work/app",
            "Self-blocked task",
            TaskStatus::Blocked,
            &["2026-self"],
        );

        let inv = Inventory::new(vec![ext_held, cyc_a, cyc_b, downstream, self_loop], &[]);
        let view = build_from_inventory(&inv, None, "2026-11-26T00:00:00Z".into());

        assert_eq!(view.summary.cycle_count, 2);
        assert_eq!(view.summary.component_count, 2);

        let two_cycle = view
            .cycles
            .iter()
            .find(|c| c.key == "cycle:2026-cyca")
            .expect("2-node cycle");
        assert_eq!(two_cycle.members, vec!["2026-cyca", "2026-cycb"]);
        assert_eq!(two_cycle.external_blockers, vec!["2026-ext1"]);
        assert_eq!(two_cycle.direct_dependents, vec!["2026-down"]);
        assert_eq!(
            two_cycle.all_affected,
            vec!["2026-cyca", "2026-cycb", "2026-down"]
        );

        let self_cycle = view
            .cycles
            .iter()
            .find(|c| c.key == "cycle:2026-self")
            .expect("self-loop cycle");
        assert_eq!(self_cycle.members, vec!["2026-self"]);
        assert_eq!(self_cycle.all_affected, vec!["2026-self"]);

        // Both the cycle AND its external held blocker appear as action roots.
        assert!(
            view.roots
                .iter()
                .any(|r| r.key == "cycle:2026-cyca" && r.bucket == "action")
        );
        assert!(
            view.roots
                .iter()
                .any(|r| r.key == "2026-ext1" && r.bucket == "action")
        );
        assert!(
            view.roots
                .iter()
                .any(|r| r.key == "cycle:2026-self" && r.bucket == "action")
        );
    }

    #[test]
    fn shared_chains_into_cycles_are_bounded_and_keep_external_waits() {
        let mut tasks = vec![make_task(
            "cycle",
            "/work/app",
            "Self cycle",
            TaskStatus::Blocked,
            &["2026-cycle"],
        )];
        let mut previous = vec![tasks[0].id.clone()];
        for level in 0..25 {
            let refs: Vec<_> = previous.iter().map(String::as_str).collect();
            let pair = ["a", "b"].map(|side| {
                make_task(
                    &format!("{level}-{side}"),
                    "/work/app",
                    "Shared chain",
                    TaskStatus::Blocked,
                    &refs,
                )
            });
            previous = pair.iter().map(|task| task.id.clone()).collect();
            tasks.extend(pair);
        }
        let view = build_from_inventory(&Inventory::new(tasks.clone(), &[]), None, String::new());
        assert_eq!(view.nodes.len(), 51);
        assert!(
            view.nodes
                .iter()
                .all(|node| node.is_stuck && node.stuck_roots == ["2026-cycle"])
        );
        assert_eq!(view.roots[0].stuck_affected, 51);

        tasks[0].blocked_by.push("2026-missing".into());
        let view = build_from_inventory(&Inventory::new(tasks, &[]), None, String::new());
        assert_eq!(view.summary.cycle_count, 1);
        assert!(view.nodes.iter().all(|node| !node.is_stuck));
    }

    #[test]
    fn preserves_chat_routed_questions_missing_ambiguous_and_recovery_separation() {
        let dir = tempfile::tempdir().unwrap();
        let queue = crate::queue::Queue::at(dir.path().join("queue"));
        let questions = crate::ask::Questions::at(dir.path().join("questions"));

        let mut direct_q = Question::new(
            "run".into(),
            "node".into(),
            "seat".into(),
            "Approve direct question".into(),
            "Detail".into(),
            vec!["Yes".into()],
        );
        direct_q.id = "2026-qdir".into();
        questions.put(&mut direct_q).unwrap();

        let mut routed_q = Question::new(
            "run".into(),
            "node".into(),
            "seat".into(),
            "Chat-routed decision".into(),
            "Detail".into(),
            vec![],
        );
        routed_q.id = "2026-qchat".into();
        routed_q.routed_task = Some("2026-held".into());
        routed_q.routed_chat = Some("2026-talk1".into());
        questions.put(&mut routed_q).unwrap();

        let mut undelivered_q = Question::new(
            "run".into(),
            "node".into(),
            "seat".into(),
            "Undelivered routed decision".into(),
            "Detail".into(),
            vec![],
        );
        undelivered_q.id = "2026-qwait".into();
        undelivered_q.routed_task = Some("2026-held".into());
        questions.put(&mut undelivered_q).unwrap();

        let mut answered_q = Question::new(
            "run".into(),
            "node".into(),
            "seat".into(),
            "Answered decision".into(),
            "Detail".into(),
            vec![],
        );
        answered_q.id = "2026-qans".into();
        answered_q.status = QuestionStatus::Answered;
        questions.put(&mut answered_q).unwrap();

        // Ambiguous short id collision across files on disk.
        std::fs::create_dir_all(queue.root()).unwrap();
        std::fs::write(queue.root().join("a-ambig.json"), "corrupt").unwrap();
        std::fs::write(queue.root().join("b-ambig.removed"), "removed").unwrap();

        let mut held = make_task("held", "/work/app", "Held task", TaskStatus::Held, &[]);
        queue.put(&mut held).unwrap();
        let mut waiting = make_task(
            "wait",
            "/work/app",
            "Blocked on many kinds",
            TaskStatus::Blocked,
            &[
                "2026-qdir",
                "2026-qchat",
                "2026-qwait",
                "2026-qans",
                "2026-missing",
                "ambig",
            ],
        );
        queue.put(&mut waiting).unwrap();

        let inv = Inventory::load(&queue, &questions);
        let view = build_from_inventory(&inv, Some(&questions), "2026-11-26T00:00:00Z".into());

        let node = |k: &str| view.nodes.iter().find(|n| n.key == k).expect(k);
        assert_eq!(
            node("2026-qdir")
                .destination
                .as_ref()
                .map(|d| d.href.as_str()),
            Some("#/questions/2026-qdir")
        );
        assert_eq!(
            node("2026-qchat")
                .destination
                .as_ref()
                .map(|d| d.href.as_str()),
            Some("#/chat/2026-talk1")
        );
        assert_eq!(node("2026-qchat").question_routing, Some("routed_chat"));
        assert!(node("2026-qwait").destination.is_none());
        assert_eq!(
            node("2026-qwait").question_routing,
            Some("pending_delivery")
        );
        assert_eq!(node("2026-qans").root_bucket, Some("settling"));
        assert!(node("2026-qans").resolves_itself);
        assert_eq!(node("missing:2026-missing").kind, "missing");
        assert!(node("missing:2026-missing").destination.is_none());
        assert_eq!(node("ambiguous:ambig").kind, "unavailable");
        assert_eq!(node("ambiguous:ambig").status, "ambiguous");
        assert!(node("ambiguous:ambig").destination.is_none());
    }
}
