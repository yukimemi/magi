//! Bounded automatic build-cache isolation for Conductor.
//!
//! Conductor can select per-task isolated builds only when structured,
//! deterministic evidence proves:
//! 1. Shared build cache contention is sustained under a confirmed live named
//!    holder (never unnamed OS output ownership or an unreadable lease).
//! 2. Repository shell, verification commands, and worktree setup commands are
//!    compatible with isolated targets (sharing [`crate::build_target::isolation_compatibility`]).
//! 3. Disk admission and headroom pass on every affected volume (reusing
//!    [`crate::daemon::disk_gate_at`] and [`crate::retention::OutputLease`]
//!    volume deduplication and active writer reservations) and the isolated
//!    pool has capacity within `[disk] cache_limit_bytes`.
//! 4. Explicit owner choices, manual holds, active runs, coordination, output
//!    leases, and retained-run invariants remain preserved.
//!
//! Disk admission here is a conservative estimate built on existing writer
//! reservations and free-space probes, not a filesystem quota guaranteeing
//! future build size.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::build_target::{self, IsolatedPoolCapacity, IsolationCompatibility};
use crate::cache::{self, LeaseInspection};
use crate::config::{BuildCache, Config};
use crate::notices::{Link, Notice, Notices};
use crate::queue::{HoldSource, Queue, Task, TaskStatus};
use crate::retention::{OutputLease, VolumeAdmissionProbe};
use crate::run::{Liveness, ResourceBlockCause, RunState, RunStatus};

/// Producer label persisted in audit records and run events.
pub const SOURCE_CONDUCTOR: &str = "conductor";

/// Notice key prefix for automatic isolation audit notices.
pub const ISOLATION_NOTICE_PREFIX: &str = "cache-isolation:";

/// Notice key prefix for actionable refusal notices.
pub const REFUSAL_NOTICE_PREFIX: &str = "cache-isolation-refusal:";

/// Persistent audit record for Conductor's bounded automatic build-cache
/// selection on a [`Task`]. Stored separately from operator
/// `overrides.build_cache` so explicit owner choices and urgent/immediate
/// policy always take precedence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConductorBuildCache {
    /// Mode selected by Conductor (`BuildCache::Isolated`).
    pub mode: BuildCache,
    /// Producer identity ([`SOURCE_CONDUCTOR`]).
    pub source: String,
    /// Quantized evidence fingerprint authorized for this decision.
    pub fingerprint: String,
    /// When Conductor persisted the selection.
    pub decided_at: Timestamp,
    /// Concise audit reason summarizing contention and headroom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Recorded when dispatch revalidation could not admit isolated mode and
    /// reverted/fell back to shared mode, preventing oscillate loops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<ConductorCacheFallback>,
}

impl ConductorBuildCache {
    /// Whether this selection is currently active for new runs.
    #[must_use]
    pub fn active(&self) -> bool {
        self.source == SOURCE_CONDUCTOR
            && self.mode == BuildCache::Isolated
            && self.fallback.is_none()
    }
}

/// Audit record when dispatch revalidation reverted a Conductor-selected
/// isolated choice before starting a new run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConductorCacheFallback {
    /// When the dispatcher fell back.
    pub at: Timestamp,
    /// Typed reason isolated admission failed at dispatch.
    pub reason: RefusalReason,
    /// Human-readable explanation.
    pub detail: String,
    /// Quantized evidence fingerprint at fallback time.
    pub fingerprint: String,
    /// Whether shared admission safely accepted the run (`true`) or the run
    /// returned to the ordinary wait/hold path (`false`).
    pub fell_back_to_shared: bool,
}

/// Bounded typed decision Conductor may include in a [`crate::conduct::Decision`].
///
/// Cannot express arbitrary config changes, owner-override removal, lock
/// clearing, or forced re-competition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum CacheIsolationDecision {
    /// Select isolated builds for future runs of this task.
    IsolateNewRuns {
        /// Exact quantized evidence fingerprint shown to Conductor.
        fingerprint: String,
    },
}

impl CacheIsolationDecision {
    /// Quantized evidence fingerprint carried by this decision.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        match self {
            Self::IsolateNewRuns { fingerprint } => fingerprint,
        }
    }
}

/// What a bounded isolation decision applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IsolationTarget {
    /// Future runs of the task (never retroactively modifies an existing run).
    NewRuns,
}

/// Why no automatic isolation or refusal notice applies (ordinary waiting or
/// higher-precedence ownership).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    /// Task is already terminal (`done`).
    TaskTerminal,
    /// Layered repository config or retained run already uses isolated mode.
    AlreadyIsolated,
    /// Task carries an explicit owner `overrides.build_cache` choice.
    ExplicitOwnerChoice,
    /// Urgent/immediate isolation policy already governs this task.
    UrgentPolicyApplies,
    /// Task is manually held (or carries a conservative legacy hold).
    ManualHold,
    /// Task currently has an active worker/driver running.
    ActiveRun,
    /// Conductor already selected isolation for this task/target.
    AlreadySelectedByConductor,
    /// Repository does not configure a shared build cache (`CARGO_TARGET_DIR`).
    NoSharedCache,
    /// Shared cache has no active holder right now.
    NoActiveContention,
    /// This task's own run holds the shared cache.
    SelfHolder,
    /// Shared cache is held by a named holder, but wait duration has not
    /// reached the sustained threshold yet.
    ContentionNotSustained,
}

/// Typed, actionable reason automatic isolation was refused (fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// Shared-cache lease is corrupt/unreadable or output lease probe failed.
    UnknownCacheOwnership,
    /// Shared-cache OS output lease is held without a confirmed named live holder.
    UnnamedOutputOwnership,
    /// Free space on at least one affected volume could not be measured.
    UnknownDiskSpace,
    /// At least one affected volume lacks headroom above floor/reclaim
    /// threshold after active and next writer reservations.
    DiskPressure,
    /// Disk admission reservation namespace is busy, noncanonical, or full.
    DiskAdmissionUnavailable,
    /// Isolated-build pool usage could not be measured reliably.
    UnknownPoolCapacity,
    /// Isolated-build pool lacks capacity within `[disk] cache_limit_bytes`.
    PoolCapacityExhausted,
    /// Repository shell, verification, or worktree setup commands are not
    /// compatible with isolated builds.
    UnsupportedCommands,
    /// Retained run is live or has unknown liveness (never assumed dead).
    RetainedRunNotIdle,
    /// Retained run cannot be migrated safely at an idle shared-cache
    /// checkpoint; ordinary same-run recovery is retained.
    RetainedRunUnsafeToMigrate,
    /// Previous dispatch revalidation already fell back under unchanged evidence.
    DispatchFallbackRecorded,
    /// Dispatch can no longer corroborate the authorized lease and wait.
    ContentionChanged,
}

