# Chat

Conventions for this area of magi. `AGENTS.md` indexes these files: read this
one before changing the code it covers.

## Direct changes require confirmation for this turn

`[talk] allow_write` defaults to true. By default
(`[talk] write_confirmation = "per-apply"`), it enables the operator to send a
single message starting with `/apply <action>`; it is not itself a write
grant. Setting `[talk] write_confirmation = "operator"` in the **machine layer
only** (non-machine layers are ignored with a warning, independently of
repository templates and their variables, just like `standing_authorization`)
opts out of the `/apply` prefix so any single current explicit operator message
(`Turn.who == Who::Operator`, `Message.sender == Some(Sender::Operator)`,
`Source::Input`) is confirmed for
the request in that message without requiring `/apply`.

The launcher always decides from the current input and explicit operator
provenance (`WriteGate::for_input`), never from rendered text, quotes, prior
confirmations, automatic reports, task notices, watch output, external input,
goals, legacy records without explicit `Message.sender`, or multi-message /
mixed batches, all of which stay `Discussion` (or `Disabled` when
`allow_write = false`). `allow_write = false` always disables direct changes
regardless of `write_confirmation` or `/apply`. The briefing describes the
policy (`talk::briefing_for_policy`; `briefing` / `briefing_with` /
`briefing_for` keep the default `"per-apply"` text byte-for-byte unchanged); a
fresh seat and a resumed seat both get the current turn's authority, and a turn
authorized via `write_confirmation = "operator"` (`WriteGate::ConfirmedOperator`)
never claims the operator wrote `/apply`. Confirmation is for the request in
that single message only, with no size or operation allowlist and no mandatory
task filing. Subsequent input must not expand that scope. Typed chat controls
retain their own authorization.

## Chat personas are a tone, never a behaviour

`src/persona.rs` holds the built-ins (`default`, `magi`, `rei`, `misato`,
`ritsuko`, `shinji`, `asuka`, `kaworu`); the web Chat picks one per
conversation (`Talk::persona`, `POST /api/talks/{id}/persona`, `#talk-persona`
beside the agent select). `default` is empty, is the initial choice, and the
briefing is byte-for-byte unchanged for it.

- **Tone only.** `talk::briefing_with` appends a `# Persona (tone only)`
  section that says facts, commands, task ids, duplicate-warning handling, the
  write policy and "tell the operator the task id" stay exact. A persona is never
  copied into the `<instruction>` given to `magi task add`: implementers stay
  neutral. Nothing but the prompt enforces this.
- **Config lives in `[talk]`**: `[[talk.personas]]` with `id`, `name`, `prompt`.
  Entries add to the built-ins; a built-in's id overrides it in place; `default`
  cannot be redefined. `Config::load_layers` validates (non-blank, unique) and,
  as for any array outside `array_merge_policy`'s append list, two layers
  declaring it is refused.
- **The persona is independent of the agent.** Switching it keeps the CLI seat:
  `Talk::persona_dirty` makes the next turn prefix a `# Persona update` block
  (a plain-voice notice when going back to `default`), and is cleared only after
  a turn succeeds. A fresh seat's briefing already carries the persona. A stored
  id the config no longer has is treated as `default` with a warning.
- **The avatar is display only.** `src/persona_icon.rs` embeds an original
  built-in SVG per built-in persona (`assets/ui/avatars/`, a coloured circle and
  an initial or silhouette - never character artwork) plus a generic one for
  configured ids. `[[talk.personas]] icon` (optional, may override a built-in;
  on `default` it is the only field allowed, so the briefing for `default` stays
  byte-for-byte unchanged) is a `data:image/(png|jpeg|gif|webp);base64,` URI or
  an absolute / `~/` path to a `.png/.jpg/.jpeg/.gif/.webp`, at most 256 KiB
  (the string, the decoded data, the file). A built-in id may omit `name` and
  `prompt` and keeps the built-in's. Icon shape, existence and content are
  checked at serve time; invalid icons (including blank, relative path, `..`,
  other extension, other data type or oversize) fall back to the built-in
  without invalidating the config or interrupting conversation operations.
- **One serving path.** The client only ever gets server-built URLs
  (`TalkView::persona_avatar`, `PersonaEntry::avatar`, `&v=` is a fingerprint of
  the setting); the `icon` string never leaves the server.
  `GET /api/talks/{id}/avatar?persona=<id>` (`web::talk_avatar`) loads the icon
  (regular file, size-capped read, strict base64), requires the bytes' magic
  number to match the declared type (`sniffed_mime`), and answers with
  `attachment_response` (`nosniff`). Anything else - missing, oversize, spoofed,
  unreadable config, unknown persona, `builtin=1` (the page's one retry after a
  load error) - is a `tracing::warn` and the built-in SVG (CSP
  `default-src 'none'; sandbox`, `nosniff`), never an error. Custom SVG is never
  served.
- **Absolute paths are exposed to whoever can reach the deck** (the tailnet; there
  is no authentication) as the image they name, nothing more. Relative paths are
  refused because the repository layer is read from `<remote>/<base>` and
  extracted elsewhere, so they would point at nothing.
- **Invariant:** `persona::section_base` / `section_for` / `update_block*` never
  read `Persona::icon`; `an_icon_never_reaches_the_briefing` pins it.
- Both new `Talk` fields are `#[serde(default)]`; `talk::SCHEMA` is unchanged.

## Chat defaults are remembered by the browser and checked by the server

The web Chat remembers the last Agent / Persona / Implementers the operator
chose and starts the *next new* conversation with them. Existing conversations
keep their own stored values.

- **Storage is `localStorage["magi-talk-defaults"]`** (JSON `{agent, persona,
  implementers}`), like the theme and split width. Chosen over a machine-layer
  or state-file setting because it needs no new server state; consequence
  accepted: it does not follow the operator across devices.
