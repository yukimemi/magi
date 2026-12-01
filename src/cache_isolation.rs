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

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::build_target::{
    self, IsolatedPoolCapacity, IsolationCompatibility,
};
use crate::cache::{self, LeaseInspection};
use crate::config::{BuildCache, Config};
use crate::notices::{Link, Notice, Notices};
use crate::proc::Quiet as _;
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
    /// Retained run id when this decision authorized an idle checkpoint migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_run: Option<String>,
    /// Recorded when dispatch revalidation could not admit isolated mode and
    /// reverted/fell back to shared mode, preventing oscillate loops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<ConductorCacheFallback>,
}

impl ConductorBuildCache {
    /// Whether this selection is currently active for new runs.
    #[must_use]
    pub fn active(&self) -> bool {
        self.fallback.is_none() && self.target_run.is_none()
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

/// Persistent audit record on [`RunState`] for a validated idle
/// shared-cache resource-checkpoint migration to isolated mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCacheMigration {
    /// Prior build-cache mode (`BuildCache::Shared`).
    pub from: BuildCache,
    /// Migrated build-cache mode (`BuildCache::Isolated`).
    pub to: BuildCache,
    /// Producer identity ([`SOURCE_CONDUCTOR`]).
    pub source: String,
    /// Quantized evidence fingerprint authorized for this migration.
    pub fingerprint: String,
    /// When the migration was saved.
    pub migrated_at: Timestamp,
    /// Timestamp of the shared-cache `resource_block` checkpoint migrated.
    pub checkpoint_at: Timestamp,
    /// Node recorded on the checkpoint `resource_block`.
    pub checkpoint_node: String,
    /// Concise audit summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Bounded typed decision Conductor may include in a [`crate::conduct::Decision`].
///
/// Cannot express arbitrary config changes, owner-override removal, lock
/// clearing, or forced re-competition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CacheIsolationDecision {
    /// Select isolated builds for future runs of this task.
    IsolateNewRuns {
        /// Exact quantized evidence fingerprint shown to Conductor.
        fingerprint: String,
    },
    /// Migrate an idle retained run stopped at a shared-cache resource
    /// checkpoint to isolated mode while preserving all other saved run state.
    IsolateRetainedRun {
        /// Exact full run id owned by this task.
        run: String,
        /// Exact quantized evidence fingerprint shown to Conductor.
        fingerprint: String,
    },
}

impl CacheIsolationDecision {
    /// Quantized evidence fingerprint carried by this decision.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        match self {
            Self::IsolateNewRuns { fingerprint }
            | Self::IsolateRetainedRun { fingerprint, .. } => fingerprint,
        }
    }

    /// Target implied by this decision.
    #[must_use]
    pub fn target(&self) -> IsolationTarget {
        match self {
            Self::IsolateNewRuns { .. } => IsolationTarget::NewRuns,
            Self::IsolateRetainedRun { run, .. } => {
                IsolationTarget::RetainedRun { run: run.clone() }
            }
        }
    }
}

/// What a bounded isolation decision applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IsolationTarget {
    /// Future runs of the task (never retroactively modifies an existing run).
    NewRuns,
    /// One specific idle retained run stopped at a shared-cache checkpoint.
    RetainedRun {
        /// Exact full run id.
        run: String,
    },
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
    /// Disk headroom, active writer reservations, and isolated pool capacity.
    pub disk: DiskAdmissionEvidence,
}

