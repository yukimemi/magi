use super::*;
use crate::queue::Source;
use crate::run::{ResourceBlock, ResourceWait};

const GIB: u64 = OutputLease::WRITER_RESERVATION_BYTES;

fn at(secs: i64) -> Timestamp {
    Timestamp::from_second(secs).unwrap()
}

fn named(_: &Path, _: &Path) -> LeaseInspection {
    LeaseInspection::Active {
        owner: cache::Owner::here("holder", "verify", "e2e", Path::new("."), "commit"),
        acquired_at: at(100),
        outputs_held: true,
    }
}

fn plenty(_: &Path) -> Result<u64> {
    Ok(16 * GIB)
}

fn empty_pool(_: &Path, limit_bytes: u64) -> IsolatedPoolCapacity {
    IsolatedPoolCapacity::Measured {
        used_bytes: 0,
        largest_generation_bytes: 0,
        limit_bytes,
        generations: 0,
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    cfg: Config,
    queue: Queue,
    candidate: Task,
    waiter: Task,
    stopped: RunState,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let shared = home.join("shared target");
        std::fs::create_dir(&shared).unwrap();
        let mut cfg = Config::default();
        cfg.verify.shell = Some(vec!["sh".into(), "-c".into()]);
        cfg.verify.e2e = vec![format!(
            "CARGO_TARGET_DIR='{}' cargo test",
            shared.display()
        )];
        cfg.graph.worktree_root = Some(home.join("checkouts"));
        cfg.graph.timeout_resource_wait = 600;
        cfg.disk.min_free_bytes = GIB;
        cfg.disk.reclaim_free_bytes = Some(2 * GIB);
        cfg.disk.cache_limit_bytes = 4 * GIB;
        let queue = Queue::at(home.join("queue"));
        let task = |name: &str| Task::new(name.into(), name.into(), home.to_owned(), Source::Human);
        let mut candidate = task("new task");
        queue.put(&mut candidate).unwrap();
        let mut waiter = task("stopped waiting for shared outputs");
        let mut stopped = RunState::new(
            home.to_owned(),
            "main".into(),
            "base".into(),
            "work".into(),
            cfg.clone(),
        );
        stopped.config.graph.timeout_resource_wait = 60;
        stopped.status = RunStatus::Blocked;
        stopped.driver_exited = true;
        // The timeout detail is the format persisted by graph::acquire_cache_lease,
        // not an arbitrary event which happens to contain a holder id.
        let LeaseInspection::Active { owner, .. } = named(home, &shared) else {
            unreachable!()
        };
        stopped.resource_block = Some(ResourceBlock {
            kind: "shared build cache".into(),
            node: "gate".into(),
            cause: ResourceBlockCause::Timeout {
                waited_secs: 60,
                limit_secs: 60,
            },
            detail: format!(
                "{0}: timed out after 59s waiting for the build cache at {0} ({1})",
                shared.display(),
                cache::Busy::Active(owner).describe()
            ),
            at: at(180),
        });
        stopped.save_under(home).unwrap();
        waiter.runs.push(stopped.id.clone());
        waiter.hold_machine(Some(format!("{}shared build cache", cache::RESOURCE_HOLD)));
        queue.put(&mut waiter).unwrap();
        Self {
            dir,
            cfg,
            queue,
            candidate,
            waiter,
            stopped,
        }
    }

    fn evidence(
        &self,
        task: &Task,
        lease: impl Fn(&Path, &Path) -> LeaseInspection,
    ) -> CacheIsolationEvidence {
        let home = self.dir.path();
        let waits = CacheWaits::collect(home, &self.queue.list(), at(800));
        collect_evidence_with(
            home,
            home,
            &self.cfg,
            task,
            &waits,
            false,
            at(800),
            lease,
            plenty,
            empty_pool,
        )
    }

    fn decision(&self) -> CacheIsolationDecision {
        let outcome = evaluate(&self.evidence(&self.candidate, named));
        let Evaluation::Isolate { fingerprint, .. } = outcome else {
            panic!("{outcome:?}")
        };
        CacheIsolationDecision::IsolateNewRuns { fingerprint }
    }

    fn apply(
        &self,
        task: &mut Task,
        decision: &CacheIsolationDecision,
        inspect: impl Fn(&Path, &Path) -> LeaseInspection,
    ) -> ApplyOutcome {
        let home = self.dir.path();
        let _claim = self.queue.claim(&task.id).unwrap();
        apply_decision_with(
            home,
            home,
            &self.cfg,
            &self.queue,
            task,
            decision,
            Some("avoid another timeout".into()),
            at(800),
            inspect,
            plenty,
            empty_pool,
        )
        .unwrap()
    }
}