- **Written only after a manual switch succeeded** (`switchTalkAgent` /
  `Persona` / `Implementers`), one field at a time, from the TalkView the
  server returned, even if the operator navigated away before the response.
  Only the on-screen conversation update is guarded by its id.
  Never from `renderTalk` / `loadTalk` / `startTalk`: opening an
  old conversation would overwrite the operator's last choice with its values.
  A chatter-chain fallback that rewrites `talk.agent` is not a choice.
- **Applied only at creation**: `startTalk` sends `preferred_agent`, `persona`,
  `implementers` in `POST /api/talks`. `talk::begin_with` (`begin` is the
  all-`None` wrapper) checks each against the repo's current config and drops
  an unfit one on its own, never a 400: unrunnable / unknown agent -> chatter
  chain head; unknown persona -> default; implementers outside 1..=3 or refused
  by `check_implementers` -> 1. Wrong JSON types are dropped the same way.
- **`preferred_agent` is not `agent`.** `agent` is strict (an unknown id is an
  error); `preferred_agent` is soft, and `agent` wins when both are sent. A
  preferred agent other than the chain head is an explicit choice
  (`fallback = false`); the head itself keeps `fallback = true`. A valid
  preferred agent also works when the chatter chain cannot resolve; in that
  case it is an explicit choice with `fallback = false`.
- Persona and implementers are set before the single save and the dirty flags
  stay false: the new seat's briefing already carries them.

## Chat list status is derived, display-only triage

`src/chat_status.rs` gives every `TalkListView` row a `chat_status`
(`kind`, short `reason`, `owner_count`, optional `link`). `Inventory::collect`
reads the evidence once: native inquiries with a live `Decision`
(`AwaitingOwner` = owner; `Queued` / `InProgress` / `RetryNeeded` = waiting /
working-if-the-task-runs / attention; `Resolved` and archived never count),
still-open legacy `land-approval` questions not mirrored by a native
`question:<id>` inquiry, and task state through `Task::chat`, then
`filed_by_chat`, then `origin_chat`. A decision whose `repo` no longer matches
its task (a superseded assignment) is skipped; items are counted by id, so
several tasks or decisions aggregate once each. `derive` is pure, precedence:
needs owner, attention, working, waiting, unknown (unattributable unreadable
inquiry), closed, completed, idle. A goal contributes only through its saved
state (`Owner` = owner, `Paused` = attention, `Runnable` = waiting); a bare or
`Waiting` goal and a `Done` task alone are never activity or approval.

- **Cheap.** The inventory is cached in `SharedMonitor::chat_inventory` keyed by
  the monitor's queue, question, decision and loop revisions; per-row work is a
  map lookup. No forge call, agent call or transcript read. The parsed row cache
  keeps only the goal counts.
- **Refresh.** `app.js` reloads the Chat list whenever queue, question or
  decision revisions move, not only `talks_rev`.
- **Needs owner filter.** `page_ids` lists a chat owing a decision with the open
  ones even when closed, so the client filter over loaded rows never depends on
  walking closed history for decisions. Closed goal headers are bounded reads;
  older layouts with goals after turns are classified when their row is loaded.
  Selecting Needs owner automatically enumerates history through the existing
  paginated row endpoint, not through transcript requests or a cold header scan.
  The ordinary unfiltered initial list remains bounded.
- **Display only.** Nothing here approves, resolves or controls anything; the
  link is a plain route (`#/decisions`, `#/tasks/<id>`), a sibling of the card.

## Chat implementer count changes a command, not a tone

`Talk::implementers` (1..=3, `#[serde(default)]` to 1 = Solo, `talk::SCHEMA`
unchanged) only changes which filing command the briefing teaches:
`--solo` for 1, `--implementers N` (never with `--solo`) otherwise, built in
`talk::briefing_for` at all three places the briefing names it. It follows the
persona's dirty-flag style (`implementers_dirty`, a `# Task filing update`
prefix, cleared only after a successful turn); a turn with no resumable session
re-sends the policy whenever it is not Solo. Enforcement is the prompt only;
`POST /api/talks/{id}/implementers` validates 1..=3 and the *conversation's*
repo config (`talk::check_implementers`), so `--repo` pointing elsewhere is
checked only when the task runs.

`src/main.rs::resolve_repo` also resolves chat filing's short `--repo` names.
`[repos] auto_clone` defaults to false; when enabled, only a validated explicit
`owner/repo` with no local match is confirmed by `gh` and cloned into the first
root's GitHub layout, using literal `clone_command` argv (default: `gh repo clone`).
Local ambiguity still fails, bare names and stats never clone, and repository
config continues to come from the remote base commit.

## Attention reports use the task-decision chat transport

`src/notices.rs` is a durable outbox for facts, never an owner decision.
`notice_delivery::sweep` runs after task decision and completion reconciliation,
before `chat_notify::start_turns` / `consult::drain_turns`. Producers record
facts in the outbox; they do not execute external commands.

- Reuse `task_chat::destination`: reserve `Task::chat` under the task lock,
  release it before any talk operation, prefer the existing chat, reopen closed
  chats. Creation uses the chatter chain, default persona and Solo.
- A run with no queue task uses `notice-run-<full-run-id>`. True global reports
  use `notice-operations`, one persistent conversation per home. Its first
  creation saves the daemon repo context; `begin_with_id` serializes creation.
- Keys are kind + subject, never prose. `Notice::raise_again` alone decides
  whether to start another chat delivery generation: newer cause
  or severity rise, never wording changes. Stamp cause starts with `since`
  (task held_at, run pass started_at), rather than poll time. For legacy records
  without `since`, a cause starting after the saved `last_at` is new.
- The talk saves `notice:<stable-id>:<delivery-id>:<generation>` with its automatic
  draft, then the outbox saves the receipt. The persisted delivery id distinguishes
  recurrences after history pruning; legacy records retain their old receipt key.
  Retries cannot spend a second turn. Queue
  all drafts before starting talks so reports per conversation coalesce.
  Unsent owner drafts are never started by a report.