impl RefusalReason {
    /// Stable short tag used in notice causes and fingerprints.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownCacheOwnership => "unknown_cache_ownership",
            Self::UnnamedOutputOwnership => "unnamed_output_ownership",
            Self::UnknownDiskSpace => "unknown_disk_space",
            Self::DiskPressure => "disk_pressure",
            Self::DiskAdmissionUnavailable => "disk_admission_unavailable",
            Self::UnknownPoolCapacity => "unknown_pool_capacity",
            Self::PoolCapacityExhausted => "pool_capacity_exhausted",
            Self::UnsupportedCommands => "unsupported_commands",
            Self::RetainedRunNotIdle => "retained_run_not_idle",
            Self::RetainedRunUnsafeToMigrate => "retained_run_unsafe_to_migrate",
            Self::DispatchFallbackRecorded => "dispatch_fallback_recorded",
            Self::ContentionChanged => "contention_changed",
        }
    }
}

/// Deterministic, side-effect-free evaluation of [`CacheIsolationEvidence`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Evaluation {
    /// Ordinary waiting or higher-precedence owner/policy state. No mutation
    /// and no refusal notice.
    Wait {
        /// Why no isolation is needed or permitted.
        reason: WaitReason,
        /// Quantized evidence fingerprint.
        fingerprint: String,
    },
    /// Sustained named contention and proven disk/pool/command admission.
    Isolate {
        /// Exact target Conductor may authorize.
        target: IsolationTarget,
        /// Quantized evidence fingerprint to echo in [`CacheIsolationDecision`].
        fingerprint: String,
        /// Concise audit summary.
        summary: String,
    },
    /// Fail-closed refusal with concrete actionable detail.
    Refuse {
        /// Typed refusal category.
        reason: RefusalReason,
        /// Quantized evidence fingerprint for deduplicated notices.
        fingerprint: String,
        /// Concrete operator-facing explanation.
        detail: String,
        /// Whether this refusal warrants a deduplicated attention notice.
        actionable: bool,
    },
}

/// Categorized hold state on the evaluated task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    /// Task is not held.
    None,
    /// Explicit manual hold placed by an operator.
    Manual,
    /// Machine hold for shared/isolated cache resource wait.
    MachineResourceCache,
    /// Machine hold for disk capacity/admission.
    MachineDisk,
    /// Other machine hold.
    MachineOther,
    /// Legacy/unattributed hold (treated conservatively as operator-owned).
    LegacyUnknown,
}

/// Structured observation of the shared build cache lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CacheLeaseEvidence {
    /// No active lease and no held output lease.
    Free,
    /// Confirmed live named holder.
    ActiveNamed {
        /// Holder run id.
        run: String,
        /// Holder graph node.
        node: String,
        /// Holder seat label.
        seat: String,
        /// Holder OS process id.
        pid: u32,
        /// Stable identity of this borrowing interval, not just the holder PID.
        acquired_at: Timestamp,
        /// Elapsed seconds since the lease was acquired.
        held_secs: u64,
        /// Whether an OS output lease is also currently held.
        outputs_held: bool,
    },
    /// Lease file names a confirmed-dead PID and output lease is free.
    Stale {
        /// Former borrower run id.
        run: String,
        /// Dead PID.
        pid: u32,
    },
    /// OS output lease held without a confirmed named live holder.
    UnnamedOutputs {
        /// Historical last borrower from catalog/stale lease, if any.
        last_run: Option<String>,
    },
    /// Unreadable lease file or failed output-lease probe.
    Unknown {
        /// Diagnostic detail.
        detail: String,
    },
}

/// Structured shared-cache wait or timeout observed on a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedCacheWait {
    /// Waiting or timed-out run id.
    pub run_id: String,
    /// Node waiting on the shared cache.
    pub node: String,
    /// Resource kind (e.g. `"shared build cache"`).
    pub kind: String,
    /// Recorded holder string.
    pub holder: String,
    /// Elapsed wait seconds.
    pub waited_secs: u64,
    /// Configured `timeout_resource_wait` seconds for that wait.
    pub limit_secs: u64,
    /// Whether this entry came from a recorded `ResourceBlockCause::Timeout`.
    pub timed_out: bool,
    /// Start of a live wait, or time the timeout was recorded.
    pub observed_at: Timestamp,
    /// The recorded holder and the entire wait interval match this lease.
    pub matches_current_lease: bool,
}

/// Structured state of a task's latest retained execution run, when one exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedRunEvidence {
    /// Full run id.
    pub run_id: String,
    /// Saved run status (when readable).
    pub status: Option<RunStatus>,
    /// Saved build-cache mode on `RunState.config.verify.build_cache`.
    pub saved_build_cache: Option<BuildCache>,
    /// Liveness assessment (`live` / `dead` / `unknown`).
    pub liveness: Liveness,
    /// Whether `RunStatus::resumable` and `handover::can_resume` hold.
    pub resumable: bool,
    /// Whether the run stopped via park.
    pub parked: bool,
    /// Whether any seat is still recorded active.
    pub has_active_seats: bool,
    /// Whether `resource_block` is a shared build cache `Timeout` checkpoint.
    pub shared_cache_checkpoint: bool,
    /// Checkpoint timestamp, if `shared_cache_checkpoint` is true.
    pub checkpoint_at: Option<Timestamp>,
    /// Checkpoint node, if `shared_cache_checkpoint` is true.
    pub checkpoint_node: Option<String>,
    /// Whether the run was released, retired, or had PR ownership taken over.
    pub released_or_retired: bool,
    /// Compatibility evaluated against the run's saved `RunState.config`.
    pub saved_config_compatibility: IsolationCompatibility,
    /// Existing candidate worktree paths on this run (for volume probing).
    pub worktree_paths: Vec<PathBuf>,
    /// Read error if `run.json` could not be loaded cleanly.
    pub unreadable: Option<String>,
}

/// Volume headroom and writer reservation probe result across all affected volumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VolumeProbeResult {
    /// Every affected volume was identified and measured.
    Measured {
        /// Deduplicated volume measurements.
        volumes: Vec<VolumeAdmissionProbe>,
    },
    /// At least one volume could not be identified, locked, or measured.
    Unknown {
        /// Diagnostic detail.
        detail: String,
    },
}

/// Structured disk headroom, reservation, and isolated-pool evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskAdmissionEvidence {
    /// Configured `[disk] min_free_bytes`.
    pub min_free_bytes: u64,
    /// Resolved `Disk::reclaim_threshold()`.
    pub reclaim_free_bytes: u64,
    /// Next isolated writer reservation estimate (`1 GiB`).
    pub next_writer_reserve_bytes: u64,
    /// Result of [`crate::daemon::disk_gate_at`] for isolated mode (`None` = open).
    pub disk_gate_reason: Option<String>,
    /// Deduplicated volume headroom and active writer reservations.
    pub volumes: VolumeProbeResult,
    /// Isolated-build pool usage and cap.
    pub isolated_pool: IsolatedPoolCapacity,
}