fn refusal_is(ev: &CacheIsolationEvidence, expected: RefusalReason) {
    assert!(
        matches!(evaluate(ev), Evaluation::Refuse { reason, actionable: true, .. } if reason == expected),
        "expected {expected:?}, got {:?}",
        evaluate(ev)
    );
}

#[test]
fn only_a_wait_on_this_lease_can_prove_sustained_contention() {
    let mut f = Fixture::new();
    let home = f.dir.path();
    // A typed timeout below *this task's* half-time threshold still qualifies.
    assert!(matches!(
        evaluate(&f.evidence(&f.candidate, named)),
        Evaluation::Isolate { .. }
    ));
    let replaced = |h: &Path, d: &Path| {
        let mut lease = named(h, d);
        if let LeaseInspection::Active { acquired_at, .. } = &mut lease {
            *acquired_at = at(179);
        }
        lease
    };
    let waiting = |ev: CacheIsolationEvidence| {
        matches!(
            evaluate(&ev),
            Evaluation::Wait {
                reason: WaitReason::ContentionNotSustained,
                ..
            }
        )
    };
    assert!(
        waiting(f.evidence(&f.candidate, replaced)),
        "same pid, node and seat cannot transfer an old wait to a new lease"
    );
    let b = f.stopped.resource_block.as_mut().unwrap();
    b.detail = b.detail.replace("run holder ", "run other ");
    f.stopped.save_under(home).unwrap();
    assert!(waiting(f.evidence(&f.candidate, named)));
    f.stopped.resource_block = None;
    let shared = f.cfg.verify.cache_dir().unwrap();
    f.stopped.resource_wait = Some(ResourceWait {
        kind: "shared build cache".into(),
        node: "gate".into(),
        holder: format!(
            "{}: {}",
            shared.display(),
            cache::named_holder_description("holder", "verify", "e2e", std::process::id())
        ),
        since: at(110),
        limit_secs: 900,
    });
    f.stopped.save_under(home).unwrap();
    assert!(
        waiting(f.evidence(&f.candidate, named)),
        "a dead driver's stale wait record is not a live wait"
    );
    let mut ev = f.evidence(&f.candidate, named);
    let mut current = CacheWaits::default();
    current.0.insert(
        shared.clone(),
        vec![ObservedCacheWait {
            run_id: "waiter".into(),
            node: "gate".into(),
            kind: "shared build cache".into(),
            holder: cache::named_holder_description("holder", "verify", "e2e", std::process::id()),
            waited_secs: 299,
            limit_secs: 600,
            timed_out: false,
            observed_at: at(120),
            matches_current_lease: false,
        }],
    );
    ev.waits = current.for_lease(Some(&shared), &ev.lease);
    assert!(matches!(
        evaluate(&ev),
        Evaluation::Wait {
            reason: WaitReason::ContentionNotSustained,
            ..
        }
    ));
    ev.waits[0].waited_secs = 300;
    // Crossing the duration threshold permits probing; it does not itself admit.
    refusal_is(&ev, RefusalReason::UnknownDiskSpace);
}