- Recheck current task/run state before delivery. Released holds, replaced runs
  and runs positively observed to have moved on are read without delivery.
  Read errors defer; a terminal run alone never clears a release-bump failure.
  Covers/covered_by retain kind and cause-time matching, including questions
  retired after task-chat delivery only when the notice already records that
  question in covered_by, and posted task completion receipts. A delivered
  question alone cannot cover a later unrelated failure in the same run pass.
  Release-watch supplies a separate cause identity (phase plus head/check or
  release progress); material state transitions advance delivery without using
  message prose as a key.
- Legacy unread history follows the same checks. Read/dismissed history never
  replays. Pending unread deliveries are exempt from the 200-record history cap.
- Automatic reports use a fixed English heading, scrubbed/defused/clipped facts,
  full task/run IDs, state and PR. The briefing permits investigation and summary;
  only an owner's request authorizes supported `magi task control` actions.
- The historical `notifications` directory is internal. It has no list,
  read or dismiss API. `decisions_rev` tracks task inquiries and their
  migration records independently of attention report delivery.

## Telling the chat how a task it filed ended

`src/chat_notify.rs`. A chat is single-turn: it speaks only when the owner
writes, so "I will tell you when it finishes" cannot be kept by the agent.
magi keeps it. When a task the chat filed itself (`Task::filed_by_chat`:
`Source::Agent` with `queue::CHAT_NODE`, `run` = the talk id; an inherited
`origin_chat` on a follow-up does **not** count) is `Done`, `Held` or
`Blocked`, a fixed English notice (`prompt::chat_task_notice`, heading
`CHAT_TASK_NOTICE_HEADING`) is queued as a draft of that talk and the talk's
own turn machinery runs it. No new seat, no new waiter, never a fresh agent.

- **A reconciler, not a hook.** `chat_notify::sweep` runs on every
  `daemon::poll` tick beside `resolve_blockers`, so `magi task done`, the web
  Hold button, `hold_machine` and a restart are all covered the same way.
  `Failed` is the loop's retry state and `Queued` / `Running` / `Parked` are
  intermediate: none notifies. The last failed attempt becomes `Held`, which does.
- **Once.** `Task::chat_notice` (`queue::SCHEMA` 13, `#[serde(default)]`)
  records the key of the last state reported or skipped
  (`Task::chat_notice_key`: held by `held_at`, blocked by what it waits on,
  done once per task, including legacy `done#N` records). A release or requeue
  does not clear it; a new hold or block cause has a new key.
  `Queue::put_unlocked` never rewinds a newer record. Records below schema 13
  are not notified, so an upgrade does not replay history.
- **Two writes, one idempotent.** Lock order is task, then talk: `sweep` runs
  inside `Queue::modify`, calls `talk::queue_once_matching`, which saves the
  draft and the key in `Talk::notified` in one write, then the task record is
  saved. A
  crash between them is repaired by the next sweep (the key is found, nothing
  is queued twice). `Talk::notified` is never pruned by a drain or a close,
  and recognizes the same task's legacy completion keys even after an
  intervening hold notice.
- **Closed or deleted is skipped** (`ChatNoticeOutcome::Skipped`, recorded so
  it is not retried), never reopened - unlike `consult::begin`. A transient I/O
  error records nothing and the next tick retries.
- **Completion also reaches the linked task chat.** A `Done` task not filed by a
  chat (human, issue) is reported when its latest `Complete`
  `CompletionEvent::schema` is at least 30 (`queue::SCHEMA` 30; stamped by the
  transition, never by load/save, so an upgrade replays no history and a
  reopened-then-completed task reports again under a new `done:<occurrence>`).
  Recipients for a completion key are the filing chat plus `Task::chat`,
  deduplicated; each chat's own semantic receipt makes a retry a no-op, and the
  task-level key is recorded only once every recipient was served or skipped.
  With no chat, `sweep` reserves `task-<id>` through `task_chat::destination`
  outside the task lock. All shared task destinations persist
  `Task::chat_reservation` (`Pending`, then `Established`) so an interrupted
  decision or attention chat creation is also retried before acknowledging completion.
  `[talk] completion_chat = false` skips these reports even with an existing link.
  A missing chat file is a deletion (skipped, never recreated); any other load
  error is retried. The
  chat's own tasks panel is labelled "Linked tasks", not "Filed from here".
  Chat deletion leaves a durable marker under the talk lock; pending completion
  reservations respect it even before establishment is saved. Completion
  reservations bypass inherited routing when no link exists; decision and
  attention destinations retain their own recreation policy.
- **Starting the turn.** `chat_notify::start_turns` reserves a detached Chat
  worker for notification-only pending input. The worker takes the talk's
  cross-process turn lease and retains its existing seat/session. An operator's
  unsent or recovered draft is never started by an automatic notice.
  Chats created with the scheduler's explicit `--config` persist its absolute
  path in the creation write. All later turns and roster lookups use the chat's
  own configuration; existing repository-configured chats remain unchanged.
- **Scheduler replacement cancels nothing.** Already-reserved Chat jobs continue;
  later service ticks use the replacement generation. Explicit parking still
  suppresses new automatic starts.
- **The notice is not the owner's word.** It is automatic data: the chat
  briefing tells the agent never to treat it as an owner request.
