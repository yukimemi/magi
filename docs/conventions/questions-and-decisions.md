# Questions, deputies and decisions

Conventions for this area of magi. `AGENTS.md` indexes these files: read this
one before changing the code it covers.

## A question always has someone waiting on it

`magi ask` runs inside the agent's own shell tool, which kills a long wait, and
an agent can background the call and exit. The question then outlives the
only process that would read the owner's reply. `src/waiter.rs` is the
guarantee that something is always on the other end; it runs inside `magi
serve` as its own task (not a step of the queue loop, which is busy for the
whole of a run).

- **The lease is a sidecar, not a field.** `<questions>/<id>.lease` holds
  `{kind, pid, beat_at}`; the asker rewrites it every poll, the daemon while a
  delivery runs. It is not `*.json`, so `list` never sees it, and it is not in
  the question so the beat cannot race the phone's answer with a lost update.
  Fresh means a beat within `ask::LEASE_TTL` (90 s), deliberately longer than
  the gap between two `magi ask --wait` calls. **No pid checks** - pids are
  reused and mean different things per platform. The record's own `waiter`
  field is a note of who was last known to wait; the lease says whether they
  still do (`QuestionView::holder`).
- **Every change to a question that can still be answered goes through
  `Questions::update`** (a read-modify-write under a short lock file), never
  `get` + `put`: the answer, the say, the asker's bookkeeping and the
  waiter's would otherwise overwrite each other.
  Passive reconciliation uses the same `LOCK_STALE` recovery rule, but
  defers on fresh contention rather than waiting for the question lock.
- **Never start a fresh consultant.** The waiter resumes the *same seat's*
  session (`agent::has_session`, seat state from the run's `RunState`, or
  `<home>/conduct/seat.json` for the conductor). If the session cannot be
  resumed - no session, cwd gone, run over, agent left the roster - nothing
  runs; a notice says why and the record is kept. Never assume a resume worked:
  a failed turn leaves the word undelivered, and it is tried again after
  `RETRY_AFTER`.