#[test]
fn reservation_and_pool_estimates_must_fit_on_every_volume() {
    let f = Fixture::new();
    let mut ev = f.evidence(&f.candidate, named);
    let volume = |id: &str, free| VolumeAdmissionProbe {
        volume_id: id.into(),
        paths: vec![id.into()],
        free_bytes: free,
        active_writers: 1,
        active_reserved_bytes: GIB,
        slot_available: true,
    };
    let disk = ev.disk.as_mut().unwrap();
    disk.volumes = VolumeProbeResult::Measured {
        volumes: vec![volume("source", 9 * GIB), volume("output", 4 * GIB - 1)],
    };
    refusal_is(&ev, RefusalReason::DiskPressure);
    let disk = ev.disk.as_mut().unwrap();
    if let VolumeProbeResult::Measured { volumes } = &mut disk.volumes {
        volumes[1].free_bytes += 1;
    }
    let Evaluation::Isolate { fingerprint, .. } = evaluate(&ev) else {
        panic!("threshold equality is sufficient")
    };
    if let VolumeProbeResult::Measured { volumes } = &mut ev.disk.as_mut().unwrap().volumes {
        volumes[1].free_bytes += 1;
    }
    assert!(
        matches!(evaluate(&ev), Evaluation::Isolate { fingerprint: fp, .. } if fp == fingerprint)
    );
    if let VolumeProbeResult::Measured { volumes } = &mut ev.disk.as_mut().unwrap().volumes {
        volumes[1].slot_available = false;
    }
    refusal_is(&ev, RefusalReason::DiskAdmissionUnavailable);
    ev.disk.as_mut().unwrap().volumes = VolumeProbeResult::Unknown {
        detail: "measurement failed".into(),
    };
    refusal_is(&ev, RefusalReason::UnknownDiskSpace);
    let disk = ev.disk.as_mut().unwrap();
    disk.volumes = VolumeProbeResult::Measured {
        volumes: vec![volume("output", 4 * GIB)],
    };
    disk.isolated_pool = IsolatedPoolCapacity::Measured {
        used_bytes: GIB + 1,
        largest_generation_bytes: GIB + 1,
        limit_bytes: 2 * GIB,
        generations: 1,
    };
    refusal_is(&ev, RefusalReason::PoolCapacityExhausted);
    ev.disk.as_mut().unwrap().isolated_pool = IsolatedPoolCapacity::Unknown {
        detail: "inaccessible generation".into(),
    };
    refusal_is(&ev, RefusalReason::UnknownPoolCapacity);
}

#[test]
fn pool_admission_estimates_the_next_target_from_the_largest_generation() {
    let f = Fixture::new();
    let mut ev = f.evidence(&f.candidate, named);
    for (limit_bytes, admitted) in [(5 * GIB - 1, false), (5 * GIB, true), (0, true)] {
        ev.disk.as_mut().unwrap().isolated_pool = IsolatedPoolCapacity::Measured {
            used_bytes: 3 * GIB,
            largest_generation_bytes: 2 * GIB,
            limit_bytes,
            generations: 2,
        };
        if admitted {
            assert!(matches!(evaluate(&ev), Evaluation::Isolate { .. }));
        } else {
            refusal_is(&ev, RefusalReason::PoolCapacityExhausted);
        }
    }
}

#[test]
fn untrusted_ownership_and_incompatible_commands_never_admit() {
    let mut f = Fixture::new();
    refusal_is(
        &f.evidence(&f.candidate, |_, _| LeaseInspection::Unknown {
            detail: "corrupt lease".into(),
        }),
        RefusalReason::UnknownCacheOwnership,
    );
    refusal_is(
        &f.evidence(&f.candidate, |_, _| LeaseInspection::UnnamedOutputs {
            last_owner: None,
        }),
        RefusalReason::UnnamedOutputOwnership,
    );
    f.cfg.verify.gate = vec!["cargo test | tee result".into()];
    refusal_is(
        &f.evidence(&f.candidate, named),
        RefusalReason::UnsupportedCommands,
    );
    f.cfg.verify.gate.clear();
    f.cfg.worktree.setup.push(crate::config::SetupStep {
        run: Some("cargo test >output".into()),
        ..Default::default()
    });
    refusal_is(
        &f.evidence(&f.candidate, named),
        RefusalReason::UnsupportedCommands,
    );
}