- **`magi talk post <talk-id> <message>`** appends an agent turn
  (`Turn::posted_by` = the posting run) without a draft, a lease or a turn.
  `chat_notify::authorize_post`: `MAGI_RUN` and `MAGI_NODE` must both be set,
  the node may not be `chat`, and the run must belong to a task whose own
  source is that talk. It writes under `Talks::guard` onto the freshest
  record; `talk::turn`'s tail keeps posts that landed while the CLI ran, and
  the next resumed turn carries them as a `# Posted by a task` block. A codex
  implementer runs unsandboxed (see "codex is the only seat whose read-only
  mode is enforced"), so it reaches the talks store like a claude seat does.
- **Known noise.** A `Blocked` task is reported again whenever its blockers or
  reason change (conductor block, unblock, block again).
- The briefing (`talk::briefing_for`) tells the chat that filed tasks report
  back; `Talk::notified` and `Turn::posted_by` are `#[serde(default)]`,
  `talk::SCHEMA` is unchanged.

## The chat controls tasks and runs directly

`src/chat_control.rs`, `magi task control resume|recover-base|hold|release|retry|rerun-checks|decide|abandon`.
`recover-base` alone bridges an explicit standing-chat exhaustion recovery to
`Runner::authorize_base_recovery_request`; `src/base_recovery_control.rs` owns
request receipts and the exact-run queue marker. Keep its owner/execution locks
through authorization and queue publication. Ordinary resume never grants a new
base interval. Persisted decision actions carry the exact stop and episode and
must agree with the eligible and routed task owner.
It adds who-may-ask and what-about, nothing else: every effect reuses an
existing transition (`resume::pin_queued`, extracted from the daemon's
`ResumeRun` branch; `Task::hold_manual`; `Task::release_operator`;
`Task::edit`; `daemon::rerun_checks_once`, extracted from `RerunChecks`;
`driver::abandon_proven_dead`). Do not reimplement them here.

- **Authorization.** `MAGI_NODE=chat` and `MAGI_RUN` equal to an open talk id
  (`chat_control::authorize`). Targets resolve normally: any task id, not only
  the tasks this chat filed, since the owner may direct any work from a chat.
  Execution commands need a full run id. An open consultation does not block
  these commands.
- **Resume queues, never starts.** It pins the task (`OperatorResume`, no question) and the loop resumes under the execution lease.
  Question なしの再送では同じ run の既存 pin を維持し、履歴を増やさない。
  `resume_override.question_id` は空文字列とし、架空の Question ID を記録しない。
  Only the task's latest run can be resumed.
- **Retry** is `Task::edit` plus `release_operator("chat")` in one save; the
  accounting is `release`'s (attempts restart, runs/passes/resumption history
  stay). Only queued or held tasks, as `edit` allows.
- **Rerun** は `--request <id> --head <sha> --workflow <id>` を受け取り、
  `chat-controls/<talk>/<request>.json` に受付を記録する。ledger の識別子は
  `chat:<talk>:<request>`。同一 ID の別操作への使い回しと結果不明時の再送を拒否し、
  共通遷移で head・workflow の一致を再確認する。
- **Abandon** needs only the owner's request (no phrase): the shared Dead-only
  judge (`driver::abandon_proven_dead`) runs under the owner lock, and a Live
  or Unknown driver is refused.
- **Transport.** 通常のチャットは既存の sandbox・network・cwd を維持し、
  queue / questions / choice-actions / run / transcript への書き込み権限を追加しない。
  `chat_control::bridge` が型付き操作だけをランチャーへ渡す。Unix は識別情報を
  検証した継承 FD と capability 認証付き Unix socket、Windows は認証付き named
  pipe を使う。backend 本体への FD 継承だけでは通常ツール子プロセスへ届かない。
  sandbox が socket を拒否する場合は検証済み FD が必要で、権限を追加しない。
  ランチャーは起動時の talk と home を固定し、要求ごとに open と既存遷移の条件を
  検証する。任意コマンド、パス、別の talk は要求できない。merge 承認は `decide`
  で回答として記録し、既存の land 処理が保存済み head に対して実行する。
  FD のフレームは未リンク lock FD の POSIX process lock、両経路の操作全体は
  同じ launcher lock で直列化し、request ID で応答を照合する。socket は認証 ACK
  の後だけ操作を送る。送信後の切断は結果不明で、自動再送・ローカル実行をしない。
  準備失敗は会話を止めないが、再割り当てと base recovery は認証を必須とする。
  完了・中断・fallback は通信路を破棄し、同じ会話の次ターンで新しい能力を渡す。
  detached worker / watcher / setup へは環境変数と検証済み FD を継承させない。
  両経路が使えない場合は launcher/backend の基盤障害として報告する。会話の
  開き直しは修復策ではない。詳細と復旧手順は `docs/seat-write-scope.md` を参照。
  CLI を席の外から実行する場合も、従来どおり chat / open talk の認可が必要。
- **Answers.** A chat seat's `magi answer --reply` / `--reply-other`
  (`MAGI_NODE=chat`) is sent as `Operation::Answer` / `Operation::ReplyOther`
  through the same `chat_control::dispatch` (bridge, or the local route with
  the same Unavailable + `MAGI_ALLOW_WRITE=1` fallback), and the launcher
  records it with the terminal's own `ask::record_answer` /
  `consult::reply_other`, an obsolete approval's run-record dismissal
  included. So a read-only chat answers without any write grant; an open
  question or consultation never widens a turn's access. Terminal, deputy
  and other seats write directly. `--say` stays direct.
- `Operation::AddImmediate` is separate from `Operation::Add` / `Filing`
  (ordinary `Filing` has no `immediate` flag) and is strictly bridge-only, with
  no `MAGI_ALLOW_WRITE` local fallback. `src/immediate_filing_control.rs`
  verifies `Source::Input { turn }`, explicit `Sender::Operator` provenance with
  `owner_send_boundary`, no external or undated messages, no superseded operator
  turn, and durable `OwnerBinding` for `talk_external` CLI turns. It persists a
  two-phase locked receipt under `<home>/immediate-filing-controls/<talk>/<request>.json`
  with a pre-allocated task id, canonical repository, and attachment SHA-256
  digests, runs launcher-side duplicate screening after receipt lookup so exact
  replays never self-collide, and reconciles interrupted `prepared` receipts to
  the exact reserved task id.
