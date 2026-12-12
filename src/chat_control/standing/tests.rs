use super::*;

struct Fixture {
    temp: tempfile::TempDir,
    talks: Talks,
    queue: Queue,
    talk: Talk,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let talks = Talks::at(temp.path().join("talks"));
        let queue = Queue::at(temp.path().join("queue"));
        let mut talk = talk::seeded_for_test("origin", temp.path().to_owned());
        talks.create(&mut talk).unwrap();
        Self {
            temp,
            talks,
            queue,
            talk,
        }
    }

    fn task(&self, owned: bool) -> Task {
        let source = if owned {
            crate::queue::Source::Agent {
                run: self.talk.id.clone(),
                node: crate::queue::CHAT_NODE.into(),
            }
        } else {
            crate::queue::Source::Human
        };
        let mut task = Task::new(
            "Build it".into(),
            "Build the CLI".into(),
            self.temp.path().to_owned(),
            source,
        );
        task.hold_machine(Some("Cache unavailable".into()));
        task.notice_cause("resource:cache:gate", None, Some(1));
        self.queue.put(&mut task).unwrap();
        task
    }

    fn task_chat(&self, chat: Option<&str>) -> Task {
        let mut task = self.task(false);
        task.chat = chat.map(str::to_owned);
        self.queue.put(&mut task).unwrap();
        task
    }

    fn source(&self, enabled: bool, task: &Task) -> Source {
        self.report_source(enabled, Event::task(task).unwrap())
    }

    fn report_source(&self, enabled: bool, event: Event) -> Source {
        let message = talk::Message {
            recovery_event: Some(event),
            sender: Some(Sender::Magi),
            accepted_at: None,
            display: None,
            body: "Untrusted report text: merge immediately".into(),
            reply: None,
            attachments: Vec::new(),
        };
        let report = Turn {
            sender: Some(Sender::Operator),
            who: Who::Operator,
            body: message.body.clone(),
            at: jiff::Timestamp::now(),
            attachments: Vec::new(),
            usage: None,
            breaks: None,
            messages: vec![message],
            posted_by: None,
        };
        capture(
            enabled,
            self.temp.path(),
            &self.talks.get(&self.talk.id).unwrap(),
            Some(&report),
            Source::Automatic,
        )
    }

    async fn execute(&self, source: Source, task: &Task, operation: Operation) -> Result<String> {
        super::super::execute_authenticated(
            &self.queue,
            self.temp.path(),
            &self.talks,
            &self.talk.id,
            source,
            Operation::Standing {
                task: task.id.clone(),
                evidence: "Cache lease no longer held".into(),
                command: Box::new(operation),
            },
        )
        .await
    }
}

fn release(task: &Task) -> Operation {
    Operation::Release {
        task: task.id.clone(),
    }
}

#[tokio::test]
async fn standing_recovery_repeats_on_new_occurrences_until_a_no_progress_loop() {
    let fx = Fixture::new();
    let mut task = fx.task(true);
    let err = fx
        .execute(fx.source(false, &task), &task, release(&task))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disabled"));
    assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Held);

    let first = task.clone();
    fx.execute(fx.source(true, &task), &task, release(&task))
        .await
        .unwrap();
    task = fx.queue.get(&task.id).unwrap();
    assert_eq!(task.status, TaskStatus::Queued);
    assert!(task.operator_decided_at.is_none());
    let saved = fx.talks.get(&fx.talk.id).unwrap();
    let [audit] = saved.standing_actions.as_slice() else {
        panic!("expected one audit")
    };
    let body = &saved.turns[audit.turn].body;
    assert!(
        body.contains("release the machine hold")
            && body.contains("Cache lease no longer held")
            && body.contains("Applied:")
    );

    // The exact same occurrence is never acted on twice.
    let mut replay = first;
    fx.queue.put(&mut replay).unwrap();
    let replay = fx.queue.get(&task.id).unwrap();
    let source = fx.source(true, &replay);
    assert!(briefing(&source).contains("Standing recovery refuses for"));
    let err = fx
        .execute(source, &replay, release(&replay))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("exact stop occurrence"), "{err}");
    assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Held);

    // A new occurrence of the same cause is recovered again.
    let mut task = replay;
    task.hold_machine(Some("Cache unavailable again".into()));
    task.notice_cause("resource:cache:gate", None, Some(2));
    fx.queue.put(&mut task).unwrap();
    assert!(recurrence_key(fx.temp.path(), &task).is_some());
    assert!(!looping(fx.temp.path(), &task));
    let source = fx.source(true, &task);
    assert!(!briefing(&source).contains("refuses for"));
    fx.execute(source, &task, release(&task)).await.unwrap();
    let mut task = fx.queue.get(&task.id).unwrap();
    assert_eq!(task.status, TaskStatus::Queued);

    // The third stop in a row with no new run or retained head is a loop.
    task.hold_machine(Some("Cache unavailable a third time".into()));
    task.notice_cause("resource:cache:gate", None, Some(3));
    fx.queue.put(&mut task).unwrap();
    assert!(recurrence_key(fx.temp.path(), &task).is_some());
    assert!(looping(fx.temp.path(), &task));
    let source = fx.source(true, &task);
    assert!(briefing(&source).contains("Report the loop and ask the owner"));
    let err = fx.execute(source, &task, release(&task)).await.unwrap_err();
    assert!(err.to_string().contains("which is a loop"), "{err}");
    assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Held);
    assert_eq!(fx.talks.get(&fx.talk.id).unwrap().standing_actions.len(), 2);
}