#[test]
fn owner_choices_holds_and_active_work_survive_a_stale_decision() {
    let f = Fixture::new();
    let decision = f.decision();
    let mut task = f.queue.get(&f.candidate.id).unwrap();
    for mode in [BuildCache::Shared, BuildCache::Isolated] {
        task.change_build_cache(Some(mode)).unwrap();
        f.queue.put(&mut task).unwrap();
        assert!(matches!(
            f.apply(&mut task, &decision, named),
            ApplyOutcome::NoOp { .. }
        ));
        assert_eq!(
            f.queue
                .get(&task.id)
                .unwrap()
                .overrides
                .as_ref()
                .unwrap()
                .build_cache,
            Some(mode)
        );
    }
    task.change_build_cache(None).unwrap();
    task.hold_manual(Some("owner investigating".into()));
    f.queue.put(&mut task).unwrap();
    assert!(matches!(
        f.apply(&mut task, &decision, named),
        ApplyOutcome::NoOp { .. }
    ));
    assert!(f.queue.get(&task.id).unwrap().operator_held());
    let mut ev = f.evidence(&f.candidate, named);
    ev.active_run = true;
    assert!(matches!(
        evaluate(&ev),
        Evaluation::Wait {
            reason: WaitReason::ActiveRun,
            ..
        }
    ));
    ev.active_run = false;
    ev.task_status = TaskStatus::Running;
    assert!(matches!(
        evaluate(&ev),
        Evaluation::Wait {
            reason: WaitReason::ActiveRun,
            ..
        }
    ));
}

#[test]
fn concurrent_owner_edit_is_not_clobbered_during_admission() {
    let f = Fixture::new();
    let decision = f.decision();
    let mut snapshot = f.queue.get(&f.candidate.id).unwrap();
    let outcome = f.apply(&mut snapshot, &decision, |h, d| {
        let mut stored = f.queue.get(&f.candidate.id).unwrap();
        stored.hold_manual(Some("new owner hold".into()));
        f.queue.put(&mut stored).unwrap();
        named(h, d)
    });
    assert!(matches!(outcome, ApplyOutcome::NoOp { .. }));
    let stored = f.queue.get(&snapshot.id).unwrap();
    assert!(stored.operator_held());
    assert!(stored.conductor_build_cache.is_none());
}

#[test]
fn repeated_authorization_writes_one_audited_choice_and_notice() {
    let f = Fixture::new();
    let decision = f.decision();
    let mut task = f.queue.get(&f.candidate.id).unwrap();
    let stale = CacheIsolationDecision::IsolateNewRuns {
        fingerprint: "unrelated authorization".into(),
    };
    assert!(matches!(
        f.apply(&mut task, &stale, named),
        ApplyOutcome::NoOp { .. }
    ));
    assert!(task.conductor_build_cache.is_none());
    assert!(matches!(
        f.apply(&mut task, &decision, named),
        ApplyOutcome::IsolatedNewRuns { .. }
    ));
    let stored = f.queue.get(&task.id).unwrap();
    let choice = stored.conductor_build_cache.as_ref().unwrap();
    assert_eq!(choice.mode, BuildCache::Isolated);
    assert_eq!(choice.source, SOURCE_CONDUCTOR);
    assert_eq!(choice.fingerprint, decision.fingerprint());
    assert_eq!(choice.decided_at, at(800));
    assert!(choice.reason.as_deref().unwrap().contains("holder"));
    assert!(matches!(
        f.apply(&mut task, &decision, named),
        ApplyOutcome::NoOp { .. }
    ));
    assert_eq!(
        serde_json::to_value(f.queue.get(&task.id).unwrap()).unwrap(),
        serde_json::to_value(stored).unwrap()
    );
    let notices: Vec<_> = Notices::at(f.dir.path().join("notifications"))
        .list()
        .into_iter()
        .filter(|n| n.key.starts_with(ISOLATION_NOTICE_PREFIX))
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].count, 1);
}

#[test]
fn retained_timeout_is_evidence_for_new_tasks_not_authority_to_rewrite_it() {
    let f = Fixture::new();
    let mut task = f.queue.get(&f.waiter.id).unwrap();
    let record = f
        .dir
        .path()
        .join("runs")
        .join(&f.stopped.id)
        .join("run.json");
    let before = std::fs::read(&record).unwrap();
    let task_before = serde_json::to_value(&task).unwrap();
    let decision = f.decision();
    let notices = Notices::at(f.dir.path().join("notifications"));
    assert!(matches!(
        f.apply(&mut task, &decision, named),
        ApplyOutcome::Refused {
            reason: RefusalReason::RetainedRunUnsafeToMigrate,
            ..
        }
    ));
    let notice = notices
        .list()
        .into_iter()
        .find(|n| n.key.starts_with(REFUSAL_NOTICE_PREFIX))
        .unwrap();
    notices.dismiss(&notice.id).unwrap();
    assert!(matches!(
        f.apply(&mut task, &decision, named),
        ApplyOutcome::Refused { .. }
    ));
    let repeated = notices.get(&notice.id).unwrap();
    assert_eq!(repeated.generation, notice.generation);
    assert!(repeated.dismissed_at.is_some());
    assert_eq!(std::fs::read(record).unwrap(), before);
    assert_eq!(
        serde_json::to_value(f.queue.get(&task.id).unwrap()).unwrap(),
        task_before
    );
    assert!(
        serde_json::from_str::<CacheIsolationDecision>(
            r#"{"action":"isolate_retained_run","run":"old","fingerprint":"forged"}"#
        )
        .is_err()
    );
}