- `Operation::SetImmediate` (`magi task immediate <id> [--clear] --request <id>`)
  is likewise bridge-only and reuses `verify_owner_occurrence`. It resolves the
  task globally, takes the task claim, requires `queued`/`held`, and persists a
  receipt under `<home>/immediate-set-controls/<talk>/<request>.json` bound to
  the owner occurrence, full task id and value. A `prepared` receipt is never
  promoted by inspecting the task (a later owner clear would be undone), so an
  interrupted request fails closed; request ids are not shared with filing.
- The Question system is untouched and keeps working in parallel.

## An omp chat is a resident RPC session

`src/omp_rpc.rs`. A chat turn (`queue::CHAT_NODE`) whose agent is
`kind = "omp"` runs `omp --mode rpc` instead of one `omp -p` call
(`agent::omp_rpc_turn`), and that process stays with the conversation after
the turn for ordinary discussion: it is a resident session (`omp_rpc::Resident`).
Other kinds, external chat and title generation keep print mode. Correlated CLI
owner submissions, goal wakes and authorized edits use non-resident RPC so
their invocation ends when the turn settles.

- **One worker, one lease, one process.** The chat worker that started the
  turn keeps its turn lease while the session stays. A message sent meanwhile
  takes the existing busy path (queued draft plus a reserved worker); the
  session promotes the draft within a tick and the reserved worker finds
  nothing pending and exits.
- **Answers land as the agent gives them.** Every `prompt_result` and every
  `session_settled` with a new answer calls `Resident::publish`
  (`talk::publish_answer`), which appends a persona turn and refreshes the
  title. An answer the agent gives on its own, after a background job woke it,
  reaches the chat the same way. The final write-back adds a reply only for a
  failure, a stop, or answers the store refused.
- **When it leaves.** Idle for `talk::RESIDENT_IDLE` (30 minutes), past 90 %
  of `[graph] timeout_talk` (it takes no new work then and leaves when idle),
  on a Stop while idle, or once the conversation is closed or deleted
  (`Poll::Exit`). The next message then starts a new process that resumes the
  same omp session. Agent, persona and implementer changes first ask an idle
  session to leave (`Ui::leave_resident`) so they can take the lease.
  CLI submissions likewise ask an idle session to leave without aborting any
  work that wakes meanwhile, then wait for its lease and worker to finish
  before admitting the correlated request.
- **Thinking means working.** `live.json` carries `busy` and `resident`.
  `talk::resident_idle` (resident and not busy) makes `Ui::is_thinking`, the
  list row and `chat_status` treat the conversation as idle although the
  lease and the worker job remain. The idle snapshot is written before the
  answer, so a reader that sees the reply never sees a busy session.
- **Same seat, same extraction.** Session isolation and `--resume` are
  unchanged. The driver appends the frames `agent::extract` reads
  (`message_end`, `turn_end`, `agent_end`, `tool_execution_start`) to the
  stdout log behind a `{"type":"session"}` line built from `get_state`, so
  `<stem>.out` reads like a print-mode stream. A prompt error goes to stderr;
  without an answer it makes the turn unusable, and a 429 / usage-limit /
  credential error becomes a `Quota` so the chatter chain falls back.
- **Live reply.** The driver writes `<talk>.artifacts/live.json`
  (`omp_rpc::Live`: text so far, the running tool, steered count, busy) at
  once and then at most every 500 ms, and deletes it the moment it stops
  taking commands; `GET /api/talks/{id}/live` serves it (204 when absent) and
  the web Chat polls it once a second while a turn runs. A failed live poll
  never counts toward the unreachable banner. The driver is a future of
  `agent::invoke`, never a spawned task, so a timeout or a cancelled caller
  drops it with omp's pipes.
- **Input and provenance.** Every tick, `talk::steer_input` checks the talk
  record (only when its mtime moved), and under the publication fence
  snapshots pending input. A separate delivery fence refuses draft edits and
  clears until RPC admission or transport failure; appends remain allowed.
  Only acknowledged input is promoted, consuming exactly the delivered prefix.
  A pending `/apply` request — or, when `allow_write` is true and
  `write_confirmation = "operator"`, a pending single explicit operator message —
  makes the session leave without consuming the draft. `/apply` retains this
  behavior even when `allow_write` is false. An authorized edit starts a
  separate non-resident invocation and admits no further input.
  While the agent works, input is a `prompt` with `streamingBehavior` `steer`
  (owner input) or `followUp` (notice-only), owner input joins only a run
  whose control source is an owner input, and its admission advances that
  source to its transcript index. An idle session starts a new run for any
  input, and the run takes the input's own provenance, as a fresh turn would:
  owner input becomes `Source::Input`, a notice `Source::Automatic` captured
  by `standing::capture`, with the standing briefing appended when standing
  authorization is on. Authenticated requests snapshot the source
  individually. Once anything was steered or published, or the turn was
  stopped, a failure does not fall back to the next chatter.
- **Stop.** `POST /api/talks/{id}/stop` writes `<talk>.artifacts/stop` only
  while `live.json` exists and the chat is thinking (409 otherwise). While the
  agent works the driver sends `abort` and ends as soon as its prompts
  answered, without waiting for background work; the reply notes the stop,
  which is not a failure. A stop that reaches an idle resident session only
  ends the residency. `talk::turn` removes a stale stop file before it starts.
  The Stop button shows only while the snapshot says `busy`.
- **The briefing is short on purpose.** `talk::briefing_for` describes the
  confirmation policy and names the magi CLI, not the current write grant. It
  carries no follow-through rules, watch protocol or promise checks; durable
  goals reach the prompt only when the conversation has any. Inputs a
  resident session takes later carry no completion-notice evidence refresh:
  the agent reads task and run state itself.

`magi talk watch` is gone, including delivery of watches registered before
it was removed: background work finishes inside the resident session.
Goals saved earlier may still list watch ids; new `--watch` links are refused.
Old transcripts still render their watch reports (`prompt::chat_watch_report`).

## Handing a question to the chat it came from