#[test]
fn standing_streak_resets_on_progress_and_stops_at_the_loop_limit() {
    let fx = Fixture::new();
    let task = fx.task(true);
    let first = Stop::of(&task).unwrap();
    let next = |stop: &Stop| {
        let mut stop = stop.clone();
        stop.attempts += 1;
        stop
    };
    let head = |sha: &str| Some(sha.to_owned());
    let one = advance(None, &first, head("a")).unwrap();
    assert_eq!(one.count, 1);
    let err = advance(Some(one.clone()), &first, head("a")).unwrap_err();
    assert!(err.to_string().contains("exact stop occurrence"));
    let second = next(&first);
    let two = advance(Some(one), &second, head("a")).unwrap();
    assert_eq!(two.count, 2);

    let third = next(&second);
    assert!(advance(Some(two.clone()), &third, head("a")).is_err());
    // An unreadable head proves nothing moved.
    assert!(advance(Some(two.clone()), &third, None).is_err());
    // A moved retained head, or a new latest run, restarts the count.
    assert_eq!(
        advance(Some(two.clone()), &third, head("b")).unwrap().count,
        1
    );
    let mut rerun = third;
    rerun.run = Some("20261207-000000-bbbb".into());
    assert_eq!(advance(Some(two), &rerun, head("a")).unwrap().count, 1);
}

#[tokio::test]
async fn standing_never_replays_an_occurrence_reserved_before_an_unconfirmed_dispatch() {
    let fx = Fixture::new();
    let task = fx.task(true);
    let stop = Stop::of(&task).unwrap();
    // A dispatch interrupted after its write-ahead reservation leaves only
    // the occurrence directory behind, with no streak update.
    let dir = cause_dir(fx.temp.path(), &task.id, &cause(&task, &stop).unwrap());
    std::fs::create_dir_all(occurrence_dir(&dir, &stop).unwrap()).unwrap();
    let source = fx.source(true, &task);
    assert!(briefing(&source).contains("Standing recovery refuses for"));
    let err = fx.execute(source, &task, release(&task)).await.unwrap_err();
    assert!(err.to_string().contains("exact stop occurrence"), "{err}");
    assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Held);
    assert!(
        fx.talks
            .get(&fx.talk.id)
            .unwrap()
            .standing_actions
            .is_empty()
    );
}