/// Complete structured evidence exposed to Conductor and used for
/// deterministic evaluation and revalidation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheIsolationEvidence {
    /// Task id.
    pub task_id: String,
    /// Current task status.
    pub task_status: TaskStatus,
    /// Whether a live worker/driver owns this task right now.
    pub active_run: bool,
    /// Explicit owner `overrides.build_cache`, if set.
    pub explicit_build_cache: Option<BuildCache>,
    /// Whether the task is urgent or immediate.
    pub urgent_or_immediate: bool,
    /// Whether the task explicitly requested a fresh start.
    pub fresh_start: bool,
    /// Categorized hold state.
    pub hold_kind: HoldKind,
    /// Repository layered `[verify] build_cache`.
    pub configured_build_cache: BuildCache,
    /// Existing Conductor build-cache audit record on the task, if any.
    pub conductor_choice: Option<ConductorBuildCache>,
    /// Latest retained execution run evidence, if any.
    pub retained_run: Option<RetainedRunEvidence>,
    /// Configured shared cache directory, if any.
    pub shared_cache_dir: Option<PathBuf>,
    /// Effective `[graph] timeout_resource_wait` seconds.
    pub timeout_resource_wait_secs: u64,
    /// Sustained contention threshold (half of `timeout_resource_wait`, min 1s).
    pub sustained_threshold_secs: u64,
    /// Shared cache lease observation.
    pub lease: CacheLeaseEvidence,
    /// Observed waits / timeouts against this shared cache.
    pub waits: Vec<ObservedCacheWait>,
    /// Command and worktree-setup compatibility against task config.
    pub compatibility: IsolationCompatibility,
    /// Headroom, reservations and pool measurement, only for an eligible target.
    pub disk: Option<DiskAdmissionEvidence>,
}

/// Compute the sustained contention threshold from `[graph] timeout_resource_wait`.
#[must_use]
pub fn sustained_threshold_secs(timeout_resource_wait_secs: u64) -> u64 {
    timeout_resource_wait_secs.div_ceil(2).max(1)
}

/// Classify a task's current hold state conservatively.
#[must_use]
pub fn classify_hold(task: &Task) -> HoldKind {
    if task.status != TaskStatus::Held {
        return HoldKind::None;
    }
    match task.hold_source {
        Some(HoldSource::Manual) => HoldKind::Manual,
        None => HoldKind::LegacyUnknown,
        Some(HoldSource::Machine) => {
            if task.has_disk_capacity_cause()
                || task
                    .hold_reason
                    .as_deref()
                    .is_some_and(crate::disk::is_gate_reason)
            {
                HoldKind::MachineDisk
            } else if task
                .hold_reason
                .as_deref()
                .is_some_and(|r| r.starts_with(cache::RESOURCE_HOLD))
            {
                HoldKind::MachineResourceCache
            } else {
                HoldKind::MachineOther
            }
        }
    }
}

/// Quantized, side-effect-free evaluation of [`CacheIsolationEvidence`].
///
/// Raw elapsed seconds and raw free bytes are intentionally excluded from the
/// returned fingerprint so unchanged state bands remain idempotent without
/// spurious re-evaluation or repeated notices.
#[must_use]
pub fn evaluate(ev: &CacheIsolationEvidence) -> Evaluation {
    evaluate_at(ev, Stage::Selection)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Selection,
    Dispatch,
}

fn evaluate_at(ev: &CacheIsolationEvidence, stage: Stage) -> Evaluation {
    if let Some(outcome) = before_admission(ev, stage) {
        return outcome;
    }
    if let Some((reason, detail)) = ev.disk.as_ref().map_or_else(
        || {
            Some((
                RefusalReason::UnknownDiskSpace,
                "disk admission was not measured".to_owned(),
            ))
        },
        check_disk_and_pool,
    ) {
        return refusal(ev, reason, detail);
    }
    let fingerprint = quantized_fingerprint(ev, "isolate:new_runs");
    // A hold for failed admission can be reconsidered once the live checks
    // above pass. Only a successful fallback to shared settles this offer.
    if let Some(choice) = &ev.conductor_choice
        && choice.fingerprint == fingerprint
        && choice
            .fallback
            .as_ref()
            .is_some_and(|f| f.fell_back_to_shared)
    {
        return Evaluation::Refuse {
            reason: RefusalReason::DispatchFallbackRecorded,
            fingerprint,
            detail: "dispatch previously refused this authorization; retaining shared admission"
                .into(),
            actionable: false,
        };
    }
    let CacheLeaseEvidence::ActiveNamed { run, node, .. } = &ev.lease else {
        unreachable!("before_admission requires a named holder")
    };
    Evaluation::Isolate {
        target: IsolationTarget::NewRuns,
        fingerprint,
        summary: format!(
            "shared-cache wait behind run {run} node {node} reached the contention threshold; isolated volume headroom and pool capacity admitted a new run"
        ),
    }
}

fn refusal(ev: &CacheIsolationEvidence, reason: RefusalReason, detail: String) -> Evaluation {
    Evaluation::Refuse {
        reason,
        fingerprint: quantized_fingerprint(ev, reason.as_str()),
        detail,
        actionable: true,
    }
}

fn preserved(ev: &CacheIsolationEvidence, stage: Stage) -> Option<Evaluation> {
    let wait = |reason| {
        Some(Evaluation::Wait {
            reason,
            fingerprint: quantized_fingerprint(ev, &format!("wait:{reason:?}")),
        })
    };

    if ev.task_status == TaskStatus::Done {
        return wait(WaitReason::TaskTerminal);
    }
    if ev.explicit_build_cache.is_some() {
        return wait(WaitReason::ExplicitOwnerChoice);
    }
    if matches!(ev.hold_kind, HoldKind::Manual | HoldKind::LegacyUnknown) {
        return wait(WaitReason::ManualHold);
    }
    if ev.active_run || (ev.task_status == TaskStatus::Running && stage == Stage::Selection) {
        return wait(WaitReason::ActiveRun);
    }
    if stage == Stage::Selection
        && ev
            .conductor_choice
            .as_ref()
            .is_some_and(ConductorBuildCache::active)
    {
        return wait(WaitReason::AlreadySelectedByConductor);
    }
    if ev.configured_build_cache == BuildCache::Isolated {
        return wait(WaitReason::AlreadyIsolated);
    }
    if ev.urgent_or_immediate && ev.compatibility == IsolationCompatibility::Supported {
        return wait(WaitReason::UrgentPolicyApplies);
    }
    if ev.shared_cache_dir.is_none() {
        return wait(WaitReason::NoSharedCache);
    }
    None
}

fn before_admission(ev: &CacheIsolationEvidence, stage: Stage) -> Option<Evaluation> {
    if let Some(outcome) = preserved(ev, stage) {
        return Some(outcome);
    }

    if let Some(outcome) = contention_obstacle(ev) {
        return Some(outcome);
    }
    if let Some(run) = &ev.retained_run {
        let reason = if run.liveness == Liveness::Dead {
            RefusalReason::RetainedRunUnsafeToMigrate
        } else {
            RefusalReason::RetainedRunNotIdle
        };
        return Some(refusal(
            ev,
            reason,
            format!(
                "task already has execution {}; leaving its saved mode, holds, pins and same-run recovery unchanged",
                run.run_id
            ),
        ));
    }
    match &ev.compatibility {
        IsolationCompatibility::Supported => None,
        IsolationCompatibility::NoSharedCache => Some(Evaluation::Wait {
            reason: WaitReason::NoSharedCache,
            fingerprint: quantized_fingerprint(ev, "wait:NoSharedCache"),
        }),
        IsolationCompatibility::Unsupported { reason } => Some(refusal(
            ev,
            RefusalReason::UnsupportedCommands,
            reason.clone(),
        )),
    }
}