`src/consult.rs`. A task filed by the standing chat (`Source::Agent` with
`queue::CHAT_NODE`, `run` = the talk id) can raise a question the owner would
rather talk through there. `POST /api/questions/{id}/consult` and `magi answer
<id> --ask-chat` queue the question (id, summary, detail, choices, instructions
from `prompt::chat_consult`) as a draft of that talk; the chat agent answers it
with `magi answer` or puts the decision points to the owner in the chat.

- **One judge.** `consult::origin_talk` is the only place that decides a
  question has a chat to ask (open question, task from a chat, existing
  talk, and never `bump::NOTICE_NODE`). Closed talks can be reopened. Merge
  approvals can be consulted; silence is a hold. The chat records the owner's
  decision with `magi answer <id> --reply <choice>`, merge included; delivery
  itself decides nothing.
  `QuestionView::can_consult_chat` records eligibility. Navigation uses
  `consult::associated_talk` / `associated_talk_with_watches` separately:
  `Question::run_names_task()` distinguishes exact task ids from run ids;
  association also treats `reconcile::NODE` + `reconcile::SEAT` questions
  as task references (review-start divergence is filed under the task id);
  release-watch records naming the question supply typed `run` / `held_task`
  links only when exactly one record matches; ambiguous watch links are ignored.
  Conflicting resolved owners suppress navigation. Follow-up ancestry
  uses `chat_talk_of`. Both web origin paths preload the same links once per
  request, skipping watch-store reads unless a `bump::NOTICE_NODE` question
  with seat `release-watch` is present. `origin_chat` enables "Open chat"
  ("Open chat (closed)" for a closed talk); a physically missing talk has no
  button. These extra links
  never expand consultation eligibility or change `daemon::task_of_question`.
- **Never a choice.** Nothing is added to `Question::choices` and
  `Question::answer` is untouched. The question stays `Open`; `Question::consult`
  (`ask::SCHEMA` 6, `#[serde(default)]`) only records that the chat was asked, so
  a second tap is a no-op. Written through `Questions::update`.
- **The talk-turn gate is cross-process.** `Ui::talk_turns` (in-process, source of the 409 / queued / busy responses) is layered with an on-disk lease, `<talks>/<id>.turn` (`Talks::claim_turn` -> `talk::TurnLease`; not a `*.json`, so `list` ignores it and `revision` skips it). Content `{token, pid, beat_at}`; held means a beat within `talk::TURN_LEASE_TTL` (90 s), no pid checks. Acquire is `create_new`; a stale or unreadable lease is replaced only under a short-lived exclusive `<id>.turn.lock` (aged out after 10 s), so one taker wins. Release / beat only act while the file still carries the guard's own token. The web claim inserts into `live` first, then takes the lease, and undoes the insert if the lease is refused; `is_thinking` is `live` or `Talks::turn_held`. `talk::respond` and `talk::say` take a `&TurnLease` for that talk (checked against the talk's id) and run the turn inside `TurnLease::beating` every `talk::TURN_BEAT` (20 s), no extra task, so a starter without a lease does not compile; `turn` stays private. A crashed turn leaves the talk busy for up to 90 s. `magi answer --ask-chat` (`consult::start_turn`) takes the lease *before* `consult::begin`, then drains the draft and runs the turn synchronously; a lease held elsewhere is reported (`Started::Busy`, non-zero exit) and leaves no consult record or draft. `say` against a lease held by another process answers 409 (`TalkTurnStart::Foreign`) rather than queueing, since no local drain loop would ever answer that draft. Every change to an existing lease (takeover, beat, release) happens under the `.turn.lock`, new leases are published by hard-linking a complete file, and a beat that finds the lease taken over stops the turn. Publication (`publish_exclusive`) is `hard_link` first; only an *unsupported* error falls back to an exclusive `create_new` of the path itself, written through that handle (never a `rename` over it), and `lease_blocks` treats an empty file younger than 10 s as held. Removing a lock is `remove_if_carries` (rename aside, verify, restore exclusively), used by both `TurnLock::take` and its `Drop`; no path-only compare-and-unlink exists, so a fourth party publishing during the microseconds the file is aside can still overlap with the displaced holder until TTL (warned). A guard releases the on-disk lease before the in-process slot.
- **Consultation activity is persisted separately from question resolution.**
  Answered/abandoned questions and questions with `consult_outcome` are no
  longer active consultations. `magi answer --reply-other` saves the owner's
  alternative as a note and ends consultation without changing
  `Question::answer`, Open status, choice actions or waiter. A consultation
  adds no restriction to the chat: the same turn can investigate, answer and
  run `magi task` commands for the owner.

- **No new seat, no new waiter.** The text goes in through `talk::queue`, and
  the talk's own turn gate and session run it. The web route starts the drain
  when the turn slot is free; the CLI takes the lease and runs the turn itself
  (or reports that another process holds it). The question's `answer_timeout` is not extended.

## Operator chat avatar

The operator avatar is display only and has no configuration. Its dedicated
`assets/ui/avatars/operator.svg` is served at `/avatars/operator.svg` with the
same policy as built-in persona SVGs. `TalkView.operator_avatar` carries its
fingerprinted URL for both saved and optimistic turns. It is not a persona and
must not be added to the persona roster or briefing.

## Completion reports refresh evidence before speaking

`chat_notify::sweep` queues the automatic notice together with its structured
`CompletionReference` in the same talk write as the deduplication key. The sweep
stays local and synchronous. `talk::turn` refreshes task/run ownership, the latest
run, open questions and a bounded read-only PR observation before constructing
any fresh, resumed or fallback prompt; it holds no store lock during the lookup.
Saved PR state is historical, and a failed forge lookup never proves an open PR.
Reports distinguish execution, PR creation, approval and merge; post-merge release
actions and incomplete verification stay visible. Automatic events authorize
reporting and read-only investigation, never new tasks or repository edits.