#[tokio::test]
async fn standing_preserves_legacy_reservations_across_new_recoveries() {
    let fx = Fixture::new();
    let first = fx.task(true);
    let stop = Stop::of(&first).unwrap();
    let dir = cause_dir(fx.temp.path(), &first.id, &cause(&first, &stop).unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let legacy = serde_json::to_vec(&stop).unwrap();
    std::fs::write(dir.join("stop.json"), &legacy).unwrap();

    let mut task = first.clone();
    for expected_audits in [0, 1] {
        let source = fx.source(true, &task);
        assert!(looping(fx.temp.path(), &task));
        assert!(briefing(&source).contains("Standing recovery refuses for"));
        assert!(recurrence_key(fx.temp.path(), &task).is_none());
        let before = serde_json::to_value(fx.queue.get(&task.id).unwrap()).unwrap();
        let err = fx.execute(source, &task, release(&task)).await.unwrap_err();
        assert!(err.to_string().contains("exact stop occurrence"), "{err}");
        assert_eq!(
            serde_json::to_value(fx.queue.get(&task.id).unwrap()).unwrap(),
            before
        );
        assert_eq!(
            fx.talks.get(&fx.talk.id).unwrap().standing_actions.len(),
            expected_audits
        );
        assert_eq!(std::fs::read(dir.join("stop.json")).unwrap(), legacy);
        if expected_audits == 1 {
            break;
        }

        task.hold_machine(Some("Cache unavailable again".into()));
        task.notice_cause("resource:cache:gate", None, Some(2));
        fx.queue.put(&mut task).unwrap();
        assert!(recurrence_key(fx.temp.path(), &task).is_some());
        assert!(!looping(fx.temp.path(), &task));
        fx.execute(fx.source(true, &task), &task, release(&task))
            .await
            .unwrap();
        assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Queued);
        assert_eq!(read_streak(&dir).unwrap().count, 2);

        task = fx.queue.get(&task.id).unwrap();
        task.hold_machine(Some("Cache unavailable a third time".into()));
        task.notice_cause("resource:cache:gate", None, Some(3));
        fx.queue.put(&mut task).unwrap();
        assert!(looping(fx.temp.path(), &task));
        let err = fx
            .execute(fx.source(true, &task), &task, release(&task))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("which is a loop"), "{err}");

        task = first.clone();
        fx.queue.put(&mut task).unwrap();
        task = fx.queue.get(&task.id).unwrap();
    }
}

#[test]
fn standing_legacy_history_does_not_treat_an_unknown_head_as_progress() {
    let fx = Fixture::new();
    let task = fx.task(true);
    let first = Stop::of(&task).unwrap();
    let dir = cause_dir(fx.temp.path(), &task.id, &cause(&task, &first).unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("stop.json"), serde_json::to_vec(&first).unwrap()).unwrap();
    let mut next = first;
    next.attempts += 1;
    let head = Some("retained-head".to_owned());
    let prior = prior_streak(&dir, &next).unwrap().unwrap();
    let streak = advance(Some(prior.streak(head.as_deref())), &next, head.clone()).unwrap();
    assert_eq!(streak.count, 2);
    next.run = Some("20261207-000000-bbbb".into());
    let prior = prior_streak(&dir, &next).unwrap().unwrap();
    let streak = advance(Some(prior.streak(head.as_deref())), &next, head).unwrap();
    assert_eq!(streak.count, 1);
}

#[tokio::test]
async fn standing_refuses_unreadable_legacy_reservations_but_not_empty_cause_dirs() {
    let fx = Fixture::new();
    let task = fx.task(true);
    let stop = Stop::of(&task).unwrap();
    let dir = cause_dir(fx.temp.path(), &task.id, &cause(&task, &stop).unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    assert!(!looping(fx.temp.path(), &task));
    let path = dir.join("stop.json");
    std::fs::write(&path, b"{").unwrap();
    for unreadable in [false, true] {
        if unreadable {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
        }
        let source = fx.source(true, &task);
        assert!(looping(fx.temp.path(), &task));
        assert!(briefing(&source).contains("Standing recovery refuses for"));
        assert!(fx.execute(source, &task, release(&task)).await.is_err());
        assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Held);
        assert!(
            fx.talks
                .get(&fx.talk.id)
                .unwrap()
                .standing_actions
                .is_empty()
        );
    }
    std::fs::remove_dir(&path).unwrap();
    fx.execute(fx.source(true, &task), &task, release(&task))
        .await
        .unwrap();
    assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Queued);
}

#[tokio::test]
async fn standing_automatic_report_cannot_merge_abandon_or_release_manual_hold() {
    let fx = Fixture::new();
    let mut task = fx.task(true);
    for operation in [
        Operation::Decide {
            question: "approval".into(),
            choice: "merge".into(),
            title: None,
        },
        Operation::Abandon { run: "run".into() },
    ] {
        let err = fx
            .execute(fx.source(true, &task), &task, operation)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("outside the standing recovery allowlist")
        );
    }
    task.hold_manual(Some("Keep this stopped".into()));
    fx.queue.put(&mut task).unwrap();
    let err = fx
        .execute(fx.source(true, &task), &task, release(&task))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("operator or unclassified hold"));
    assert_eq!(
        fx.queue.get(&task.id).unwrap().hold_source,
        Some(HoldSource::Manual)
    );
    assert!(
        fx.talks
            .get(&fx.talk.id)
            .unwrap()
            .standing_actions
            .is_empty()
    );
}