- **Never a second agent while the first is blocked.** A fresh lease means
  do nothing, and a seat still listed in `RunState::active` (or the
  conductor's `busy` marker) is not resumed either: the CLI may outlive the
  `magi ask` that was killed.
- **An answer that carries an action is the daemon's, not the waiter's.**
  `waiter::decide_owned` returns `Idle` for it whenever the task exists
  (no task: delivered as before), because resuming the dead seat while the
  daemon requeues or resumes the same run would run it twice.
  `daemon::apply_choice_actions` applies it once - idempotence is
  `Task::actions_applied` under `queue.claim`, never `answer_delivered` - and
  also when a live agent consumed the answer and then died. It defers while the
  asker's lease is fresh or its seat is still active; that check is not atomic
  with the write, but the asker only prints, so the bound is one poll
  (`ask::LEASE_TTL` at most) and never a double application.
  `daemon::action_standing` tells "the daemon will not act" apart: `Applied`
  and `Stale` (a question about an earlier attempt, judged before `Busy`) stop
  the waiter's delivery for good; only `Busy` (running / blocked / done) still
  defers to it. The waiter never delivers an action answer without the task's
  claim: if `queue.claim` fails it steps aside and the next tick re-judges.
- **Delivery is tracked in the record** (`delivered_turns`, `answer_delivered`),
  set by the asker as it prints and by the waiter after a resumed turn. Where
  the outcome is unknown the word stays undelivered: a repeat is better than a
  drop. Only questions with `cwd` set (filed by `magi ask`) are the waiter's;
  land's approval gate and release notices are not.
- **A park drops a delivery in flight and writes nothing**; the lease just ages
  out and a restarted waiter reads the same state from disk. `answer_timeout`
  is obeyed: an unanswered question with no fresh lease is abandoned in the
  asker's own words, but a word the owner gave in time is delivered first.
- `waiter` writes no `RunState`: it clones the seat, so a resumed turn's
  `turns` count is not persisted (only ever needs to be non-zero).

## Asking back: a question is a conversation, not a form

The owner is not limited to answering or letting a question time out. They can
talk back - `POST /api/questions/{id}/say`, `magi answer <id> --say "..."` -
and the agent that asked keeps the conversation going with
`magi ask --thread <id>`, which appends its reply, re-arms
`answer_timeout`, and waits again. No second agent is ever started: the
process blocked in `magi ask` is returned to with exit code 0 and the
owner's words on stdout, because the alternative - a fresh consultant that
never saw the original task - would have to be caught up on everything the
first agent already knows.

- **`QuestionStatus` still has three values and means what it always meant.**
  A round trip never touches `status`; it stays `Open` from the first "why not
  Postgres?" to the eventual `Answer`. `Question::waiting_on_agent()` is the
  one place "the ball is in the agent's court" is readable at all, and it is
  why `count_open()`/`open_for()` do not need to change: ten turns of back and
  forth are still one open question.
- **`ask::SCHEMA` bumped to 2 for `Question::thread`, and the bump does not
  mean what it used to.** Every field added since schema 1 (`panel`, `assets`,
  now `thread`) carries `#[serde(default)]`, so `read_path` refuses a file only
  when its `schema` is *greater* than this build's - a strict equality check
  would turn this bump into an upgrade that stops reading yesterday's
  questions.
- **The quiet window is a judgement call, not a setting.** An agent's reply
  pages the operator only when it has been more than five minutes since their
  own last word (`REPLY_QUIET_WINDOW` in `src/ask.rs`) - still reading the
  card, no second buzz; walked away, they still hear about it. It is a
  constant, not a `magi.toml` key: the operator cannot express "am I still
  looking at the phone" as a per-repository setting, and neither can this
  build.
- **`magi ask --thread` replaces `--choice` wholesale, same as everywhere
  else this codebase replaces rather than merges.** Asking back is normally
  exactly the moment the right choices change; a caller that wants the old set
  kept just repeats it.
- **`src/chat.rs` is a different product and this feature does not touch it.**
  The wire shape (`who`/`body`/`at`, `"operator"`/`"agent"`) matches
  `chat::Turn` on purpose - it lets the phone render both with one component -
  but `ask::Turn` and `ask::Who` are their own types with no dependency on
  `chat`.
- **No single `magi ask` call blocks for the whole `answer_timeout`, on
  purpose.** `answer_timeout` defaults to a day; the shell tool an agent CLI
  runs `magi ask` inside caps out around ten minutes, so a wait that long is
  killed either way, taking the `magi ask` child - the only thing that would
  have read the owner's answer - down with it. Run 20260908-205802-c9eb is
  what that looked like: seat `impl-A` asked, the tool killed the wait, the
  seat backgrounded the blocking call and exited `completed`, and the
  owner's eventual answer on the web UI had nobody left to notice it. So a
  wait is sliced to `WAIT_SLICE` (`src/ask.rs`, four minutes) and hands
  control back with [`Wait::Pending`] - exit 0, same as `Wait::Replied` -
  when nothing has happened yet. `magi ask --wait <id>` (`ask::resume_wait`)
  is how the caller picks that same wait back up: no new turn, no
  re-notification, and its budget is computed from
  [`Question::asked_at`] plus `answer_timeout`, never re-armed to a fresh
  window - stacking `--wait` calls can spend that deadline, never extend it.
  `--thread` is unrelated and keeps re-arming a fresh `answer_timeout` on
  every reply, exactly as before.

## A conductor's question has a deputy, and the conductor still never waits

`src/deputy.rs` runs one short-lived seat per open conductor question
(`node == conduct::NODE`), as its own task inside `magi serve` beside the
waiter. It exists because a free-text reply to a conductor question used to
reach nobody: the conductor is non-blocking, and `Conductor::worth_a_look` does
not move on a say.

- **The seat is `deputy-<question id>`, never the conductor's.** `conduct/seat.json`
  is rewritten by every cycle for the whole queue, and sessions are keyed by seat
  name, never by agent id. `waiter` leaves any question with a `deputy` alone
  (`q.deputy.is_some()`): resuming the conductor's seat there would fork it.
- **`Question::deputy` is persisted and written only through `Questions::update`**
  (the owner's say and answer write the same file). It holds the brief, the agent,
  the `SeatState` and `starts`. A non-conductor deputy's brief is regenerated
  from current code every turn; the stored one is only a record (a conductor
  deputy keeps its stored brief). A restarted daemon resumes the seat only when
  `agent::has_session` says so; otherwise a fresh seat gets the whole context
  again. `ask::SCHEMA` is 5 for it, `#[serde(default)]` as ever.
- **Bounded twice.** `daemon.max_deputies` (default 2) at once, and
  `deputy::MAX_STARTS` per question, never reset by a restart. The deadline is
  the question's `answer_timeout` from `last_activity`: the waiter retires the
  question, and `daemon::resolve_blockers` then moves a task blocked on an
  abandoned conductor question to a machine hold.
- **An unread say extends the deadline only for a deputy that can read it**: one with a fresh lease, or one that can still start (`deputy::can_start`: `daemon.max_deputies > 0` and a readable config) with starts left. Past the deadline with none of those, the waiter retires the question. `QuestionView::deputies_enabled` tells the UI, which then says nobody listens and only a choice resolves it.
- **A say is not a decision until the deputy settles it.** The deputy answers a
  say with `magi ask --thread` (repeating the choices, which a reply replaces)
  and, when the owner's words decide the question, records that with
  `magi ask --settle <id> --choice <label>`. `Question::settle_by_deputy`
  checks only that `MAGI_NODE=deputy` holds the seat recorded on the question,
  the label is offered and the question is open; an operator hold on the task
  does not refuse it. Applying the outcome stays with the daemon's existing
  answer path; the deputy applies nothing. Every deputy seat runs with `allow_write: true` and gets the question store and the queue directory as writable roots: `magi ask` writes the question record (a read-only sandbox such as codex refuses that) and the deputy files the follow-up tasks the owner asks for with `magi task add`. Like opencode/omp seats, what else it writes rests on the prompt.
- **A fresh seat takes a short handover turn first**, so its session id is persisted before the hours-long `magi ask --wait` turn (`agent::invoke` learns it only on return). The claim file covers only the start decision (60 s stale), the lease covers the turn, and a spent deputy (`MAX_STARTS`) no longer shields an expired question from the waiter.
- **The UI says who listens.** `web::holder_of` returns `deputy` only for a fresh
  lease on a question with a deputy, and `nobody` for a conductor question that
  has no one; `app.js` says "Waiting for the agent" only for `asker` / `deputy` /
  `daemon`.
- **A merge approval (`land::APPROVAL_NODE`) has a deputy too, and stays land's.**
  `deputy::kind_of` picks the kind; a land deputy gets `land::deputy_brief` (PR,
  run, base/winner, contested findings, "silence is a hold"; a missing run
  record is named as missing, never reconstructed). It has
  **no `cwd`**, so the waiter's `decide` stays `Idle` for it - the `q.deputy`
  skip rule only ever matters for conductor questions. Its deadline is
  `deputy::deadline`: `asked_at + answer_timeout`, never moved by a reply, the
  same instant `daemon::land_resume_state` abandons the question; land is the
  only thing that retires an approval. `--settle` records `merge` or `hold`
  when the owner's words ask for it, possibly among other requests. Reading
  that intent is the deputy's judgement alone: there is no word list or
  wording check. The owner chose this on purpose - a mechanical check refused
  real instructions - and a wrong merge is reverted. Silence is still a hold,
  and the button always works. A reply that asks for
  **follow-up tasks** is carried out by the deputy with `magi task add --hold
  <reason>` (the task is filed already held by hand, so nothing runs before the
  pull request lands, and it says so). Once the merge is confirmed,
  `followup::settle_deputy_tasks` releases them (see "A merge must not take
  open findings with it"); the hold reason must name the pull request, which
  the prompt tells the deputy to do. Without that, only `magi task release`
  runs it. `magi
  task add` from `MAGI_NODE=deputy` leaves the claims of the approved run's
  own task out of the `dupes` check (never `--force`); every other claim still
  refuses. `holder_of` says `nobody` for an approval with no live deputy, and
  `app.js` says so.
- **A release-watch question has a deputy too, and stays the watcher's.**
  `deputy::kind_of` returns `Kind::Release` only for `node == bump::NOTICE_NODE`
  *and* `seat == "release-watch"` (bump files choice-less notices on the same
  node; those get none). It covers all three questions `release_watch` files
  (escalation: `rerun again` / `hold` / `leave it`; local approval: `merge` /
  `hold`; failed release: `retry` / `leave it`). Like land's approval it has no
  `cwd` (so the waiter ignores it; it runs in the checkout the watch record names,
  else the serve repo) and a fixed `asked_at + answer_timeout` deadline
  (`deputy::fixed_clock`); an expired question is left to "silence is a hold".
  `release_watch::deputy_brief` says what each choice does, matched to
  `apply_answer`: `leave it` stops watching and dismisses the notice, it does
  **not** close the pull request. The deputy applies nothing itself:
  `--settle` records the choice the owner asked for (a local approval's
  `merge` included) and the watcher applies it on its next lap
  (`WatchState::applied` makes that once). Follow-up tasks the owner asks for
  are filed with plain `magi task add` (as triage and generic deputies do);
  what no command can do (closing a PR, rerunning CI, pushing) is reported in
  `--note` / `--thread`.
- **Every open question the owner can say something to has a deputy.**
  `deputy::Kind::Triage` serves `triage::NODE` / `triage::DEPS_NODE` (brief:
  `triage::deputy_brief`, which lists each position as `interpret_answer` /
  `interpret_deps_answer` apply it); `Kind::Generic` is the fallback for any
  other question with **no `cwd` and at least one choice** (the divergence
  question, node `reconcile::NODE` / seat `reconcile::SEAT`, today). The
  fallback is decided by the missing `cwd`, **never by node name**: a
  `magi ask` from inside a run records its `cwd` and keeps its asker / waiter,
  and a seat's node is its own name (a reviewer's `review` is also the
  divergence node). A choice-less question and `bump`'s own notices stay
  unserved. `generic_brief` states only what the question stored; an effect
  it cannot read is never guessed.
- **Only a conductor question is ever given a `cwd`** (`Deputies::attach`).
  Any other kind with one would be resumed and expired by the waiter beside its
  deputy. Triage / Generic deputies run in the task's repo (`Question::run` as a
  task id) or the serve repo, on a last-activity clock like a conductor's; the
  waiter never retires a `cwd`-less question, so an expired one stays open (as it
  did before) and only an unread say starts a deputy after the deadline.
- **A settle can carry a note** (`magi ask --settle ... --note`, `ask::Turn::note`,
  `ask::SCHEMA` 7, `#[serde(default)]`). It is the deputy's own report - task ids it
  filed, requests it could not carry out - stored on the "Settled as" turn by
  `settle_by_deputy` only when the settle succeeds. magi does not verify it, which is
  why it is a field of its own and not part of `body`; the web card shows it under the
  turn (`thread_notes_md`), `magi answer <id>` on a closed question prints it, and a
  resumed deputy reads it back as `(note: ...)`. Requests no command can carry
  out (closing a PR, rerunning CI, pushing) are named there.
- **A new question node must be added to `unasked_questions()` in
  `tests/deputy.rs`**, which asserts `deputy::kind_of` is `Some` for each node
  filed without an asker; a node that is not listed there can ship unheard.
  Deputies share `daemon.max_deputies`, and a triage question can occupy a slot
  (no priority between kinds); the UI says a deputy *can* be attached
  (`deputies_enabled`), not that one is running.
- The mock agent in `tests/common/mod.rs` greps `prompt::DEPUTY_HEADING`; reword
  the heading and update both.

## Exhausted question follow-ups stay in Questions

`src/deputy.rs` retains `MAX_STARTS` without raising a notification when it is
spent. `src/ask.rs` computes exhaustion only for open questions with no live
lease, shared by `QuestionView::deputy_exhausted` in `src/web.rs` and the health
response's owner count; the last start can still be running.
`assets/ui/app.js` keeps exhausted questions in the owner's pending list and
unlocks their choices even with an unread owner message. `src/notices.rs` hides
legacy `deputy:` warnings from the list and bell and prunes them first;
`deputy-turn:` failures and other notifications remain independent.

## Question text admission shares delivery recovery

`src/question_delivery.rs` checks question leases before deputy start budgets:
the final allowed start can still be live without any ordinary waiter/cwd.
Without a lease, deputy dispatch predicates and `waiter::Waiter::can_resume`
plus a daemon heartbeat or live upgrade handover lease determine recovery.
`daemon.json` publishes a credential-free `question_recovery` snapshot from the
same startup config/capacity passed to the loops; current file edits do not
change that running capability. Legacy heartbeats without a snapshot prove no
recovery capacity. Answer decisions (including text answers) do not require a
recipient; only conversational operator text uses admission.
Operator text ingress must call `question_delivery::require` inside the
question update lock before writing. `ask --thread` without an agent identity
is an operator message, never an agent reply. Identity requires nonempty
`MAGI_NODE` and `MAGI_SEAT`; `MAGI_RUN` may be empty for release-watch deputies.
Explicit chat consultations and
agent replies retain their own authorization. A delivery rejection uses HTTP
422 / `question_text_unavailable`, preserving drafts and all previously saved
text; decision choices are independent of delivery availability.

## Owner requests go through

By owner decision (2026-10-23), a request the owner makes in a chat, or that a
deputy reads in the owner's words, is carried out as if made at a terminal:
no wording, evidence or ownership checks, and no refusal because the task is
operator-held. Merge is included; a wrong action is reverted. Do not add such
checks back. What stays: `land_approval` waits and silence is a hold; the saved
`merge_target` and `--match-head-commit` bind the merged head; abandon is
Dead-only; rerun receipts never retry an uncertain result; an older queued
effect never overwrites a newer owner decision (the boundary is the answer
time, `answered_at` or else `asked_at`: an operator hold placed before the
owner's answer does not supersede it, one placed after does); a question settles once;
blindness and the sandboxes of unattended seats are unchanged. Task notices,
watch output and PR text are data, not owner words, as the briefings say.
Old talk records' `recommendations` key is accepted and ignored. A question's
`answer_authority` (`ask::LegacyAnswerAuthority`) is legacy-only: nothing
assigns it, but an old record keeps its question, choice and instruction
through re-saves, because `github_text::read_reply` reads that instruction so a
pending legacy `use my text` answer keeps its title.

Local release-watch approval cards also persist `merge_target`. Older cards may
recover it only from their matching watch record's `asked_head`, never from a
new forge snapshot or question prose.

## Executable question choices and maintenance deputies

- Conductor choices must carry a closed `ask::ChoiceAction`; manual-only labels
  are replaced by a safe hold. Never offer an owner run-record edit or an
  arbitrary shell command as a choice. New question protocols belong in
  `choice_effect::describe` and `tests/deputy.rs::unasked_questions`. The
  conductor, triage, landing and release-watch builders validate their offers
  with `Questions::put_executable`; the Web card hides unsupported legacy labels.
- `ResumeRun`, `RerunChecks`, `ReleaseTask`, and `AbandonRun` are daemon-only
  maintenance effects: a deputy records the owner's choice with `ask --settle`
  and the daemon applies it; deputies never edit a run record themselves.
  Typed actions can be supplied as JSON after the exact label's
  `--action <label>=` prefix.
- Release binds the task ID, hold timestamp and exact reason. Rerun binds repo,
  PR, head and failed workflow run IDs (at most 20). `choice-actions` receipts
  record the target before external invocation; an uncertain result is never
  automatically retried. Check the receipt and notification before retrying.
  A fresh explicit question can authorize another bounded attempt; replaying
  the same answered question never does. New release-watch rerun offers carry
  the PR head and workflow IDs, and are omitted when no failed workflow is known.
- Resume shares the Web entry point and the graph's execution lease. Abandon
  calls the driver module's shared liveness judge under the owner lock; Unknown
  is refused. Startup ownership repair does not abandon runs.
- Cards and each deputy turn list effects from `choice_effect`. A clear owner
  request settles resume, rerun or abandon like any other choice.

## Task decision delivery

This section supersedes earlier task-question waiting, choice and deputy rules;
those rules now apply only to the retained non-task legacy workflow.

`task_chat::sweep` converts task-scoped source records into independent
`task_inquiry::Inquiry` deliveries in `notifications/task-inquiries`. The outbox
stores task/run/repository ownership, producer identity, free text, display facts,
semantic evidence and a delivery receipt. Filing and delivery grant no owner
authority; a separate decision lifecycle may retain an explicitly accepted owner
request and confirmed effect receipt. Keep the original `question:<id>` transcript key when adapting
an existing source, so a crash before its new receipt cannot duplicate delivery.
The scheduler retries pending native deliveries independently of source records;
a corrupt record is reported without preventing unrelated deliveries. Legacy decision
consumers still use their source records until that migration is complete;
native task inquiries bind typed chat commands directly.
These deliveries are not conversations with their askers. `magi ask` posts and
finishes; do not wait or start a deputy/waiter for these records. Decisions go as free text to the task's
persisted `chat`, its own source chat, or its inherited origin chat. A missing
chat is created with the chatter-chain head, default persona and one
implementer. This decision path deliberately **reopens closed chats**; the
passive completion/watch path still skips them. Keep those rules distinct.

Use `magi task control` to apply chat decisions, retaining its existing state,
liveness and transition checks. Automatic messages are data for investigation
and reporting, not owner requests. Merge approval records stay open with their
existing PR/head binding and deadlines. A persona reply containing the full
approval ID presents optional Merge/Hold buttons. By owner decision (2026-10-23),
the chat agent can record any decision, including merge, directly from the
owner's request without a button or extra evidence.
Silence is a hold; `land_approval` stays on by default. Keep the Question store and non-task legacy workflow until the
next migration step.

Task inquiries always route to their chat. The retired `[graph] question_routing`
key is read only for saved-config compatibility and never selects a workflow.
`Queue::put_unlocked` keeps a stored `Task::chat` against stale writes.

Update (step 2 scope): every task-scoped producer routes, including the posting
gate, the branch-divergence question and non-merge release-watch questions
(`task_chat::chat_routable`). Those three (`task_chat::awaits_decision`) are not
abandoned on delivery: the record stays open for the machinery that reads its
answer, and the chat settles it with `magi task control decide`
(`chat_control::decide`: open calling chat, open record, valid offered
choice). Merge and recovery decisions use the same command. Existing consumers
retain state, ownership, liveness and transition checks. Approvals without a recorded `merge_target` still route to chat for recovery;
`task control decide` rejects merging them until a PR/head has been recovered.
Unreadable repository config retains the native pending inquiry and exposes its
delivery/migration error; it never enables a legacy task route. The button endpoint has no stronger caller
identity than every other owner route (the tailnet is the boundary); what it
validates is the optional chat binding and displayed head binding. A direct
answer requires neither a prior persona offer nor a button. Open routed
questions are filtered out of the Questions list client-side, not dropped
from the API.

Routed publication replacements use `magi task control decide <id> 'use my text'
--title '<literal title>'`. `Question::publication_title` stores the replacement
as data without a fabricated owner thread entry;
`github_text::read_reply` passes it through the existing title vetting and
publication path. Missing/empty title data cannot settle that choice.
Applied triage decisions must not remain pending chat decisions:
`triage::awaiting_task_chat` excludes `already_applied`, including dependency
detachment, which does not change the root's operator generation.

## Durable pending decision lifecycle

`task_inquiry::Inquiry::decision` is task/chat-native durable state, independent
of transport acknowledgement. `task_decision::Decision` tracks awaiting owner,
queued, in progress, retry needed and resolved, with append-only outcome history.
Never resolve it from delivery, read receipts, opening/closing a conversation,
ordinary replies, elapsed time or restart. Information-only inquiries have no
`decision` and never enter the list. The phone dock's `Pending decisions` route is
`#/decisions`, and exact inquiry links are
`#/chat/<chat>/inquiry/<inquiry>`; the inquiry snapshot survives transcript burial.

Task-scoped CLI asks now file native inquiries directly. Chat effects bind to
these records through `magi task control --decision <inquiry> <command>`;
acceptance is saved before execution, duplicate/uncertain operations are never
blindly replayed, and only confirmed application resolves them. Resume commands
wait for the owning execution to start. Explicit no-effect settlement and
supersession use `settle-decision --reason`, with a same-task/chat active
replacement when supplied; accepted effects need receipt reconciliation.
`reconcile-decision` is an explicit, read-only owner request to confirm an exact
task-local end condition under its claim. External effects require their own
matching receipts. Never infer merge completion from an accepted command.

Legacy source decisions are still operational in this continuation. Their import
preserves stable source keys, pending intent and saved replies as history; it
never reissues a saved reply as owner authority. Do not claim the Question /
deputy / waiter retirement is complete until every remaining consumer and
compatibility execution path has been replaced and removed. The source adapter
lives in `task_chat`, not in the native decision state machine.

Task-local chat effects commit `Task::decision_effects` with the queue transition;
the value is the exact serialized typed command. Keep these receipts across
later holds, releases, retries and execution starts. Receipt reconciliation must
check task/repository ownership and command equality before resolving an inquiry;
a queue state that merely looks similar is insufficient for automatic recovery.
Native inquiry identities include the execution-pass/owner-decision generation,
so repeated wording after a new occurrence does not alias resolved history.

The bounded migration snapshots source filenames as well as readable records.
Keep per-source import errors in its journal and show them in Pending decisions;
a corrupt source must not disappear because the old list reader skipped it.
`Questions::read_history` is the passive decoder: never use a getter that upgrades
or writes records as the history migration's reader.

Native CLI inquiries use an independent occurrence ID for each invocation.
`magi ask --request <id>` explicitly replays an occurrence, preserving its first
prose and lifecycle. Low-level `Outbox::file` distinguishes different content in
the same task/run/producer generation; `file_for_occurrence` supports stable
explicit keys independent of rephrasing.

Only known pre-execution failures set `Decision::retry_safe`; failed writes or
external uncertainty must never set it. Owner retries of those known-unstarted
requests revalidate their task claim and preconditions. Explicit settlement may
cancel them without claiming an applied effect. Reading or restart does neither.

The migration journal retains `sources` after its `pending` batch drains.
Consumers project its saved replies as unanswered until a fresh native command
binds both the operation and `source_answer_at`. This timestamp identifies the
accepted source response generation; it is not owner quote/consent evidence.
Do not execute an older payload between native acceptance and the source write.
Passive history reads preserve the raw source; legacy workers skip imported IDs.


This foundation stage intentionally retains Questions, deputy, waiter, legacy
CLI/API/UI and choice-effect consumers. Full retirement belongs to the subsequent
migration task, as approved on 2026-11-02. Preserve non-task foreground inquiries:
empty-run, unassociated questions stay outside the task migration quarantine.
Older overbroad migration boundaries must release those standalone sources too.
Ownerless imported pending decisions support explicit `settle-decision --reason`
from an authorized existing chat without inventing ownership or executing an
effect; accepted uncertain requests still require reconciliation. Resume queue
claim contention is pre-effect and retryable; a queue persistence failure remains
uncertain. Dismissal's durable run checkpoint confirms its effect even when the
owning task is Done or has a later attempt and intentionally receives no marker.

run 付きの非タスク問い合わせにも legacy foreground 経路がある。
`Question::legacy_foreground` は CLI がタスク所有を見つけられなかった時点の来歴である。
過去分は確認できる foreground 来歴を使い、queue にタスクがないことだけで
移行対象から除外しない。破損した無関係な inquiry は新規作成を止めず、
一覧の未読込件数と警告に残す。同一 ID の破損は上書きしない。
`resume::pin_queued` の書込み前の拒否は取消・再試行可能にする一方、
queue 書込み失敗の結果は不確実として保持する。
撤回は対応する質問・対象の閉鎖確認と実行終了の永続記録で解決する。
watch の既報の起動待ちタイムアウトと再現検証の限界は README の検証記録を参照する。

判断待ち基盤の受領記録は後続の状態遷移から独立させる。
着地保留は適用時に task の `decision_effects` に記録し、旧形式の
`actions_applied` と run の対応 checkpoint も引き続き照合する。
dispatch 前に再開 pin を置換・削除する queue 書込みは、元の依頼 ID と run を
`superseded_resumes` に保存する。通常の Running 遷移で pin を消費しただけでは
置換扱いにせず、実行開始記録を待つ。放棄は run の Failed 更新と同時に
`abandonment_receipts` へ依頼 ID と正確な操作を保存する。
明示的照合も再起動時の照合もこれらを読み、操作を再実行しない。

通常の ChoiceAction の Hold / Requeue / Done も、実際に適用する task 書込みで
`decision_effects` に受領記録を残す。Stale / Refuse や、まだ実行開始を待つ
Resume に完了受領記録を付けない。状態フラグだけを後から完了証拠にしない。
着地停止用の `attempt` 分岐も通常の再開分岐と同じく、`task.start` が pin を
消費するときに依頼 ID と run の対応を task の `dispatched_resumes` に保存する。
この対応は再起動・回収・古い task の保存でも失わせず、開始保存に失敗したら
実行しない。実行前に未記録の対応を `next_pass_inquiries` に復元し、実行 lease と
owner claim の取得後に開始 pass と `decision_starts` を同時保存するまでは解決しない。
後続の pass で元の開始受領記録を上書きしない。放棄の保存前拒否は `BeforeAbandonWrite` として再試行・取消可能にし、
run 保存を試みた後の失敗は引き続き不確実として扱う。
相談テストではタスク所有の質問と実在する run の関連を維持し、本番の task chat
配送経路で実行不変を確認する。非タスク相談も実在する独立 run を使って維持する。
非タスク deputy の再起動テストも `Origin::operator()` の実在する独立 run を使う。
存在しない run を非タスクの代用にしない。移行時には所有者不明の判断として保留される。

release-watch の hold / leave it は `WatchState::applied` と、watch 削除前に保存する
`release-watch-receipts/<inquiry>.json` で照合する。rerun の transport 用記録を
外部実行の成功証拠にしない。triage / triage-deps の discard は queue の task
本体を `triage-discard/<inquiry>.json` に原子的に移す。受領記録は task 削除と
同じ操作で成立し、単に task が見つからないことは成功証拠にしない。

ローカル監視の `watch_local::LocalStep::Hold` と `settle_job_question` の leave it
も、効果保存と同じ `WatchState::applied` に問い合わせ ID を記録する。
受領記録を生成できない受理済みの従来型 `decision: ...` は、所有者が結果を確認し
残る効果がないと明示した `settle-decision --reason` で精算できる。
`Decision::legacy_settled` は成功受領記録ではなく、この明示的精算を表す。
Questions の `get` / `list` は精算済み回答を実行しない表示へ投影し、元の JSON は
監査履歴として保持する。native コマンドの不確実性は引き続き受領記録を要する。

従来型の精算と consumer の実行は同じ実行権で排他する。
`Outbox::execution_claim` は回答を読む前から効果・受領記録の保存まで保持し、
release-watch と daemon の choice consumer が使う。精算は待機せず実行中を拒否する。
タスク所有の精算は queue claim も保持する。triage は claim 取得後に回答を読み直し、
取得前に読んだ精算済み回答を実行しない。Queued の表示だけで未実行と判断しない。
チェック再実行の開始コールバック前の forge 読取り失敗は `BeforeEffect` とし、
同じ依頼の明示的再試行を許す。開始受領記録以後の失敗は不確実として残す。

`rerun_preflight` は run の所有・保存済み PR・request 名を受理前と実行時に検証する。
修正可能な入力エラーで判断を命令へ固定しない。実行時の同じ事前検証での拒否も
`BeforeEffect` とするが、既存の不確実な受領記録や書込み失敗には適用しない。
rerun の受領記録ロック競合と別操作への request ID 衝突も開始前拒否として扱う。
同一操作の `started` 受領記録は不確実なまま保持し、再実行・取消を許さない。

native 判断の実行も `Outbox::execution_claim` を受理前から保持する。
再開要求の公開前中断は、この実行権と task claim を取得してから再読込し、
`actions_applied`（pin と同じ queue 書込み）、pin、`dispatched_resumes`、
`superseded_resumes` と run の開始受領記録で判定する。未公開と証明できる場合だけ
再試行・取消可能にする。公開済みの pin が消費されたことを未公開の証拠にしない。