#[test]
fn dispatch_requires_the_same_contention_and_checks_shared_fallback_separately() {
    let f = Fixture::new();
    let decision = f.decision();
    let mut task = f.queue.get(&f.candidate.id).unwrap();
    f.apply(&mut task, &decision, named);
    let mut cfg = f.cfg.clone();
    cfg.verify.build_cache = BuildCache::Isolated;
    let home = f.dir.path();
    let dispatch = |inspect: fn(&Path, &Path) -> LeaseInspection,
                    space: fn(&Path) -> Result<u64>,
                    cfg: &Config| {
        revalidate_for_dispatch_with(home, home, cfg, &task, at(801), inspect, space, empty_pool)
    };
    assert!(matches!(
        dispatch(named, plenty, &cfg),
        DispatchRevalidation::AdmitIsolated
    ));
    let DispatchRevalidation::FallbackToShared { fallback, .. } =
        dispatch(|_, _| LeaseInspection::Free, plenty, &cfg)
    else {
        panic!("free shared cache should admit")
    };
    assert!(fallback.fell_back_to_shared);
    assert_eq!(fallback.reason, RefusalReason::ContentionChanged);
    let mut ev = f.evidence(&f.candidate, named);
    let mut prior = task.conductor_build_cache.clone().unwrap();
    prior.fallback = Some(fallback);
    ev.conductor_choice = Some(prior);
    assert!(matches!(
        evaluate(&ev),
        Evaluation::Refuse {
            reason: RefusalReason::DispatchFallbackRecorded,
            actionable: false,
            ..
        }
    ));
    assert!(
        matches!(dispatch(|_, _| LeaseInspection::UnnamedOutputs { last_owner: None }, plenty, &cfg), DispatchRevalidation::HoldForWait { fallback, .. } if !fallback.fell_back_to_shared && fallback.reason == RefusalReason::UnnamedOutputOwnership)
    );
    cfg.disk.min_free_bytes = 0;
    assert!(matches!(
        dispatch(
            |_, _| LeaseInspection::Free,
            |_| anyhow::bail!("unmeasurable volume"),
            &cfg
        ),
        DispatchRevalidation::HoldForWait { .. }
    ));
    cfg.disk.cache_limit_bytes = GIB - 1;
    let DispatchRevalidation::HoldForWait { fallback, .. } = dispatch(named, plenty, &cfg) else {
        panic!("exhausted pool must hold while shared is busy");
    };
    assert_eq!(fallback.reason, RefusalReason::PoolCapacityExhausted);
    assert!(!fallback.fell_back_to_shared);
    task.hold_machine(Some("Build cache admission is waiting".into()));
    task.conductor_build_cache.as_mut().unwrap().fallback = Some(fallback);
    f.queue.put(&mut task).unwrap();
    let mut ev = f.evidence(&task, named);
    ev.disk.as_mut().unwrap().isolated_pool = empty_pool(home, GIB - 1);
    refusal_is(&ev, RefusalReason::PoolCapacityExhausted);
    ev.disk.as_mut().unwrap().isolated_pool = empty_pool(home, 4 * GIB);
    assert!(
        matches!(evaluate(&ev), Evaluation::Isolate { ref fingerprint, .. } if fingerprint == decision.fingerprint())
    );
    assert!(matches!(
        f.apply(&mut task, &decision, named),
        ApplyOutcome::IsolatedNewRuns { .. }
    ));
    assert!(matches!(
        f.apply(&mut task, &decision, named),
        ApplyOutcome::NoOp { .. }
    ));
}