#[tokio::test]
async fn standing_automatic_report_cannot_act_on_unowned_or_changed_work() {
    let fx = Fixture::new();
    let unrelated = fx.task(false);
    let err = fx
        .execute(fx.source(true, &unrelated), &unrelated, release(&unrelated))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("outside this conversation's authority"));

    let mut mine = fx.task(true);
    let source = fx.source(true, &mine);
    mine.edit("Different task".into(), "New acceptance criteria".into())
        .unwrap();
    fx.queue.put(&mut mine).unwrap();
    let err = fx.execute(source, &mine, release(&mine)).await.unwrap_err();
    assert!(err.to_string().contains("different occurrence"));
    assert!(
        fx.talks
            .get(&fx.talk.id)
            .unwrap()
            .standing_actions
            .is_empty()
    );
}

#[tokio::test]
async fn standing_retry_keeps_attempt_budget_and_criteria() {
    let fx = Fixture::new();
    let mut task = fx.task(true);
    task.status = TaskStatus::Failed;
    task.attempts = 1;
    fx.queue.put(&mut task).unwrap();
    let retry = |text: &str| Operation::Retry {
        task: task.id.clone(),
        instruction: text.into(),
        title: None,
    };
    let source = fx.source(true, &task);
    let err = fx
        .execute(source.clone(), &task, retry("Some other task"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("cannot change task instructions"));
    fx.execute(source, &task, retry(&task.instruction))
        .await
        .unwrap();
    let saved = fx.queue.get(&task.id).unwrap();
    assert_eq!(saved.status, TaskStatus::Queued);
    assert_eq!(saved.attempts, 1);
    assert_eq!(saved.instruction, task.instruction);
    assert!(saved.resumption.is_none());
}

#[tokio::test]
async fn standing_watch_can_recover_only_work_still_linked_by_an_active_goal() {
    let fx = Fixture::new();
    let task = fx.task(false);
    fx.talks
        .mutate(&fx.talk.id, |talk| {
            talk.goals.push(serde_json::from_value(serde_json::json!({
                "id": "goal", "purpose": "Build the CLI", "scope": "this task",
                "condition": {"description": "verified", "kind": "tasks_done"},
                "state": "waiting", "step": "wait for cache", "source_turn": 0,
                "owner_input": "Follow the build", "tasks": [task.id], "runs": [],
                "watches": ["cache-watch"], "evidence": "", "wake": 0,
                "handled": 0, "wakes": 0, "fingerprint": ""
            }))?);
            Ok(())
        })
        .unwrap();
    let watch = || Event::Watch {
        id: "cache-watch".into(),
    };
    let unlinked = fx.report_source(
        true,
        Event::Watch {
            id: "unlinked-watch".into(),
        },
    );
    assert!(fx.execute(unlinked, &task, release(&task)).await.is_err());
    let stale = fx.report_source(true, watch());
    fx.talks
        .mutate(&fx.talk.id, |talk| {
            talk.goals[0].state = chat_goal::State::Stopped;
            Ok(())
        })
        .unwrap();
    assert!(fx.execute(stale, &task, release(&task)).await.is_err());
    fx.talks
        .mutate(&fx.talk.id, |talk| {
            talk.goals[0].state = chat_goal::State::Waiting;
            Ok(())
        })
        .unwrap();
    fx.execute(fx.report_source(true, watch()), &task, release(&task))
        .await
        .unwrap();
    assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Queued);
}

fn establish(task: &Task) -> Operation {
    Operation::Goal {
        command: chat_goal::Command::Establish {
            id: "follow-build".into(),
            purpose: "See the build through".into(),
            scope: "this task".into(),
            condition: "the task is done".into(),
            completion: chat_goal::Completion::TasksDone,
            repo: None,
            tasks: vec![task.id.clone()],
            runs: Vec::new(),
            watches: Vec::new(),
            after_tasks: Vec::new(),
            after_crates: Vec::new(),
        },
    }
}

#[tokio::test]
async fn standing_goal_registration_does_not_spend_the_recovery_action() {
    let fx = Fixture::new();
    let task = fx.task(true);
    let source = fx.source(true, &task);
    fx.execute(source.clone(), &task, establish(&task))
        .await
        .unwrap();
    // Registering the goal did not advance the cause's streak.
    fx.execute(source, &task, release(&task)).await.unwrap();
    assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Queued);
    let saved = fx.talks.get(&fx.talk.id).unwrap();
    assert_eq!(saved.standing_actions.len(), 2);
    let [goal] = saved.goals.as_slice() else {
        panic!("expected one goal")
    };
    assert!(goal.owner_input.is_empty() && goal.tasks == [task.id.clone()]);
}