/// Compute the sustained contention threshold from `[graph] timeout_resource_wait`.
#[must_use]
pub fn sustained_threshold_secs(timeout_resource_wait_secs: u64) -> u64 {
    (timeout_resource_wait_secs / 2).max(1)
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
    let base_fp = |tag: &str| quantized_fingerprint(ev, tag);

    // 1. Preserve terminal tasks, explicit owner choices, manual holds, active
    //    runs, already-isolated config, and urgent/immediate policy.
    if ev.task_status == TaskStatus::Done {
        return Evaluation::Wait {
            reason: WaitReason::TaskTerminal,
            fingerprint: base_fp("wait:terminal"),
        };
    }
    if ev.explicit_build_cache.is_some() {
        return Evaluation::Wait {
            reason: WaitReason::ExplicitOwnerChoice,
            fingerprint: base_fp("wait:explicit_owner"),
        };
    }
    if matches!(ev.hold_kind, HoldKind::Manual | HoldKind::LegacyUnknown) {
        return Evaluation::Wait {
            reason: WaitReason::ManualHold,
            fingerprint: base_fp("wait:manual_hold"),
        };
    }
    if ev.active_run {
        return Evaluation::Wait {
            reason: WaitReason::ActiveRun,
            fingerprint: base_fp("wait:active_run"),
        };
    }

    let retained_resumable = ev.retained_run.as_ref().filter(|r| {
        !ev.fresh_start
            && (r.resumable || r.unreadable.is_some() || r.liveness != Liveness::Dead)
    });

    if retained_resumable.is_none() {
        if ev.configured_build_cache == BuildCache::Isolated {
            return Evaluation::Wait {
                reason: WaitReason::AlreadyIsolated,
                fingerprint: base_fp("wait:already_isolated"),
            };
        }
        if ev.urgent_or_immediate && ev.compatibility == IsolationCompatibility::Supported {
            return Evaluation::Wait {
                reason: WaitReason::UrgentPolicyApplies,
                fingerprint: base_fp("wait:urgent_policy"),
            };
        }
        if ev
            .conductor_choice
            .as_ref()
            .is_some_and(ConductorBuildCache::active)
        {
            return Evaluation::Wait {
                reason: WaitReason::AlreadySelectedByConductor,
                fingerprint: base_fp("wait:already_selected"),
            };
        }
    } else if let Some(run) = retained_resumable
        && run.saved_build_cache == Some(BuildCache::Isolated)
    {
        return Evaluation::Wait {
            reason: WaitReason::AlreadyIsolated,
            fingerprint: base_fp("wait:retained_already_isolated"),
        };
    }

    if ev.shared_cache_dir.is_none()
        || (retained_resumable.is_none()
            && ev.compatibility == IsolationCompatibility::NoSharedCache)
    {
        return Evaluation::Wait {
            reason: WaitReason::NoSharedCache,
            fingerprint: base_fp("wait:no_shared_cache"),
        };
    }

    // 2. Fail closed on unknown ownership or unnamed output ownership before
    //    checking contention thresholds; never isolate or clear locks.
    match &ev.lease {
        CacheLeaseEvidence::Unknown { detail } => {
            let reason = RefusalReason::UnknownCacheOwnership;
            return Evaluation::Refuse {
                reason,
                fingerprint: base_fp(reason.as_str()),
                detail: format!(
                    "shared build cache lease is unreadable or unavailable ({detail}); \
                     failing closed without automatic isolation or lock clearing"
                ),
                actionable: true,
            };
        }
        CacheLeaseEvidence::UnnamedOutputs { last_run } => {
            let reason = RefusalReason::UnnamedOutputOwnership;
            let suffix = last_run
                .as_deref()
                .map(|r| format!(" (last recorded borrower: {r})"))
                .unwrap_or_default();
            return Evaluation::Refuse {
                reason,
                fingerprint: base_fp(reason.as_str()),
                detail: format!(
                    "shared build cache output lease is held without a confirmed named live holder{suffix}; \
                     failing closed without automatic isolation or lock clearing"
                ),
                actionable: true,
            };
        }
        CacheLeaseEvidence::Free | CacheLeaseEvidence::Stale { .. } => {
            return Evaluation::Wait {
                reason: WaitReason::NoActiveContention,
                fingerprint: base_fp("wait:no_contention"),
            };
        }
        CacheLeaseEvidence::ActiveNamed {
            run: holder_run,
            node: holder_node,
            held_secs,
            ..
        } => {
            if retained_resumable.is_some_and(|r| r.run_id == *holder_run) {
                return Evaluation::Wait {
                    reason: WaitReason::SelfHolder,
                    fingerprint: base_fp("wait:self_holder"),
                };
            }
            let threshold = ev.sustained_threshold_secs.max(1);
            let sustained = *held_secs >= threshold
                || ev
                    .waits
                    .iter()
                    .any(|w| w.timed_out || w.waited_secs >= threshold)
                || retained_resumable.is_some_and(|r| r.shared_cache_checkpoint);
            if !sustained {
                return Evaluation::Wait {
                    reason: WaitReason::ContentionNotSustained,
                    fingerprint: base_fp("wait:not_sustained"),
                };
            }

            // 3. Contention is sustained under a confirmed named holder.
            //    Determine target and enforce retained-run safety first.
            let (target, effective_compat) = if let Some(run) = retained_resumable {
                if run.unreadable.is_some() {
                    let reason = RefusalReason::RetainedRunUnsafeToMigrate;
                    return Evaluation::Refuse {
                        reason,
                        fingerprint: base_fp(reason.as_str()),
                        detail: format!(
                            "retained run {} is unreadable ({}); keeping saved mode and ordinary recovery without re-competing",
                            run.run_id,
                            run.unreadable.as_deref().unwrap_or("unknown error")
                        ),
                        actionable: true,
                    };
                }
                if run.liveness != Liveness::Dead {
                    let reason = RefusalReason::RetainedRunNotIdle;
                    return Evaluation::Refuse {
                        reason,
                        fingerprint: base_fp(reason.as_str()),
                        detail: format!(
                            "retained run {} liveness is {:?}; refusing migration and preserving active/unknown execution",
                            run.run_id, run.liveness
                        ),
                        actionable: true,
                    };
                }
                let idle_checkpoint = run.status == Some(RunStatus::Blocked)
                    && run.resumable
                    && !run.parked
                    && !run.has_active_seats
                    && !run.released_or_retired
                    && run.saved_build_cache == Some(BuildCache::Shared)
                    && run.shared_cache_checkpoint
                    && run.checkpoint_at.is_some();
                if !idle_checkpoint {
                    let reason = RefusalReason::RetainedRunUnsafeToMigrate;
                    return Evaluation::Refuse {
                        reason,
                        fingerprint: base_fp(reason.as_str()),
                        detail: format!(
                            "retained run {} is not at a validated idle shared-cache resource checkpoint; \
                             keeping saved mode and ordinary same-run recovery (no new-run override applied)",
                            run.run_id
                        ),
                        actionable: true,
                    };
                }
                (
                    IsolationTarget::RetainedRun {
                        run: run.run_id.clone(),
                    },
                    &run.saved_config_compatibility,
                )
            } else {
                (IsolationTarget::NewRuns, &ev.compatibility)
            };

            // 4. Command and worktree-setup compatibility.
            match effective_compat {
                IsolationCompatibility::Supported => {}
                IsolationCompatibility::NoSharedCache => {
                    return Evaluation::Wait {
                        reason: WaitReason::NoSharedCache,
                        fingerprint: base_fp("wait:no_shared_cache"),
                    };
                }
                IsolationCompatibility::Unsupported { reason: why } => {
                    let reason = RefusalReason::UnsupportedCommands;
                    return Evaluation::Refuse {
                        reason,
                        fingerprint: base_fp(reason.as_str()),
                        detail: format!(
                            "isolated builds are unsupported for this repository's commands/setup ({why}); failing closed"
                        ),
                        actionable: true,
                    };
                }
            }

            // 5. Disk headroom, active writer reservations, reclaim threshold,
            //    and isolated pool capacity.
            if let Some((reason, detail)) = check_disk_and_pool(&ev.disk) {
                return Evaluation::Refuse {
                    reason,
                    fingerprint: base_fp(reason.as_str()),
                    detail,
                    actionable: true,
                };
            }

            // 6. Prevent isolate <-> dispatch-fallback oscillation on unchanged evidence.
            let isolate_tag = match &target {
                IsolationTarget::NewRuns => "isolate:new_runs",
                IsolationTarget::RetainedRun { .. } => "isolate:retained_run",
            };
            let fp = base_fp(isolate_tag);
            if let Some(choice) = &ev.conductor_choice
                && let Some(fb) = &choice.fallback
                && (choice.fingerprint == fp || fb.fingerprint == fp)
            {
                return Evaluation::Refuse {
                    reason: RefusalReason::DispatchFallbackRecorded,
                    fingerprint: base_fp(RefusalReason::DispatchFallbackRecorded.as_str()),
                    detail: format!(
                        "dispatcher already fell back from automatic isolation under unchanged evidence ({}); \
                         suppressing repeated isolation",
                        fb.detail
                    ),
                    actionable: false,
                };
            }

            let summary = match &target {
                IsolationTarget::NewRuns => format!(
                    "sustained shared-cache contention (holder run {holder_run} node {holder_node}) with proven disk headroom and pool capacity; isolated builds admitted for new runs"
                ),
                IsolationTarget::RetainedRun { run } => format!(
                    "sustained shared-cache contention (holder run {holder_run} node {holder_node}) with proven disk headroom and pool capacity; idle shared-cache checkpoint on run {run} eligible for isolated migration"
                ),
            };
            Evaluation::Isolate {
                target,
                fingerprint: fp,
                summary,
            }
        }
    }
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
        let floor_required = disk
            .min_free_bytes
            .saturating_add(vol.active_reserved_bytes)
            .saturating_add(disk.next_writer_reserve_bytes);
        if disk.min_free_bytes > 0 && vol.free_bytes < floor_required {
            return Some((
                RefusalReason::DiskPressure,
                format!(
                    "volume {} ({}) has {} bytes free, below admission floor {} + active writer reservations {} + next writer reservation {} bytes (estimates, not quotas)",
                    vol.volume_id,
                    vol.paths.join(", "),
                    vol.free_bytes,
                    disk.min_free_bytes,
                    vol.active_reserved_bytes,
                    disk.next_writer_reserve_bytes
                ),
            ));
        }
        let headroom_required = base_threshold
            .saturating_add(vol.active_reserved_bytes)
            .saturating_add(disk.next_writer_reserve_bytes);
        if vol.free_bytes < headroom_required {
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
            limit_bytes,
            ..
        } => {
            if *limit_bytes > 0
                && used_bytes.saturating_add(disk.next_writer_reserve_bytes) > *limit_bytes
            {
                Some((
                    RefusalReason::PoolCapacityExhausted,
                    format!(
                        "isolated build pool uses {used_bytes} bytes with cap {limit_bytes} bytes; \
                         insufficient headroom for next writer reservation {} bytes (estimates, not quotas)",
                        disk.next_writer_reserve_bytes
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
    let threshold = ev.sustained_threshold_secs.max(1);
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
            held_secs,
            ..
        } => {
            let sustained = *held_secs >= threshold
                || ev
                    .waits
                    .iter()
                    .any(|w| w.timed_out || w.waited_secs >= threshold)
                || ev
                    .retained_run
                    .as_ref()
                    .is_some_and(|r| r.shared_cache_checkpoint);
            format!("active:{run}:{node}:sustained={sustained}")
        }
    };
    let compat_band = match &ev.compatibility {
        IsolationCompatibility::Supported => "supported",
        IsolationCompatibility::NoSharedCache => "no_shared_cache",
        IsolationCompatibility::Unsupported { .. } => "unsupported",
    };
    let disk_band = match check_disk_and_pool(&ev.disk) {
        None => "admitted",
        Some((r, _)) => r.as_str(),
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
        "v1|task={}|status={}|hold={:?}|explicit={:?}|cfg={:?}|lease={}|compat={}|disk={}|retained={}|out={}",
        ev.task_id,
        ev.task_status.as_str(),
        ev.hold_kind,
        ev.explicit_build_cache,
        ev.configured_build_cache,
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

/// Collect structured evidence for `task` using the real filesystem, lease,
/// pool, and disk probes.
pub fn collect_evidence(
    home: &Path,
    repo: &Path,
    cfg: &Config,
    task: &Task,
    all_tasks: &[Task],
    active_run: bool,
    now: Timestamp,
) -> CacheIsolationEvidence {
    collect_evidence_with(
        home,
        repo,
        cfg,
        task,
        all_tasks,
        active_run,
        now,
        cache::inspect,
        crate::disk::managed_free_bytes,
        build_target::measure_isolated_pool,
    )
}

/// [`collect_evidence`] with injectable probes for deterministic testing.
#[allow(clippy::too_many_arguments)]
pub fn collect_evidence_with<I, F, P>(
    home: &Path,
    repo: &Path,
    cfg: &Config,
    task: &Task,
    all_tasks: &[Task],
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
    let effective_repo = effective_repo(task, repo);
    let retained_run = observe_retained_run(home, task, now);
    let target_cfg = retained_run
        .as_ref()
        .filter(|r| !task.fresh_start && r.resumable && r.unreadable.is_none())
        .and_then(|r| RunState::load_under(&r.run_id, home).ok())
        .map(|s| s.config);
    let eval_cfg = target_cfg.as_ref().unwrap_or(cfg);
    let shared_cache_dir = eval_cfg.verify.cache_dir();
    let timeout_secs = eval_cfg.graph.timeout_resource_wait;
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
                held_secs: (now.as_second() - acquired_at.as_second()).max(0) as u64,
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

    let waits = collect_cache_waits(home, shared_cache_dir.as_deref(), task, all_tasks, now);
    let compatibility = build_target::isolation_compatibility(cfg);

    let mut isolated_cfg = eval_cfg.clone();
    isolated_cfg.verify.build_cache = BuildCache::Isolated;
    let probe_repo = target_cfg
        .as_ref()
        .and_then(|_| {
            retained_run
                .as_ref()
                .and_then(|r| RunState::load_under(&r.run_id, home).ok())
                .map(|s| s.repo)
        })
        .unwrap_or_else(|| effective_repo.clone());

    let disk_gate_reason =
        crate::daemon::disk_gate_with_probe(&probe_repo, &isolated_cfg, || home.to_owned(), &free_bytes);

    let mut affected_paths = vec![
        probe_repo,
        eval_cfg
            .graph
            .worktree_root
            .clone()
            .unwrap_or_else(crate::run::default_worktree_root),
        home.to_path_buf(),
        build_target::root(home),
    ];
    if let Some(run) = &retained_run {
        affected_paths.extend(run.worktree_paths.iter().cloned());
    }

    let volumes = match OutputLease::probe_volume_admission(home, &affected_paths, &free_bytes) {
        Ok(volumes) => VolumeProbeResult::Measured { volumes },
        Err(error) => VolumeProbeResult::Unknown {
            detail: format!("{error:#}"),
        },
    };

    let isolated_pool = measure_pool(home, eval_cfg.disk.cache_limit_bytes);

    CacheIsolationEvidence {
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
        waits,
        compatibility,
        disk: DiskAdmissionEvidence {
            min_free_bytes: eval_cfg.disk.min_free_bytes,
            reclaim_free_bytes: eval_cfg.disk.reclaim_threshold(),
            next_writer_reserve_bytes: OutputLease::WRITER_RESERVATION_BYTES,
            disk_gate_reason,
            volumes,
            isolated_pool,
        },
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
    let resumable = state.status.resumable() && crate::handover::can_resume(&state);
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

fn same_cache_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .display()
            .to_string()
            .replace('\\', "/")
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

fn collect_cache_waits(
    home: &Path,
    shared_cache_dir: Option<&Path>,
    task: &Task,
    all_tasks: &[Task],
    now: Timestamp,
) -> Vec<ObservedCacheWait> {
    let Some(target_cache) = shared_cache_dir else {
        return Vec::new();
    };
    let mut seen_runs = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for t in std::iter::once(task).chain(all_tasks.iter()) {
        if !matches!(
            t.status,
            TaskStatus::Running | TaskStatus::Held | TaskStatus::Failed | TaskStatus::Queued
        ) {
            continue;
        }
        let Some(run_id) = t.execution_runs().last() else {
            continue;
        };
        if !seen_runs.insert(run_id.clone()) {
            continue;
        }
        let Ok(state) = RunState::load_under(run_id, home) else {
            continue;
        };
        if !state
            .config
            .verify
            .cache_dir()
            .is_some_and(|dir| same_cache_dir(&dir, target_cache))
        {
            continue;
        }
        if let Some(wait) = &state.resource_wait
            && wait.kind == "shared build cache"
        {
            out.push(ObservedCacheWait {
                run_id: state.id.clone(),
                node: wait.node.clone(),
                kind: wait.kind.clone(),
                holder: wait.holder.clone(),
                waited_secs: (now.as_second() - wait.since.as_second()).max(0) as u64,
                limit_secs: wait.limit_secs,
                timed_out: false,
            });
        }
        if let Some(block) = &state.resource_block
            && block.kind == "shared build cache"
            && let ResourceBlockCause::Timeout {
                waited_secs,
                limit_secs,
            } = block.cause
        {
            out.push(ObservedCacheWait {
                run_id: state.id.clone(),
                node: block.node.clone(),
                kind: block.kind.clone(),
                holder: block.detail.clone(),
                waited_secs,
                limit_secs,
                timed_out: true,
            });
        }
    }
    out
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
    /// Migrated an idle retained run at a shared-cache checkpoint.
    MigratedRetainedRun {
        /// Run id migrated.
        run: String,
        /// Fingerprint authorized.
        fingerprint: String,
        /// Whether the run record was already saved (crash-recovery completion).
        already_saved_on_run: bool,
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
    let all_tasks = queue.list();
    let active_run = crate::daemon::is_working_on_task(home, &task.id, now);

    // Crash-recovery idempotency for retained-run migration: if a prior attempt
    // persisted the run migration and crashed before saving the task record,
    // finish the queue side idempotently before live evaluation sees the run as
    // already isolated.
    if let CacheIsolationDecision::IsolateRetainedRun { run, fingerprint } = decision
        && let Some(outcome) = try_complete_partial_migration(
            home,
            queue,
            task,
            run,
            fingerprint,
            reason.clone(),
            now,
        )?
    {
        return Ok(outcome);
    }

    let evidence = collect_evidence_with(
        home,
        repo,
        cfg,
        task,
        &all_tasks,
        active_run,
        now,
        inspect_lease,
        &free_bytes,
        &measure_pool,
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
            target,
            fingerprint,
            summary,
        } => {
            if decision.fingerprint() != fingerprint || decision.target() != target {
                return Ok(ApplyOutcome::NoOp {
                    reason: format!(
                        "stale conductor cache-isolation decision (expected target {:?} fingerprint {}, got {:?} {})",
                        target,
                        fingerprint,
                        decision.target(),
                        decision.fingerprint()
                    ),
                });
            }
            let audit_reason = reason.or(Some(summary));
            match target {
                IsolationTarget::NewRuns => {
                    if task.operator_held()
                        || task.overrides.as_ref().and_then(|o| o.build_cache).is_some()
                    {
                        return Ok(ApplyOutcome::NoOp {
                            reason: "owner hold or explicit build-cache override present"
                                .to_owned(),
                        });
                    }
                    task.stamp_schema();
                    task.conductor_build_cache = Some(ConductorBuildCache {
                        mode: BuildCache::Isolated,
                        source: SOURCE_CONDUCTOR.to_owned(),
                        fingerprint: fingerprint.clone(),
                        decided_at: now,
                        reason: audit_reason.clone(),
                        target_run: None,
                        fallback: None,
                    });
                    queue.put(task)?;
                    raise_isolated_notice(
                        home,
                        task,
                        None,
                        &fingerprint,
                        audit_reason.as_deref().unwrap_or("sustained shared-cache contention"),
                    );
                    Ok(ApplyOutcome::IsolatedNewRuns { fingerprint })
                }
                IsolationTarget::RetainedRun { run } => {
                    match migrate_retained_run_with(
                        home,
                        queue,
                        task,
                        &run,
                        &fingerprint,
                        audit_reason,
                        now,
                        &free_bytes,
                        &measure_pool,
                    ) {
                        Ok(outcome) => Ok(outcome),
                        Err(err) => {
                            let detail = format!("{err:#}");
                            let ref_reason = RefusalReason::RetainedRunUnsafeToMigrate;
                            let ref_fp = quantized_fingerprint(&evidence, ref_reason.as_str());
                            raise_refusal_notice(
                                home,
                                task,
                                Some(&run),
                                ref_reason,
                                &ref_fp,
                                &detail,
                            );
                            Ok(ApplyOutcome::Refused {
                                reason: ref_reason,
                                detail,
                            })
                        }
                    }
                }
            }
        }
    }
}

/// Complete a previously persisted retained-run migration whose process crashed
/// between `RunState::save_under` and `Queue::put`.
fn try_complete_partial_migration(
    home: &Path,
    queue: &Queue,
    task: &mut Task,
    run_id: &str,
    fingerprint: &str,
    reason: Option<String>,
    now: Timestamp,
) -> Result<Option<ApplyOutcome>> {
    if task.operator_held()
        || task.overrides.as_ref().and_then(|o| o.build_cache).is_some()
        || task.fresh_start
        || task.execution_runs().last().map(String::as_str) != Some(run_id)
    {
        return Ok(None);
    }
    let run_dir = home.join("runs").join(run_id);
    if !run_dir.is_dir() {
        return Ok(None);
    }
    let Ok(_owner) = crate::pr_head::owner_lock(home, run_id) else {
        return Ok(None);
    };
    let Ok(_exec) = crate::driver::maintenance(home, run_id) else {
        return Ok(None);
    };
    let Ok(state) = RunState::load_under(run_id, home) else {
        return Ok(None);
    };
    if state.id != run_id || state.config.verify.build_cache != BuildCache::Isolated {
        return Ok(None);
    }
    let Some(migration) = &state.build_cache_migration else {
        return Ok(None);
    };
    if migration.source != SOURCE_CONDUCTOR || migration.fingerprint != fingerprint {
        return Ok(None);
    }
    let already_recorded = task.conductor_build_cache.as_ref().is_some_and(|c| {
        c.source == SOURCE_CONDUCTOR
            && c.fingerprint == fingerprint
            && c.target_run.as_deref() == Some(run_id)
    });
    let still_resource_held = is_machine_cache_resource_hold(task);
    if already_recorded && !still_resource_held {
        return Ok(Some(ApplyOutcome::NoOp {
            reason: format!("retained run {run_id} migration already completed"),
        }));
    }
    commit_task_migration(
        home,
        queue,
        task,
        run_id,
        fingerprint,
        reason.or_else(|| migration.reason.clone()),
        now,
    )?;
    Ok(Some(ApplyOutcome::MigratedRetainedRun {
        run: run_id.to_owned(),
        fingerprint: fingerprint.to_owned(),
        already_saved_on_run: true,
    }))
}

fn is_machine_cache_resource_hold(task: &Task) -> bool {
    task.status == TaskStatus::Held
        && task.hold_source == Some(HoldSource::Machine)
        && task
            .hold_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(cache::RESOURCE_HOLD))
}

fn commit_task_migration(
    home: &Path,
    queue: &Queue,
    task: &mut Task,
    run_id: &str,
    fingerprint: &str,
    reason: Option<String>,
    now: Timestamp,
) -> Result<()> {
    task.stamp_schema();
    task.conductor_build_cache = Some(ConductorBuildCache {
        mode: BuildCache::Isolated,
        source: SOURCE_CONDUCTOR.to_owned(),
        fingerprint: fingerprint.to_owned(),
        decided_at: now,
        reason: reason.clone(),
        target_run: Some(run_id.to_owned()),
        fallback: None,
    });
    if is_machine_cache_resource_hold(task) {
        // Release the machine cache hold back to Queued while preserving
        // attempts, runs, passes, resumption approvals, and pinned run so the
        // daemon resumes this exact run without re-competing.
        task.release_for_same_run_resume();
    }
    queue.put(task)?;
    raise_isolated_notice(
        home,
        task,
        Some(run_id),
        fingerprint,
        reason
            .as_deref()
            .unwrap_or("migrated idle shared-cache checkpoint to isolated build cache"),
    );
    Ok(())
}

/// Separately validated idle shared-cache resource-checkpoint transition for a
/// retained run.
///
/// Acquires locks non-blockingly in the repository's established lock order
/// (task claim held by caller -> public-head owner lock -> execution lease ->
/// candidate worktree output leases), revalidates liveness, HEAD, saved-config
/// compatibility, disk headroom, and pool capacity, mutates only
/// `config.verify.build_cache`, `build_cache_migration`, and one audit event,
/// and verifies every other serialized field of `RunState` is unchanged before
/// persisting.
#[allow(clippy::too_many_arguments)]
pub fn migrate_retained_run_with<F, P>(
    home: &Path,
    queue: &Queue,
    task: &mut Task,
    run_id: &str,
    fingerprint: &str,
    reason: Option<String>,
    now: Timestamp,
    free_bytes: &F,
    measure_pool: &P,
) -> Result<ApplyOutcome>
where
    F: Fn(&Path) -> Result<u64>,
    P: Fn(&Path, u64) -> IsolatedPoolCapacity,
{
    ensure!(!task.operator_held(), "task has a manual or legacy hold");
    ensure!(
        task.overrides
            .as_ref()
            .and_then(|o| o.build_cache)
            .is_none(),
        "task carries an explicit owner build-cache override"
    );
    ensure!(!task.fresh_start, "task requested a fresh start");
    ensure!(
        task.review_branch.is_none(),
        "task carries a pending review-branch selection"
    );
    ensure!(
        task.execution_runs().last().map(String::as_str) == Some(run_id),
        "run {run_id} is not the task's latest retained run"
    );
    ensure!(
        task.resume_override
            .as_ref()
            .and_then(|o| o.pinned_run.as_deref())
            .is_none_or(|p| p == run_id),
        "task has a resume pin for another run"
    );
    ensure!(
        task.disk_resume_run
            .as_deref()
            .is_none_or(|p| p == run_id),
        "task has a disk-resume pin for another run"
    );
    ensure!(
        !crate::daemon::is_working_on_task(home, &task.id, now)
            && !crate::daemon::is_working_on(home, run_id, now),
        "task or run is currently active"
    );

    let run_dir = home.join("runs").join(run_id);
    ensure!(run_dir.is_dir(), "run directory for {run_id} does not exist");

    // 1. Pre-lock liveness assessment (taking execution lease makes a run read
    //    as live, so liveness must be proven Dead beforehand and re-verified
    //    against the freshly reloaded record under locks).
    let pre = RunState::load_under(run_id, home).context("load retained run before locks")?;
    ensure!(pre.id == run_id, "retained run record id mismatch");
    let pre_liveness = pre.liveness_under(home, crate::daemon::is_working_on(home, run_id, now));
    ensure!(
        pre_liveness == Liveness::Dead,
        "retained run {run_id} is not proven idle (liveness={pre_liveness:?})"
    );

    // 2. Non-blocking locks in established order: owner lock, then execution lease.
    let _owner = crate::pr_head::owner_lock(home, run_id)
        .context("retained run owner lock unavailable")?;
    let _exec = crate::driver::maintenance(home, run_id)
        .context("retained run execution lease unavailable")?;

    // 3. Reload under both locks and ensure no driver activity occurred in between.
    let before = RunState::load_under(run_id, home).context("reload retained run under locks")?;
    ensure!(before.id == run_id, "retained run record id mismatch");
    ensure!(
        before.driver_pid == pre.driver_pid
            && before.driver_started_at == pre.driver_started_at
            && before.driver_exited == pre.driver_exited
            && before.passes.len() == pre.passes.len()
            && before.updated_at == pre.updated_at,
        "retained run {run_id} changed before locks were acquired"
    );

    // 4. Crash-recovery idempotency if already migrated under this fingerprint.
    if before.config.verify.build_cache == BuildCache::Isolated {
        if let Some(m) = &before.build_cache_migration
            && m.source == SOURCE_CONDUCTOR
            && m.fingerprint == fingerprint
        {
            commit_task_migration(home, queue, task, run_id, fingerprint, reason, now)?;
            return Ok(ApplyOutcome::MigratedRetainedRun {
                run: run_id.to_owned(),
                fingerprint: fingerprint.to_owned(),
                already_saved_on_run: true,
            });
        }
        bail!("retained run {run_id} is already in isolated mode");
    }

    // 5. Validate idle shared-cache resource checkpoint invariants.
    ensure!(
        before.status == RunStatus::Blocked && before.status.resumable(),
        "retained run {run_id} is not blocked and resumable (status={:?})",
        before.status
    );
    ensure!(
        crate::handover::can_resume(&before),
        "retained run {run_id} is not eligible for resume"
    );
    ensure!(!before.parked, "retained run {run_id} is parked");
    ensure!(
        before.active.is_empty(),
        "retained run {run_id} still has active seats"
    );
    ensure!(
        before.released_to.is_none()
            && before.retired_to.is_none()
            && before.pr_taken_over_by.is_none(),
        "retained run {run_id} ownership was released or superseded"
    );
    ensure!(
        before.config.verify.build_cache == BuildCache::Shared,
        "retained run {run_id} is not using shared build cache"
    );
    let block = before
        .resource_block
        .as_ref()
        .context("retained run has no resource_block checkpoint")?;
    ensure!(
        block.kind == "shared build cache"
            && matches!(block.cause, ResourceBlockCause::Timeout { .. }),
        "retained run {run_id} did not stop on a shared build cache timeout checkpoint"
    );

    // 6. Validate saved config compatibility with isolated mode.
    match build_target::isolation_compatibility(&before.config) {
        IsolationCompatibility::Supported => {}
        IsolationCompatibility::NoSharedCache => {
            bail!("saved run config has no shared build cache");
        }
        IsolationCompatibility::Unsupported { reason } => {
            bail!("saved run config is incompatible with isolated builds: {reason}");
        }
    }

    // 7. Non-blocking exclusive output leases & HEAD verification on every
    //    existing candidate worktree.
    let mut _worktree_leases = Vec::new();
    for cand in &before.candidates {
        if cand.worktree.as_os_str().is_empty() {
            continue;
        }
        if !cand.worktree.exists() {
            if cand.failed.is_none() {
                bail!(
                    "retained run candidate {} worktree is missing: {}",
                    cand.label,
                    cand.worktree.display()
                );
            }
            continue;
        }
        let lease = OutputLease::take(&cand.worktree, true).with_context(|| {
            format!(
                "candidate {} worktree output lease is busy or unavailable",
                cand.label
            )
        })?;
        verify_worktree_head(&before.repo, &cand.worktree, &cand.branch)?;
        _worktree_leases.push(lease);
    }

    // 8. Revalidate disk headroom, active writer reservations, pool capacity,
    //    and live OutputLease admission under the saved config.
    let mut isolated_cfg = before.config.clone();
    isolated_cfg.verify.build_cache = BuildCache::Isolated;
    let disk_gate_reason = crate::daemon::disk_gate_with_probe(
        &before.repo,
        &isolated_cfg,
        || home.to_owned(),
        free_bytes,
    );
    let mut affected_paths = vec![
        before.repo.clone(),
        before.worktree_root(),
        home.to_path_buf(),
        build_target::root(home),
    ];
    affected_paths.extend(
        before
            .candidates
            .iter()
            .map(|c| c.worktree.clone())
            .filter(|p| !p.as_os_str().is_empty()),
    );
    let volumes = match OutputLease::probe_volume_admission(home, &affected_paths, free_bytes) {
        Ok(volumes) => VolumeProbeResult::Measured { volumes },
        Err(error) => VolumeProbeResult::Unknown {
            detail: format!("{error:#}"),
        },
    };
    let disk_ev = DiskAdmissionEvidence {
        min_free_bytes: isolated_cfg.disk.min_free_bytes,
        reclaim_free_bytes: isolated_cfg.disk.reclaim_threshold(),
        next_writer_reserve_bytes: OutputLease::WRITER_RESERVATION_BYTES,
        disk_gate_reason,
        volumes,
        isolated_pool: measure_pool(home, isolated_cfg.disk.cache_limit_bytes),
    };
    if let Some((_, detail)) = check_disk_and_pool(&disk_ev) {
        bail!("disk/pool admission refused retained-run migration: {detail}");
    }
    // Verify live OutputLease admission succeeds (reservation immediately dropped).
    let _admit_probe = OutputLease::admit_with(
        home,
        &affected_paths,
        isolated_cfg.disk.min_free_bytes,
        free_bytes,
    )
    .context("OutputLease isolated admission refused retained-run migration")?;
    drop(_admit_probe);

    // 9. Mutate ONLY build-cache mode, migration audit, and one audit event,
    //    then prove all other saved state is identical before saving.
    let mut after = before.clone();
    after.config.verify.build_cache = BuildCache::Isolated;
    after.build_cache_migration = Some(BuildCacheMigration {
        from: BuildCache::Shared,
        to: BuildCache::Isolated,
        source: SOURCE_CONDUCTOR.to_owned(),
        fingerprint: fingerprint.to_owned(),
        migrated_at: now,
        checkpoint_at: block.at,
        checkpoint_node: block.node.clone(),
        reason: reason.clone(),
    });
    after.event(
        "build-cache",
        format!(
            "migrated idle shared-cache checkpoint ({}) from shared to isolated by {} [{}]",
            block.node, SOURCE_CONDUCTOR, fingerprint
        ),
    );

    verify_retained_run_invariants(&before, &after)?;
    after
        .save_under_at(home, now)
        .context("save migrated retained run")?;

    commit_task_migration(home, queue, task, run_id, fingerprint, reason, now)?;
    Ok(ApplyOutcome::MigratedRetainedRun {
        run: run_id.to_owned(),
        fingerprint: fingerprint.to_owned(),
        already_saved_on_run: false,
    })
}

fn verify_worktree_head(repo: &Path, worktree: &Path, branch: &str) -> Result<()> {
    let rev = |dir: &Path, spec: &str| -> Result<String> {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "--verify", "--end-of-options", spec])
            .current_dir(dir)
            .quiet()
            .output()
            .with_context(|| format!("git rev-parse {spec} in {}", dir.display()))?;
        ensure!(
            out.status.success(),
            "git rev-parse {spec} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let sha = String::from_utf8(out.stdout)?.trim().to_owned();
        ensure!(
            !sha.is_empty() && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid commit sha for {spec}"
        );
        Ok(sha)
    };
    let wt_head = rev(worktree, "HEAD")?;
    if !branch.is_empty() {
        let branch_ref = format!("refs/heads/{branch}");
        let branch_head = rev(repo, &branch_ref)?;
        ensure!(
            wt_head == branch_head,
            "worktree HEAD ({wt_head}) diverged from recorded candidate branch {branch} ({branch_head})"
        );
    }
    Ok(())
}

/// Prove that a retained-run migration changed ONLY `config.verify.build_cache`,
/// `build_cache_migration`, `updated_at`, and appended exactly one `"build-cache"`
/// audit event, leaving run id, winner, candidates, verification provenance,
/// budgets, passes, HEADs, and approvals byte-for-byte identical.
pub fn verify_retained_run_invariants(before: &RunState, after: &RunState) -> Result<()> {
    ensure!(before.id == after.id, "run id changed");
    ensure!(
        before.config.verify.build_cache == BuildCache::Shared
            && after.config.verify.build_cache == BuildCache::Isolated,
        "migration must transition build_cache from shared to isolated"
    );
    ensure!(
        after.build_cache_migration.is_some(),
        "migration audit record missing"
    );
    ensure!(
        after.events.len() == before.events.len() + 1
            && after.events[..before.events.len()] == before.events[..]
            && after.events.last().is_some_and(|e| e.node == "build-cache"),
        "events must only append one build-cache migration record"
    );

    let mut before_val = serde_json::to_value(before).context("serialize pre-migration run")?;
    let mut after_val = serde_json::to_value(after).context("serialize post-migration run")?;
    for val in [&mut before_val, &mut after_val] {
        if let Some(obj) = val.as_object_mut() {
            obj.remove("build_cache_migration");
            obj.remove("events");
            obj.remove("updated_at");
            if let Some(verify) = obj
                .get_mut("config")
                .and_then(|c| c.get_mut("verify"))
                .and_then(|v| v.as_object_mut())
            {
                verify.remove("build_cache");
            }
        }
    }
    ensure!(
        before_val == after_val,
        "retained-run migration altered state outside build_cache and migration audit"
    );
    Ok(())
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
    let worktree_root = isolated_cfg
        .graph
        .worktree_root
        .clone()
        .unwrap_or_else(crate::run::default_worktree_root);
    let isolated_paths = vec![
        repo.to_path_buf(),
        worktree_root.clone(),
        home.to_path_buf(),
        build_target::root(home),
    ];

    let isolated_failure: Option<(RefusalReason, String)> =
        match build_target::isolation_compatibility(isolated_cfg) {
            IsolationCompatibility::Supported => {
                let disk_gate_reason = crate::daemon::disk_gate_with_probe(
                    repo,
                    isolated_cfg,
                    || home.to_owned(),
                    &free_bytes,
                );
                let volumes =
                    match OutputLease::probe_volume_admission(home, &isolated_paths, &free_bytes) {
                        Ok(volumes) => VolumeProbeResult::Measured { volumes },
                        Err(error) => VolumeProbeResult::Unknown {
                            detail: format!("{error:#}"),
                        },
                    };
                let disk_ev = DiskAdmissionEvidence {
                    min_free_bytes: isolated_cfg.disk.min_free_bytes,
                    reclaim_free_bytes: isolated_cfg.disk.reclaim_threshold(),
                    next_writer_reserve_bytes: OutputLease::WRITER_RESERVATION_BYTES,
                    disk_gate_reason,
                    volumes,
                    isolated_pool: measure_pool(home, isolated_cfg.disk.cache_limit_bytes),
                };
                if let Some(fail) = check_disk_and_pool(&disk_ev) {
                    Some(fail)
                } else {
                    match OutputLease::admit_with(
                        home,
                        &isolated_paths,
                        isolated_cfg.disk.min_free_bytes,
                        &free_bytes,
                    ) {
                        Ok(_probe) => None,
                        Err(error) => Some((
                            RefusalReason::DiskPressure,
                            format!("isolated OutputLease admission failed at dispatch: {error:#}"),
                        )),
                    }
                }
            }
            IsolationCompatibility::NoSharedCache => Some((
                RefusalReason::UnsupportedCommands,
                "repository no longer configures a shared build cache".to_owned(),
            )),
            IsolationCompatibility::Unsupported { reason } => Some((
                RefusalReason::UnsupportedCommands,
                format!("commands/setup no longer compatible with isolated mode: {reason}"),
            )),
        };

    let Some((reason, detail)) = isolated_failure else {
        return DispatchRevalidation::AdmitIsolated;
    };

    // Check whether ordinary shared admission can safely proceed.
    let mut shared_cfg = isolated_cfg.clone();
    shared_cfg.verify.build_cache = BuildCache::Shared;
    let shared_gate_ok =
        crate::daemon::disk_gate_with_probe(repo, &shared_cfg, || home.to_owned(), &free_bytes)
            .is_none();
    let shared_lease_safe = shared_cfg.verify.cache_dir().is_none_or(|dir| {
        !matches!(
            inspect_lease(home, &dir),
            LeaseInspection::Unknown { .. } | LeaseInspection::UnnamedOutputs { .. }
        )
    });
    let mut shared_paths = vec![repo.to_path_buf(), worktree_root];
    if let Some(cache_dir) = shared_cfg.verify.cache_dir() {
        shared_paths.push(cache_dir);
    }
    let shared_output_ok = OutputLease::admit_with(
        home,
        &shared_paths,
        shared_cfg.disk.min_free_bytes,
        &free_bytes,
    )
    .is_ok();

    let fp = task
        .conductor_build_cache
        .as_ref()
        .map(|c| c.fingerprint.clone())
        .unwrap_or_else(|| format!("dispatch-fallback:{}", reason.as_str()));

    if shared_gate_ok && shared_lease_safe && shared_output_ok {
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

/// Raise a single deduplicated informational notice when Conductor applies
/// automatic build-cache isolation.
pub fn raise_isolated_notice(
    home: &Path,
    task: &Task,
    migrated_run: Option<&str>,
    fingerprint: &str,
    summary: &str,
) {
    let message = match migrated_run {
        Some(run) => format!(
            "Conductor migrated idle shared-cache checkpoint on run {run} for task {} to isolated build cache ({summary}). Run identity, winner, verification provenance, budgets, HEAD and approvals were preserved.",
            task.short()
        ),
        None => format!(
            "Conductor selected isolated build cache for future runs of task {} ({summary}). Explicit task overrides and urgent/immediate policy still take precedence.",
            task.short()
        ),
    };
    let target_tag = match migrated_run {
        Some(run) => format!("retained:{run}"),
        None => "new-runs".to_owned(),
    };
    let mut notice = Notice::info(&format!("{ISOLATION_NOTICE_PREFIX}{}", task.id), message)
        .link(Link::Task {
            id: task.id.clone(),
        })
        .about([task.id.clone()])
        .cause(format!("isolated:{target_tag}:{fingerprint}"));
    if let Some(run) = migrated_run {
        notice = notice.for_run(Some(run.to_owned()));
    }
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