fn contention_obstacle(ev: &CacheIsolationEvidence) -> Option<Evaluation> {
    let reason = match &ev.lease {
        CacheLeaseEvidence::Unknown { detail } => {
            return Some(refusal(
                ev,
                RefusalReason::UnknownCacheOwnership,
                detail.clone(),
            ));
        }
        CacheLeaseEvidence::UnnamedOutputs { .. } => {
            return Some(refusal(ev, RefusalReason::UnnamedOutputOwnership,
                "shared outputs are owned without a confirmed named live holder; inspect the cache owner or wait for cleanup".to_owned()));
        }
        CacheLeaseEvidence::Free | CacheLeaseEvidence::Stale { .. } => {
            WaitReason::NoActiveContention
        }
        CacheLeaseEvidence::ActiveNamed { run, .. } => {
            if ev.retained_run.as_ref().is_some_and(|r| r.run_id == *run) {
                WaitReason::SelfHolder
            } else if ev.waits.iter().any(|w| {
                w.matches_current_lease
                    && (w.timed_out || w.waited_secs >= ev.sustained_threshold_secs)
            }) {
                return None;
            } else {
                WaitReason::ContentionNotSustained
            }
        }
    };
    Some(Evaluation::Wait {
        reason,
        fingerprint: quantized_fingerprint(ev, &format!("wait:{reason:?}")),
    })
}

/// Evaluate disk gate, per-volume headroom + writer reservations + reclaim
/// threshold, and isolated pool capacity. Returns `Some((reason, detail))` on
/// any failure or unknown measurement (fail closed).
pub(crate) fn check_disk_and_pool(disk: &DiskAdmissionEvidence) -> Option<(RefusalReason, String)> {
    if let Some(gate) = &disk.disk_gate_reason {
        let is_unmeasured = gate.starts_with(crate::disk::UNMEASURED_EN)
            || gate.starts_with(crate::disk::UNMEASURED_JA);
        let reason = if is_unmeasured {
            RefusalReason::UnknownDiskSpace
        } else {
            RefusalReason::DiskPressure
        };
        return Some((
            reason,
            format!("isolated disk gate closed: {gate} (estimates, not quotas)"),
        ));
    }

    let volumes = match &disk.volumes {
        VolumeProbeResult::Unknown { detail } => {
            let reason = if detail.contains("busy")
                || detail.contains("slots")
                || detail.contains("canonical")
                || detail.contains("reparse")
            {
                RefusalReason::DiskAdmissionUnavailable
            } else {
                RefusalReason::UnknownDiskSpace
            };
            return Some((
                reason,
                format!("could not prove disk admission on all affected volumes: {detail}"),
            ));
        }
        VolumeProbeResult::Measured { volumes } if volumes.is_empty() => {
            return Some((
                RefusalReason::UnknownDiskSpace,
                "no affected volumes could be measured for isolated disk admission".to_owned(),
            ));
        }
        VolumeProbeResult::Measured { volumes } => volumes,
    };

    let base_threshold = disk.min_free_bytes.max(disk.reclaim_free_bytes);
    for vol in volumes {
        if !vol.slot_available {
            return Some((
                RefusalReason::DiskAdmissionUnavailable,
                format!(
                    "disk admission reservation slots exhausted on volume {} ({})",
                    vol.volume_id,
                    vol.paths.join(", ")
                ),
            ));
        }
        let required = base_threshold
            .checked_add(vol.active_reserved_bytes)
            .and_then(|n| n.checked_add(disk.next_writer_reserve_bytes));
        if required.is_none_or(|n| vol.free_bytes < n) {
            return Some((
                RefusalReason::DiskPressure,
                format!(
                    "volume {} ({}) has {} bytes free, below reclaim threshold {} + active writer reservations {} + next writer reservation {} bytes (estimates, not quotas)",
                    vol.volume_id,
                    vol.paths.join(", "),
                    vol.free_bytes,
                    base_threshold,
                    vol.active_reserved_bytes,
                    disk.next_writer_reserve_bytes
                ),
            ));
        }
    }

    match &disk.isolated_pool {
        IsolatedPoolCapacity::Unknown { detail } => Some((
            RefusalReason::UnknownPoolCapacity,
            format!("could not measure isolated build pool capacity: {detail}"),
        )),
        IsolatedPoolCapacity::Measured {
            used_bytes,
            largest_generation_bytes,
            limit_bytes,
            ..
        } => {
            let estimated_bytes = disk
                .next_writer_reserve_bytes
                .max(*largest_generation_bytes);
            if *limit_bytes > 0
                && used_bytes
                    .checked_add(estimated_bytes)
                    .is_none_or(|n| n > *limit_bytes)
            {
                Some((
                    RefusalReason::PoolCapacityExhausted,
                    format!(
                        "isolated build pool uses {used_bytes} bytes with cap {limit_bytes} bytes; \
                         insufficient headroom for next isolated target estimate {estimated_bytes} bytes (estimates, not quotas)"
                    ),
                ))
            } else {
                None
            }
        }
    }
}

/// Deterministic FNV-1a 64-bit fingerprint over quantized state bands (never raw
/// free bytes or raw elapsed seconds).
fn quantized_fingerprint(ev: &CacheIsolationEvidence, outcome_tag: &str) -> String {
    let lease_band = match &ev.lease {
        CacheLeaseEvidence::Free => "free".to_owned(),
        CacheLeaseEvidence::Stale { run, .. } => format!("stale:{run}"),
        CacheLeaseEvidence::UnnamedOutputs { last_run } => {
            format!("unnamed_outputs:{}", last_run.as_deref().unwrap_or("none"))
        }
        CacheLeaseEvidence::Unknown { .. } => "unknown_ownership".to_owned(),
        CacheLeaseEvidence::ActiveNamed {
            run,
            node,
            seat,
            pid,
            acquired_at,
            ..
        } => format!("active:{run}:{node}:{seat}:{pid}:{acquired_at}"),
    };
    let compat_band = match &ev.compatibility {
        IsolationCompatibility::Supported => "supported",
        IsolationCompatibility::NoSharedCache => "no_shared_cache",
        IsolationCompatibility::Unsupported { .. } => "unsupported",
    };
    let disk_band = match ev.disk.as_ref().map(check_disk_and_pool) {
        None => "not_probed",
        Some(None) => "admitted",
        Some(Some((r, _))) => r.as_str(),
    };
    let retained_band = match &ev.retained_run {
        None => "none".to_owned(),
        Some(r) => format!(
            "{}:{:?}:{:?}:cp={}:at={}",
            r.run_id,
            r.status,
            r.liveness,
            r.shared_cache_checkpoint,
            r.checkpoint_at
                .map(|t| t.as_second().to_string())
                .unwrap_or_else(|| "none".to_owned())
        ),
    };
    let canonical = format!(
        "v2|task={}|cache={:?}|threshold={}|lease={}|compat={}|disk={}|retained={}|out={}",
        ev.task_id,
        ev.shared_cache_dir,
        ev.sustained_threshold_secs,
        lease_band,
        compat_band,
        disk_band,
        retained_band,
        outcome_tag,
    );
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canonical.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("ci-{hash:016x}")
}