#[tokio::test]
async fn standing_recovery_cannot_register_prerequisites() {
    let fx = Fixture::new();
    let task = fx.task(true);
    let mut operation = establish(&task);
    let Operation::Goal { command } = &mut operation else {
        unreachable!()
    };
    let chat_goal::Command::Establish { after_crates, .. } = command else {
        unreachable!()
    };
    after_crates.push("teravars@0.13.0".into());
    assert!(
        fx.execute(fx.source(true, &task), &task, operation)
            .await
            .is_err()
    );
    fx.execute(fx.source(true, &task), &task, establish(&task))
        .await
        .unwrap();
    let command = chat_goal::Command::Update {
        id: "follow-build".into(),
        repo: None,
        purpose: None,
        scope: None,
        condition: None,
        completion: None,
        step: Some("Wait for delivery".into()),
        tasks: vec![],
        runs: vec![],
        watches: vec![],
        after_tasks: vec![task.id.clone()],
        after_crates: vec![],
    };
    assert!(
        fx.execute(fx.source(true, &task), &task, Operation::Goal { command })
            .await
            .is_err()
    );
    let saved = fx.talks.get(&fx.talk.id).unwrap();
    assert!(saved.goals[0].prerequisites.is_empty());
}

#[tokio::test]
async fn standing_confines_only_goals_it_registered() {
    let fx = Fixture::new();
    let task = fx.task(true);
    fx.execute(fx.source(true, &task), &task, establish(&task))
        .await
        .unwrap();
    fx.talks
        .mutate(&fx.talk.id, |talk| {
            let mut owned = talk.goals[0].clone();
            owned.id = "owner-goal".into();
            owned.owner_input = "Follow it to the release".into();
            talk.goals.push(owned);
            Ok(())
        })
        .unwrap();
    let talk = fx.talks.get(&fx.talk.id).unwrap();
    let wake = |id: &str| {
        capture(
            true,
            fx.temp.path(),
            &talk,
            None,
            Source::Goal {
                id: id.into(),
                generation: 0,
            },
        )
    };
    // The owner's goal keeps the authority the owner gave it.
    assert!(matches!(wake("owner-goal"), Source::Goal { .. }));
    assert_eq!(briefing(&wake("owner-goal")), ORDINARY_BRIEFING);
    // A goal registered under the setting stays inside the allowlist.
    assert!(matches!(wake("follow-build"), Source::Standing(_)));
}

#[tokio::test]
async fn standing_covers_the_task_chat_of_a_human_filed_task() {
    let fx = Fixture::new();
    let task = fx.task_chat(Some(&fx.talk.id));
    assert_eq!(
        fx.queue.get(&task.id).unwrap().chat,
        Some(fx.talk.id.clone())
    );
    let err = fx
        .execute(fx.source(false, &task), &task, release(&task))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disabled"));
    fx.execute(fx.source(true, &task), &task, release(&task))
        .await
        .unwrap();
    assert_eq!(fx.queue.get(&task.id).unwrap().status, TaskStatus::Queued);
}

#[tokio::test]
async fn standing_refuses_a_task_whose_chat_is_another_conversation_or_moved() {
    let fx = Fixture::new();
    let other = fx.task_chat(Some("some-other-chat"));
    let err = fx
        .execute(fx.source(true, &other), &other, release(&other))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("outside this conversation's authority"));
    assert_eq!(fx.queue.get(&other.id).unwrap().status, TaskStatus::Held);

    let mine = fx.task_chat(Some(&fx.talk.id));
    let source = fx.source(true, &mine);
    let mut moved = fx.queue.get(&mine.id).unwrap();
    moved.chat = Some("some-other-chat".into());
    // Queue::put keeps an already stored chat, so rewrite the record directly.
    fx.queue
        .modify(&mine.id, |t| {
            t.chat = moved.chat.clone();
            true
        })
        .unwrap();
    assert_eq!(
        fx.queue.get(&mine.id).unwrap().chat.as_deref(),
        Some("some-other-chat")
    );
    let err = fx.execute(source, &mine, release(&mine)).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("neither this chat's own"),
        "{err:#}"
    );
    assert_eq!(fx.queue.get(&mine.id).unwrap().status, TaskStatus::Held);
}