## Automatic chat notification display is separate from agent input

`Message.body` remains the authoritative input for conversation resumption,
including provenance explanations and agent directives. `Message.display` is an
optional notification-time snapshot generated with the same scrubbing and bounds
as that input, saved under the same lock as the draft, completion reference and
deduplication key. Never rebuild it from current task or watch state.
`TalkView` projects display facts for history, queued sends and saved reply quotes;
new reply excerpts use those facts too. Legacy compatibility requires MAGI sender
provenance or an exact `CompletionReference.notice` match and a complete known
template; unknown bodies and operator prose remain literal. Watched output is
untrusted text in an expandable element; links use the existing safe URL renderer.

`TalkView.turn_messages_md` (turn/message indices, including one slot for legacy
turns) and `pending_messages_md` are transient Markdown ASTs for normalized MAGI
sends. Parse `NoticeDisplay.facts`, never completion agent input or watched output.
Other MAGI bodies may use Markdown unless they are an unrecognized completion
template. Operator sends stay literal. Chat uses the shared Markdown DOM
renderer, with literal fallback when an AST is absent.

Consultations also save `prompt::chat_consult_display` through
`talk::queue_magi_display`: question facts and choices only, without the answer,
merge or posting directives in `chat_consult`. Older MAGI consultations without a
snapshot get a generic display placeholder rather than reconstructing mutable
question state or guessing the boundary within arbitrary question detail.

## Web avatar overrides

The web settings avatar editor stores display-only machine-wide overrides under
`ui.home/avatars`: `operator.data` and `personas/<hex ID chunks>/icon.data`.
Persona IDs are UTF-8 encoded as reversible hex directory components, never
sanitized filenames; overrides apply to that ID across repositories and existing
conversations. The MAGI sender remains separate at `ui.home/magi-icon.data`, even
when a persona has ID `magi`. Do not copy overrides into persona prompts or talk
records. Precedence: uploaded override, explicit built-in reset, then the existing
`[[talk.personas]].icon` resolution and built-in fallback. “Use configuration”
removes the override, while “Reset to built-in” deliberately bypasses configured
images. Settings uploads accept raster data URIs only; configured absolute and
`~/` image paths keep their established behavior. Avatar URLs include override
fingerprints and responses use `no-cache`; refresh conversation views and cached
persona choices after edits. Orphaned saved persona IDs remain editable.

## Automatic chat delivery receipts

Automatic attention (`notice_delivery`), task decisions (`task_chat`) and task
outcomes (`chat_notify`) share `notice_semantics` and
`talk::queue_semantic_notice`. Compare confirmed task/run failure evidence,
execution pass, state, target head and required decision; source IDs, delivery
generations and generic timestamps are not new evidence. Unknown causes retain
their literal evidence. Structured decision context supersedes explanatory
wording, while choices, effects and merge targets remain significant.
A decision covers its underlying failure report; a failure report does not
cover an unpresented decision.

Under `Talks::guard`, reread the talk and persist transport keys, semantic
receipts, pending content and any reopen together. A semantic duplicate still
acknowledges its source and decision routing but neither appends content nor
reopens the chat. Receipts survive drains, closes and restarts and are never
count-pruned. Conductor resumption concerns with no verified new blocker or
state change remain notice history without waking a chat. These receipts never
resolve questions, change holds or authorize work. Owner input and explicitly
requested updates/watches bypass semantic suppression.

## Chat search navigation evidence

`src/web.rs::chat_text_key` and `assets/ui/app.js::chatTextKey` must use the
same fingerprint: FNV-1a with 32-bit wrapping over Unicode scalar values,
formatted as eight lowercase hex digits plus `:` and the scalar count. Search
message URLs carry this fingerprint and the turn timestamp to detect shifted
transcript indices without putting message bodies in browser history. This is
navigation evidence, not an authentication or integrity check. Search leaves
must mirror the UI's message rows (`messages` when present, otherwise the turn).

## Durable chat goals

`chat_goal` retains multiple owner-authorized requests on `Talk`, separate from
conversation openness, task completion and CLI activity. Only the launcher's
actual owner input can establish or broaden a goal; automatic reports, external
submissions and goal wakes are data, not fresh consent. The authenticated control
bridge captures launcher-owned provenance before spawning its server, snapshots
it on request receipt, and fences stopped/stale goal generations again at effect admission. Keep existing control receipts,
merge head binding and sandbox grants; goals are not another effect executor.

`chat_goal_runtime` observes task/run/watch and bounded PR evidence, reserving
finite `chat_worker` jobs only for changed evidence. Its independent reserved
input never drains unsent/recovered drafts. Waiting goals can be observed while
an ordinary resident chat is idle; a runnable wake requests non-aborting
handoff and waits for the worker and lease to leave. Goal wakes themselves
are finite RPC turns. Persist started generations before invoking; an
interrupted uncertain turn pauses rather than replaying an effect. A separately reserved finite
`daemon-service` (`chat-goals`) performs external observations off the scheduler's
admission loop. Reconciliation checks at most eight oldest goals per service
pass, at least sixty seconds apart per goal, with thirty-two automatic turns
and 240 evidence probes per accepted authorization. Every associated task/run/watch
is observed; completion never uses a truncated prefix. Refresh every distinct
associated PR once per lap with a timed lookup and associate its result with all
referring runs, rather than repeatedly querying a fixed prefix. Unknown evidence
stays unknown and owner-wait/stopped goals do not auto-reactivate.

Completion is machine-observed, never inferred from assistant prose, a task flag
or PR creation. Landing requires fresh confirmed merge of the recorded head.
The existing Chat task-progress strip adds purpose, state and current step/wait,
with a validated Run or Task link; detailed execution remains on Run.

## Standing chat recovery