/// Collect evidence for one task using the turn's shared index of waits.
#[allow(clippy::too_many_arguments)]
pub fn collect_evidence_with<I, F, P>(
    home: &Path,
    repo: &Path,
    cfg: &Config,
    task: &Task,
    waits: &CacheWaits,
    active_run: bool,
    now: Timestamp,
    inspect_lease: I,
    free_bytes: F,
    measure_pool: P,
) -> CacheIsolationEvidence
where
    I: Fn(&Path, &Path) -> LeaseInspection,
    F: Fn(&Path) -> Result<u64>,
    P: Fn(&Path, u64) -> IsolatedPoolCapacity,
{
    collect_at(
        home,
        repo,
        cfg,
        task,
        active_run,
        now,
        inspect_lease,
        free_bytes,
        measure_pool,
        |dir, lease| waits.for_lease(Some(dir), lease),
        Stage::Selection,
    )
}

#[allow(clippy::too_many_arguments)]
fn collect_at(
    home: &Path,
    repo: &Path,
    cfg: &Config,
    task: &Task,
    active_run: bool,
    now: Timestamp,
    inspect_lease: impl Fn(&Path, &Path) -> LeaseInspection,
    free_bytes: impl Fn(&Path) -> Result<u64>,
    measure_pool: impl Fn(&Path, u64) -> IsolatedPoolCapacity,
    waits: impl FnOnce(&Path, &CacheLeaseEvidence) -> Vec<ObservedCacheWait>,
    stage: Stage,
) -> CacheIsolationEvidence {
    let effective_repo = effective_repo(task, repo);
    let retained_run = observe_retained_run(home, task, now);
    let shared_cache_dir = cfg.verify.cache_dir();
    let timeout_secs = cfg.graph.timeout_resource_wait;
    let threshold = sustained_threshold_secs(timeout_secs);

    let lease = match shared_cache_dir.as_deref() {
        None => CacheLeaseEvidence::Free,
        Some(dir) => match inspect_lease(home, dir) {
            LeaseInspection::Free => CacheLeaseEvidence::Free,
            LeaseInspection::Active {
                owner,
                acquired_at,
                outputs_held,
            } => CacheLeaseEvidence::ActiveNamed {
                run: owner.run,
                node: owner.node,
                seat: owner.seat,
                pid: owner.pid,
                acquired_at,
                held_secs: elapsed_secs(acquired_at, now),
                outputs_held,
            },
            LeaseInspection::Stale { owner, .. } => CacheLeaseEvidence::Stale {
                run: owner.run,
                pid: owner.pid,
            },
            LeaseInspection::UnnamedOutputs { last_owner } => CacheLeaseEvidence::UnnamedOutputs {
                last_run: last_owner.map(|o| o.run),
            },
            LeaseInspection::Unknown { detail } => CacheLeaseEvidence::Unknown { detail },
        },
    };

    let compatibility = build_target::isolation_compatibility(cfg);
    let mut evidence = CacheIsolationEvidence {
        task_id: task.id.clone(),
        task_status: task.status,
        active_run,
        explicit_build_cache: task.overrides.as_ref().and_then(|o| o.build_cache),
        urgent_or_immediate: task.urgent || task.immediate,
        fresh_start: task.fresh_start,
        hold_kind: classify_hold(task),
        configured_build_cache: cfg.verify.build_cache,
        conductor_choice: task.conductor_build_cache.clone(),
        retained_run,
        shared_cache_dir,
        timeout_resource_wait_secs: timeout_secs,
        sustained_threshold_secs: threshold,
        lease,
        waits: Vec::new(),
        compatibility,
        disk: None,
    };
    if matches!(evidence.lease, CacheLeaseEvidence::ActiveNamed { .. })
        && preserved(&evidence, stage).is_none()
        && let Some(dir) = evidence.shared_cache_dir.as_deref()
    {
        evidence.waits = waits(dir, &evidence.lease);
    }
    if before_admission(&evidence, stage).is_none() {
        evidence.disk = Some(isolated_disk(
            home,
            &effective_repo,
            cfg,
            &free_bytes,
            &measure_pool,
        ));
    }
    evidence
}

fn isolated_paths(home: &Path, repo: &Path, cfg: &Config) -> Vec<PathBuf> {
    vec![
        repo.to_owned(),
        cfg.graph
            .worktree_root
            .clone()
            .unwrap_or_else(crate::run::default_worktree_root),
        home.to_owned(),
        build_target::root(home),
    ]
}

fn isolated_disk(
    home: &Path,
    repo: &Path,
    cfg: &Config,
    free_bytes: &impl Fn(&Path) -> Result<u64>,
    measure_pool: &impl Fn(&Path, u64) -> IsolatedPoolCapacity,
) -> DiskAdmissionEvidence {
    let mut isolated_cfg = cfg.clone();
    isolated_cfg.verify.build_cache = BuildCache::Isolated;
    let disk_gate_reason =
        crate::daemon::disk_gate_with_probe(repo, &isolated_cfg, || home.to_owned(), free_bytes);
    let volumes = match OutputLease::probe_volume_admission(
        home,
        &isolated_paths(home, repo, cfg),
        free_bytes,
    ) {
        Ok(volumes) => VolumeProbeResult::Measured { volumes },
        Err(error) => VolumeProbeResult::Unknown {
            detail: format!("{error:#}"),
        },
    };
    DiskAdmissionEvidence {
        min_free_bytes: cfg.disk.min_free_bytes,
        reclaim_free_bytes: cfg.disk.reclaim_threshold(),
        next_writer_reserve_bytes: OutputLease::WRITER_RESERVATION_BYTES,
        disk_gate_reason,
        volumes,
        isolated_pool: measure_pool(home, cfg.disk.cache_limit_bytes),
    }
}

fn effective_repo(task: &Task, fallback: &Path) -> PathBuf {
    if task.repo.as_os_str().is_empty() || task.repo == Path::new(".") {
        fallback.to_path_buf()
    } else {
        task.repo.clone()
    }
}

fn observe_retained_run(home: &Path, task: &Task, now: Timestamp) -> Option<RetainedRunEvidence> {
    let run_id = task.execution_runs().last()?.clone();
    let state = match RunState::load_under(&run_id, home) {
        Ok(s) if s.id == run_id => s,
        Ok(_) => {
            return Some(RetainedRunEvidence {
                run_id,
                status: None,
                saved_build_cache: None,
                liveness: Liveness::Unknown,
                resumable: false,
                parked: false,
                has_active_seats: false,
                shared_cache_checkpoint: false,
                checkpoint_at: None,
                checkpoint_node: None,
                released_or_retired: false,
                saved_config_compatibility: IsolationCompatibility::Unsupported {
                    reason: "run record id mismatch".to_owned(),
                },
                worktree_paths: Vec::new(),
                unreadable: Some("run record id mismatch".to_owned()),
            });
        }
        Err(error) => {
            return Some(RetainedRunEvidence {
                run_id,
                status: None,
                saved_build_cache: None,
                liveness: Liveness::Unknown,
                resumable: false,
                parked: false,
                has_active_seats: false,
                shared_cache_checkpoint: false,
                checkpoint_at: None,
                checkpoint_node: None,
                released_or_retired: false,
                saved_config_compatibility: IsolationCompatibility::Unsupported {
                    reason: format!("unreadable run state: {error:#}"),
                },
                worktree_paths: Vec::new(),
                unreadable: Some(format!("{error:#}")),
            });
        }
    };
    let working = crate::daemon::is_working_on(home, &run_id, now);
    let liveness = state.liveness_under(home, working);
    let resumable = crate::handover::resume_refusal_under(&state, Some(home)).is_none();
    let checkpoint = state.resource_block.as_ref().filter(|b| {
        b.kind == "shared build cache" && matches!(b.cause, ResourceBlockCause::Timeout { .. })
    });
    let mut worktree_paths = vec![state.worktree_root()];
    worktree_paths.extend(
        state
            .candidates
            .iter()
            .map(|c| c.worktree.clone())
            .filter(|p| !p.as_os_str().is_empty()),
    );
    Some(RetainedRunEvidence {
        run_id,
        status: Some(state.status),
        saved_build_cache: Some(state.config.verify.build_cache),
        liveness,
        resumable,
        parked: state.parked,
        has_active_seats: !state.active.is_empty(),
        shared_cache_checkpoint: checkpoint.is_some(),
        checkpoint_at: checkpoint.map(|b| b.at),
        checkpoint_node: checkpoint.map(|b| b.node.clone()),
        released_or_retired: state.released_to.is_some()
            || state.retired_to.is_some()
            || state.pr_taken_over_by.is_some(),
        saved_config_compatibility: build_target::isolation_compatibility(&state.config),
        worktree_paths,
        unreadable: None,
    })
}

fn elapsed_secs(from: Timestamp, to: Timestamp) -> u64 {
    ((to.as_nanosecond() - from.as_nanosecond()).max(0) / 1_000_000_000) as u64
}

/// Latest live waits and recorded timeouts, read once per queue snapshot.
#[derive(Default)]
pub struct CacheWaits(BTreeMap<PathBuf, Vec<ObservedCacheWait>>);

impl CacheWaits {
    /// Index only waits provably on a configured shared cache. A stale live-wait
    /// record on a dead or unidentifiable driver is not evidence of persistence.
    pub fn collect(home: &Path, tasks: &[Task], now: Timestamp) -> Self {
        let mut index = Self::default();
        for task in tasks {
            if task.status == TaskStatus::Done {
                continue;
            }
            let Some(id) = task.execution_runs().last() else {
                continue;
            };
            let Ok(state) = RunState::load_under(id, home) else {
                continue;
            };
            if state.id != *id
                || !task.assignment_accepts(&state)
                || state.config.verify.build_cache != BuildCache::Shared
            {
                continue;
            }
            let Some(dir) = state.config.verify.cache_dir() else {
                continue;
            };
            if let Some(w) = &state.resource_wait
                && w.kind == "shared build cache"
                && w.since <= now
                && state.liveness_under(home, crate::daemon::is_working_on(home, id, now))
                    == Liveness::Live
                && let Some(holder) = w.holder.strip_prefix(&format!("{}: ", dir.display()))
            {
                index
                    .0
                    .entry(dir.clone())
                    .or_default()
                    .push(ObservedCacheWait {
                        run_id: id.clone(),
                        node: w.node.clone(),
                        kind: w.kind.clone(),
                        holder: holder.to_owned(),
                        waited_secs: elapsed_secs(w.since, now),
                        limit_secs: w.limit_secs,
                        timed_out: false,
                        observed_at: w.since,
                        matches_current_lease: false,
                    });
            }
            if let Some(b) = &state.resource_block
                && b.kind == "shared build cache"
                && b.at <= now
                && let ResourceBlockCause::Timeout {
                    waited_secs,
                    limit_secs,
                } = b.cause
                && waited_secs >= limit_secs
                && limit_secs > 0
                && let Some((budget, tail)) = b
                    .detail
                    .strip_prefix(&format!("{}: timed out after ", dir.display()))
                    .and_then(|s| s.split_once("s waiting for the build cache at "))
                && budget.parse::<u64>().is_ok()
                && let Some(holder) = tail
                    .strip_prefix(&format!("{} (", dir.display()))
                    .and_then(|s| s.strip_suffix(')'))
            {
                index.0.entry(dir).or_default().push(ObservedCacheWait {
                    run_id: id.clone(),
                    node: b.node.clone(),
                    kind: b.kind.clone(),
                    holder: holder.to_owned(),
                    waited_secs,
                    limit_secs,
                    timed_out: true,
                    observed_at: b.at,
                    matches_current_lease: false,
                });
            }
        }
        index
    }

    fn for_lease(&self, dir: Option<&Path>, lease: &CacheLeaseEvidence) -> Vec<ObservedCacheWait> {
        let mut waits = dir
            .and_then(|dir| self.0.get(dir))
            .cloned()
            .unwrap_or_default();
        if let CacheLeaseEvidence::ActiveNamed {
            run,
            node,
            seat,
            pid,
            acquired_at,
            ..
        } = lease
        {
            let holder = cache::named_holder_description(run, node, seat, *pid);
            for w in &mut waits {
                // The same borrower can release and reacquire. Don't credit an
                // old wait to its new lease, even when every identity field matches.
                w.matches_current_lease = w.run_id != *run
                    && w.holder == holder
                    && w.observed_at >= *acquired_at
                    && (!w.timed_out || elapsed_secs(*acquired_at, w.observed_at) >= w.waited_secs);
            }
        }
        waits
    }
}

/// Render structured cache-isolation evidence and evaluation for the Conductor
/// prompt.
#[must_use]
pub fn render_for_prompt(ev: &CacheIsolationEvidence, eval: &Evaluation) -> String {
    serde_json::json!({
        "evaluation": eval,
        "shared_cache_dir": ev.shared_cache_dir,
        "timeout_resource_wait_secs": ev.timeout_resource_wait_secs,
        "sustained_threshold_secs": ev.sustained_threshold_secs,
        "lease": ev.lease,
        "waits": ev.waits,
        "compatibility": ev.compatibility,
        "disk": ev.disk,
        "task_state": {
            "status": ev.task_status.as_str(),
            "active_run": ev.active_run,
            "explicit_build_cache": ev.explicit_build_cache,
            "urgent_or_immediate": ev.urgent_or_immediate,
            "hold_kind": ev.hold_kind,
            "configured_build_cache": ev.configured_build_cache,
            "conductor_choice": ev.conductor_choice,
        },
        "retained_run": ev.retained_run,
    })
    .to_string()
}