`[talk] standing_authorization` defaults off and is read only from the machine
layer, independently of repository templates and their variables. It supersedes
“automatic reports authorize nothing” only for the recovery allowlist in
`chat_control::standing`. Reports and watched output remain data. A launcher
scope binds the actual automatic input to current stops on chat-filed tasks,
tasks whose own chat (`Task::chat`) is this conversation, or tasks in active
goals; watch results require a goal link. Check the same scope again under the
task claim, and retain the existing goal-generation fence.
`chat_control::standing::owns` is the single ownership test (filed by the chat or
`Task::chat`); `Task::chat` is written only by `task_chat::destination` and kept by
`Queue::put_unlocked`, never from agent input, so no agent can enrol a chat.

Use the producer's semantic stop identity. A new execution pass may deliver
another report, but it does not renew a spent cause. The task-wide reservation in
`standing-actions` is written before dispatch; interrupted or uncertain effects
are never replayed. The additive `Talk::standing_actions` record binds a MAGI
transcript entry to the operation, evidence and outcome. Do not turn standing
resume into an operator release or manufacture owner input for a standing goal.
Landing decisions, manual holds, abandonment, replacement, reassignment, force
and configuration remain outside the allowlist. No sandbox grants change.

Two rules keep the setting additive. A goal the owner established
(`Goal::owner_input` non-empty) keeps its own authority on a wake:
`standing::capture` leaves that turn as `Source::Goal`, and only a goal
registered under this setting is confined to the allowlist (with the setting
off, such a goal's wake is refused by `admit_goal_operation`). And a goal
establish/update is audited but neither needs nor spends the per-cause
reservation; the chat registers the goal first, because the report stops
matching once the recovery moves the task.

## Deleted-worktree chat recovery

`src/talk_cwd.rs`. `Talk::repo` remains the historical repository path and
control scope; `Talk::repo_identity` (`RepoIdentity`: canonical
`git_common_dir`, optional `canonical_checkout`, root commit and filesystem
creation times of the common directory and object store to detect replacement
even by a clone sharing history; `#[serde(default)]`, `talk::SCHEMA` unchanged)
and `Talk::cwd_recovery` (`CwdRecovery`,
`#[serde(default)]`) separate execution working directory resolution from
repository affiliation.

- **Capture and backfill.** `talk::begin_with_id` inspects the checkout
  read-only (`git --no-optional-locks` with inherited `GIT_*` checkout/config
  overrides stripped) and persists `repo_identity`. Existing legacy chats
  backfill `repo_identity` on live turns. When `talk.repo` exists and no
  saved identity is present, config discovery takes a zero-subprocess fast
  path; list endpoints (`talk_rows`) never probe Git or scan legacy metadata.
- **Single resolver (`talk_cwd::resolve`).** When `talk.repo` exists and is a
  directory, a saved `repo_identity` verifies the same `git_common_dir`
  and original linked-worktree registration (admin path, creation times and
  filesystem file IDs). Branch changes within the same registration remain
  valid; a recreated registration requires a new conversation. When `talk.repo`
  is missing (`NotFound`),
  saved identity or unambiguous legacy metadata resolves only the repository's
  verified main non-bare checkout (`absolute-git-dir == git-common-dir`,
  non-bare, non-prunable, not `repo_clone::acquisition_incomplete`).
- **Legacy recovery is strictly evidence-based.** When `repo_identity` is
  absent, recovery collects `git_common_dir` proofs from associated tasks and
  runs (exact `ForeignCheckout.path` and recorded Git administration path,
  `synced_head` commit match, and repository creation predating the run;
  alternatively, a retained candidate with exact Git registration, branch and
  pinned base, whose repository predates the run and whose administration
  predates the first successful preparation/review-only start event).
  Exact unpruned `<common>/worktrees/*/gitdir` path matches also provide
  direct evidence only if the registration and its `gitdir` file existed
  by the chat's creation (or the run's creation for original run paths).
  Recovery requires a persistable filesystem incarnation
  before reporting success. Legacy task destinations must
  match the exact task's chat and repository, have no reassignment history,
  and every recorded run must identify the same repository and task.
  Only the pre-reservation completion policy lookup may use an unlinked task's
  own repository evidence; actual chat creation still requires its reservation.
  Task config lookup may use the durable identity of an existing linked chat
  only when its saved repository path matches the task's.
  Name or remote URL matches are never used. Zero matches, multiple conflicting repositories,
  inaccessible directories, bare repositories, incomplete clones and replaced
  checkouts fail closed with an explicit actionable error.
- **Explicit session migration.** `SeatState::session_cwd` (`#[serde(default)]`)
  records where a CLI session was established (legacy seats conservatively
  assume `talk.repo`). Same cwd resumes the existing seat; an incompatible
  cwd migrates to a fresh session for the same agent with a `# Session
  continuity notice` marking prior turns as historical context only (never
  replaying earlier owner messages, `/apply` confirmations or approvals). A
  launch failure before any answer is saved restores the previous seat rather
  than discarding it. Recovery metadata and a one-time transcript notice are
  saved atomically under `Talks::guard` (including inside `publish_answer`).
  A resident `omp --mode rpc` process exits cleanly (`Poll::Exit`) without
  consuming queued drafts if its running cwd disappears or becomes
  incompatible.
- **Scope and diagnostics.** Control scope (`Talk::repo`, `git::same_checkout`,
  explicit `--repo` goal targets) and task landing (validated retained branch
  and head) remain independent of chat cwd recovery. Only chat execution
  paths (agent turns, config discovery preserving `explicit_config` and
  `<remote>/<base>`, title generation, inherited chat merge/reassign/goal
  observation and PR evidence lookups) use the resolved cwd. Both print-mode
  and RPC spawn failures surface executable, resolved path, seat, cwd and the
  underlying OS error chain (`{e:#}`).
  Direct `/apply` changes in a recovered checkout require a new chat.
  Under operator confirmation mode, ordinary recovered turns remain explicitly
  read-only rather than acquiring a write grant or being rejected.
  Automatic goal filing retains the original repository scope.