/// Outcome of applying a [`CacheIsolationDecision`] under task ownership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Applied isolation for future runs of the task.
    IsolatedNewRuns {
        /// Fingerprint authorized.
        fingerprint: String,
    },
    /// No-op: already applied or ordinary waiting.
    NoOp {
        /// Explanation.
        reason: String,
    },
    /// Fail-closed refusal; neither task nor run was mutated.
    Refused {
        /// Typed refusal category.
        reason: RefusalReason,
        /// Explanation.
        detail: String,
    },
}

/// Revalidate live evidence under an already-held task claim and apply
/// `decision` if and only if every safety and admission check still holds.
#[allow(clippy::too_many_arguments)]
pub fn apply_decision(
    home: &Path,
    repo: &Path,
    cfg: &Config,
    queue: &Queue,
    task: &mut Task,
    decision: &CacheIsolationDecision,
    reason: Option<String>,
    now: Timestamp,
) -> Result<ApplyOutcome> {
    apply_decision_with(
        home,
        repo,
        cfg,
        queue,
        task,
        decision,
        reason,
        now,
        cache::inspect,
        crate::disk::managed_free_bytes,
        build_target::measure_isolated_pool,
    )
}

/// [`apply_decision`] with injectable probes for deterministic testing.
#[allow(clippy::too_many_arguments)]
pub fn apply_decision_with<I, F, P>(
    home: &Path,
    repo: &Path,
    cfg: &Config,
    queue: &Queue,
    task: &mut Task,
    decision: &CacheIsolationDecision,
    reason: Option<String>,
    now: Timestamp,
    inspect_lease: I,
    free_bytes: F,
    measure_pool: P,
) -> Result<ApplyOutcome>
where
    I: Fn(&Path, &Path) -> LeaseInspection,
    F: Fn(&Path) -> Result<u64>,
    P: Fn(&Path, u64) -> IsolatedPoolCapacity,
{
    let active_run = crate::daemon::is_working_on_task(home, &task.id, now);

    let evidence = collect_at(
        home,
        repo,
        cfg,
        task,
        active_run,
        now,
        inspect_lease,
        &free_bytes,
        &measure_pool,
        |dir, lease| CacheWaits::collect(home, &queue.list(), now).for_lease(Some(dir), lease),
        Stage::Selection,
    );
    let eval = evaluate(&evidence);
    match eval {
        Evaluation::Wait { reason: wait, .. } => Ok(ApplyOutcome::NoOp {
            reason: format!("live revalidation returned wait ({wait:?})"),
        }),
        Evaluation::Refuse {
            reason: ref_reason,
            fingerprint,
            detail,
            actionable,
        } => {
            if actionable {
                raise_refusal_notice(
                    home,
                    task,
                    evidence.retained_run.as_ref().map(|r| r.run_id.as_str()),
                    ref_reason,
                    &fingerprint,
                    &detail,
                );
            }
            Ok(ApplyOutcome::Refused {
                reason: ref_reason,
                detail,
            })
        }
        Evaluation::Isolate {
            target: IsolationTarget::NewRuns,
            fingerprint,
            summary,
        } => {
            if decision.fingerprint() != fingerprint {
                return Ok(ApplyOutcome::NoOp { reason: "cache-isolation authorization no longer matches the observed lease and admission".into() });
            }
            let audit_reason = reason
                .filter(|s| !s.is_empty())
                .map_or_else(|| summary.clone(), |s| format!("{summary}; Conductor: {s}"));
            let choice = ConductorBuildCache {
                mode: BuildCache::Isolated,
                source: SOURCE_CONDUCTOR.to_owned(),
                fingerprint: fingerprint.clone(),
                decided_at: now,
                reason: Some(audit_reason),
                fallback: None,
            };
            if !queue.commit_cache_choice(task, choice)? {
                return Ok(ApplyOutcome::NoOp {
                    reason: "task changed during cache admission; preserving current owner state"
                        .into(),
                });
            }
            raise_isolated_notice(home, task, &fingerprint, &summary);
            Ok(ApplyOutcome::IsolatedNewRuns { fingerprint })
        }
    }
}

/// Result of dispatcher revalidation right before starting a new run selected
/// by Conductor for isolated builds.
#[derive(Debug, Clone)]
pub enum DispatchRevalidation {
    /// Isolated admission is still proven safe; proceed in isolated mode.
    AdmitIsolated,
    /// Isolated admission is no longer valid, but normal shared admission
    /// safely passes; fall back to shared mode with an audit record.
    FallbackToShared {
        /// Audit record to persist on `task.conductor_build_cache`.
        fallback: ConductorCacheFallback,
        /// Deduplicated notice describing the fallback.
        notice: Notice,
    },
    /// Isolated admission failed and shared admission is also unsafe; revert
    /// Conductor's isolated selection and let ordinary disk/wait gates hold.
    HoldForWait {
        /// Audit record to persist on `task.conductor_build_cache`.
        fallback: ConductorCacheFallback,
        /// Deduplicated notice describing why admission closed.
        notice: Notice,
    },
}

/// Revalidate Conductor-selected isolated mode at dispatch time before minting
/// a new run. Reuses command compatibility, `disk_gate_at`,
/// `OutputLease::probe_volume_admission`, `OutputLease::admit_isolated`, and
/// `measure_isolated_pool`.
pub fn revalidate_for_dispatch(
    home: &Path,
    repo: &Path,
    isolated_cfg: &Config,
    task: &Task,
    now: Timestamp,
) -> DispatchRevalidation {
    revalidate_for_dispatch_with(
        home,
        repo,
        isolated_cfg,
        task,
        now,
        cache::inspect,
        crate::disk::managed_free_bytes,
        build_target::measure_isolated_pool,
    )
}

/// [`revalidate_for_dispatch`] with injectable probes for deterministic testing.
#[allow(clippy::too_many_arguments)]
pub fn revalidate_for_dispatch_with<I, F, P>(
    home: &Path,
    repo: &Path,
    isolated_cfg: &Config,
    task: &Task,
    now: Timestamp,
    inspect_lease: I,
    free_bytes: F,
    measure_pool: P,
) -> DispatchRevalidation
where
    I: Fn(&Path, &Path) -> LeaseInspection,
    F: Fn(&Path) -> Result<u64>,
    P: Fn(&Path, u64) -> IsolatedPoolCapacity,
{
    let mut shared_cfg = isolated_cfg.clone();
    shared_cfg.verify.build_cache = BuildCache::Shared;
    let evidence = collect_at(
        home,
        repo,
        &shared_cfg,
        task,
        false,
        now,
        &inspect_lease,
        &free_bytes,
        &measure_pool,
        |dir, lease| {
            let tasks = Queue::at(home.join("queue")).list();
            CacheWaits::collect(home, &tasks, now).for_lease(Some(dir), lease)
        },
        Stage::Dispatch,
    );
    let isolated_failure = match evaluate_at(&evidence, Stage::Dispatch) {
        Evaluation::Isolate { fingerprint, .. }
            if task
                .conductor_build_cache
                .as_ref()
                .is_some_and(|c| c.active() && c.fingerprint == fingerprint) =>
        {
            OutputLease::admit_with(
                home,
                &isolated_paths(home, repo, isolated_cfg),
                isolated_cfg
                    .disk
                    .reclaim_threshold()
                    .max(isolated_cfg.disk.min_free_bytes),
                &free_bytes,
            )
            .err()
            .map(|error| {
                (
                    RefusalReason::DiskAdmissionUnavailable,
                    format!("isolated output admission refused: {error:#}"),
                )
            })
        }
        Evaluation::Refuse { reason, detail, .. } => Some((reason, detail)),
        _ => Some((
            RefusalReason::ContentionChanged,
            "the authorized shared-cache wait and live named holder no longer match".to_owned(),
        )),
    };

    let Some((reason, detail)) = isolated_failure else {
        return DispatchRevalidation::AdmitIsolated;
    };

    let shared_block =
        shared_dispatch_block_with(home, repo, &shared_cfg, &inspect_lease, &free_bytes);

    let fp = task
        .conductor_build_cache
        .as_ref()
        .map(|c| c.fingerprint.clone())
        .unwrap_or_else(|| format!("dispatch-fallback:{}", reason.as_str()));

    if shared_block.is_none() {
        let fallback = ConductorCacheFallback {
            at: now,
            reason,
            detail: detail.clone(),
            fingerprint: fp.clone(),
            fell_back_to_shared: true,
        };
        let notice = Notice::info(
            &format!("{ISOLATION_NOTICE_PREFIX}{}", task.id),
            format!(
                "Task {} fell back from Conductor-selected isolated builds to shared build cache at dispatch: {detail}.",
                task.short()
            ),
        )
        .link(Link::Task {
            id: task.id.clone(),
        })
        .about([task.id.clone()])
        .cause(format!("fallback:{}:{fp}", reason.as_str()));
        DispatchRevalidation::FallbackToShared { fallback, notice }
    } else {
        let detail = format!(
            "{detail}; shared admission: {}",
            shared_block.as_deref().unwrap_or_default()
        );
        let fallback = ConductorCacheFallback {
            at: now,
            reason,
            detail: detail.clone(),
            fingerprint: fp.clone(),
            fell_back_to_shared: false,
        };
        let notice = Notice::warn(
            &format!("{REFUSAL_NOTICE_PREFIX}{}", task.id),
            format!(
                "Task {} could not admit Conductor-selected isolated builds at dispatch ({detail}), and shared admission is also unavailable; returning to the ordinary wait path.",
                task.short()
            ),
        )
        .link(Link::Task {
            id: task.id.clone(),
        })
        .about([task.id.clone()])
        .cause(format!("dispatch-hold:{}:{fp}", reason.as_str()));
        DispatchRevalidation::HoldForWait { fallback, notice }
    }
}

/// Recheck a dispatch hold before falling back to shared mode.
pub(crate) fn shared_dispatch_block(home: &Path, repo: &Path, cfg: &Config) -> Option<String> {
    shared_dispatch_block_with(
        home,
        repo,
        cfg,
        &cache::inspect,
        &crate::disk::managed_free_bytes,
    )
}

fn shared_dispatch_block_with(
    home: &Path,
    repo: &Path,
    cfg: &Config,
    inspect: &impl Fn(&Path, &Path) -> LeaseInspection,
    free_bytes: &impl Fn(&Path) -> Result<u64>,
) -> Option<String> {
    if let Some(reason) =
        crate::daemon::disk_gate_with_probe(repo, cfg, || home.to_owned(), free_bytes)
    {
        return Some(reason);
    }
    let mut paths = vec![
        repo.to_owned(),
        home.to_owned(),
        cfg.graph
            .worktree_root
            .clone()
            .unwrap_or_else(crate::run::default_worktree_root),
    ];
    if let Some(dir) = cfg.verify.cache_dir() {
        match inspect(home, &dir) {
            LeaseInspection::Free | LeaseInspection::Stale { .. } => (),
            LeaseInspection::Unknown { detail } => return Some(detail),
            _ => return Some("shared cache or its outputs are still owned".into()),
        }
        paths.push(dir);
    }
    // Even an opted-out shared floor cannot turn unknown space into proof for
    // an automatic fallback. The ordinary writer admission remains authoritative.
    match OutputLease::probe_volume_admission(home, &paths, free_bytes) {
        Err(error) => {
            return Some(format!(
                "could not measure shared output volumes: {error:#}"
            ));
        }
        Ok(volumes) if volumes.is_empty() => {
            return Some("no shared output volumes identified".into());
        }
        Ok(_) => (),
    }
    OutputLease::admit_with(home, &paths, cfg.disk.min_free_bytes, free_bytes)
        .err()
        .map(|error| format!("shared output admission refused: {error:#}"))
}

/// Raise a single deduplicated informational notice when Conductor applies
/// automatic build-cache isolation.
fn raise_isolated_notice(home: &Path, task: &Task, fingerprint: &str, summary: &str) {
    let message = format!(
        "Conductor selected isolated build cache for a new run of task {} ({summary}).",
        task.short()
    );
    let notice = Notice::info(&format!("{ISOLATION_NOTICE_PREFIX}{}", task.id), message)
        .link(Link::Task {
            id: task.id.clone(),
        })
        .about([task.id.clone()])
        .cause(format!("isolated:new-runs:{fingerprint}"));
    let _ = Notices::at(home.join("notifications")).raise(notice);
}

/// Raise a deduplicated actionable refusal notice keyed by task and quantized
/// evidence fingerprint, so unchanged refusal evidence never pages repeatedly.
pub fn raise_refusal_notice(
    home: &Path,
    task: &Task,
    related_run: Option<&str>,
    reason: RefusalReason,
    fingerprint: &str,
    detail: &str,
) {
    let mut notice = Notice::warn(
        &format!("{REFUSAL_NOTICE_PREFIX}{}", task.id),
        format!(
            "Automatic build-cache isolation refused for task {} ({}): {detail}.",
            task.short(),
            reason.as_str()
        ),
    )
    .link(Link::Task {
        id: task.id.clone(),
    })
    .about([task.id.clone()])
    .cause(format!("refused:{}:{fingerprint}", reason.as_str()));
    if let Some(run) = related_run {
        notice = notice.for_run(Some(run.to_owned()));
    }
    let _ = Notices::at(home.join("notifications")).raise(notice);
}

#[cfg(test)]
mod tests;
