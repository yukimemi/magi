# Recovering base synchronization

Synchronization has two counters: `BaseSync.attempts` retains lifetime evidence,
while `base_sync_recovery.episodes` limits active base chasing to four reserved
operations per interval. An operation reserves its slot and immutable starting
HEAD/base SHA before Git runs. No restart refunds or double-counts it. A stopped
conflict, foreign remote divergence, publication failure and movement exhaustion
remain different checkpoints. Resource waits are infrastructure evidence, never
textual conflicts.

## Infrastructure interruptions

Only a stopped pick with unmerged index entries can start a conflict fixer.
`graph.review_rounds` limits actual fixer calls for that pick, including
fallback agents and calls that report a quota or authentication failure.
Staging or continuing an already resolved pick does not spend a call.
起動処理に入る前の資源不足が確定した場合は枠を消費しません。
起動有無が不明な中断や起動後の資源停止は、上限に数えます。
On older runs, a fallback reused its round record. The saved round-start
and handover events attribute those extra calls to their original pick.
If the event history is incomplete, unattributed calls count conservatively
when the active pick has a compatible legacy round.

If Git stops with no unmerged paths, magi checks whether Git rescheduled its
recording exec. When the scratch identity, todo and pick/HEAD records agree,
magi lets Git retry the exec once and continue. It does not restart the rebase
or write the missing HEAD itself: either could lose or misrepresent an earlier
resolution. If the proof or retry fails, the scratch checkout, reservation
and Git diagnostic remain available. Fix the infrastructure problem and
resume the owning run normally. A later explicit task resumption can retry
the verified exec once; restarting the daemon does not renew the retry.
No base-conflict repair grant is needed.

If the initial pick ledger cannot be saved, magi pauses before continuing Git
or calling a fixer. A scratch-local marker created before Git starts lets
ordinary resume finish capturing the ledger after the write problem is fixed.
Magi clears the marker before allowing any fixer to run; it never reconstructs
a missing ledger after that boundary.

保存済みの Git 診断と空の競合パス記録が一致すれば、旧形式でも
記録用 exec の失敗と判定します。通常の再開で同じ実行がキューに指定され、
実行側がタスクの命令、保持された HEAD、作業ツリーを確認できた場合だけ、
元の同期予約を再開します。停止履歴は保持し、同期枠の追加や競合修復の承認は行いません。

A successful synchronization or an actually executed gate/current-head E2E check
records progress. Saving a structured resource stop after progress atomically
records an interruption boundary (including pass ordinal, head and time). Only a
new explicit owning-task resumption after that boundary can open a new four-slot
interval. The boundary and owner generation are consumed once. The latest task,
matching instructions and retained HEAD are checked by the live driver after
fetching the base. No new interval is granted by daemon restart, automatic
resource retry, elapsed idle time, repeated wait records, or repeated resume
requests without new progress followed by an interruption. `Unrecorded` resource
causes and unrecorded pass endings establish no renewal authority.

Actual progress after a wait supersedes its boundary, retaining the old evidence.
A new interval begins with no progress evidence of its own. Synchronization does
not replenish gate-fix, review, or conflict-fixer budgets. Separate repair-budget
grants retain their existing interface and accounting.

## Exhaustion: automatic retry and owner release

An exhausted movement stop (`StopKind::Exhausted`, no resource stop) is retried
by magi itself (`docs/conventions/queue-daemon.md`, "Machine stops retry while
they make progress"): triage requeues the task after a backoff, and dispatch
calls `Runner::authorize_base_recovery` as the daemon requester. That grants a
new four-slot interval under the existing owner lock and execution maintenance
lease, and rejects live/unknown drivers (including descendants), transferred
ownership, non-latest runs, dirty trees and branch/worktree mismatches.
Publication and landing checkpoints retain their own workflow (for exhausted
landing base synchronization on an existing open PR, see
`docs/land-sync-recovery.md`). Conflict, divergence, publication and unknown
stops are never retried this way. Unknown stops, including Windows scratch
preparation failures, have no dedicated recovery; inspect them with
`magi task inspect-base-stop`.

Once the same stop (run, retained head, stopped base tip) recurs three times in
a row, automatic retries stop and the hold names `magi task release <task>`.
Releasing the task (CLI, web, chat or standing release of a machine hold)
queues it again, and that dispatch grants one new interval the same way; the
streak then starts over. A generic resume grants nothing by itself. Standing
reservations saved before this retry existed (`standing-actions/<task>/<cause>/`
without a streak) are not read: standing release is repeatable now, so an
upgrade allows at most one extra action.

A grant is pinned to run, task, immutable stop HEAD, fetched base SHA, task
instruction and active interval. Consumption rechecks these bindings. A moved
base, changed HEAD or changed instruction invalidates the grant and records
why; the next automatic retry inspects the stop again. A pending grant saved
before a crash is consumed, never doubled. The CLI, notices and web report the
actual next action and both interval and lifetime consumption.

Older records migrate conservatively: their lifetime count becomes initial
interval usage; dates and old wait messages grant nothing. Exact historical
`rebase(s)` and current `synchronization(s)` exhaustion diagnostics are recognized.
An exhaustion saved without a structured stop gets no recovery code: magi
neither retries nor grants it, so the owner closes the task.
Existing authorization, attempt and stop evidence remains readable. A pending
approval recorded by an older owner request is consumed like an automatic
grant; an old-format single-attempt approval retains its original one-attempt
limit. No saved task records need manual editing, deletion or replacement.

## Crash recovery and verification

An unfinished operation resumes against its reserved SHA even if main has moved.
The retained branch/worktree and actual Git state are checked before continuation.
A completed rebase can be reconciled by ancestry and patch containment; an
unrecognized HEAD stops for inspection rather than inventing another reservation.
The scratch rebase and conflict-fixer accounting keep their existing recovery
semantics. Resource interruption leaves the reservation pending. A terminal
operation retains its spent slot even when it failed.

After a successful rebase, the winner worktree is synchronized and stale gate
and current-head E2E evidence is archived through the existing verification
history. Old review rounds stay attached to their reviewed heads and continue to
count against review limits; the existing review/catch-up policy still applies.
Current-head E2E and gate checks must execute before delivery; no old gate can
certify a new HEAD. Recovery does not approve merging. Repository coordination,
PR publication leases and head-specific owner merge approval remain required.

A conclusive current-head E2E hold records the synchronized base SHA, not the
tracking ref observed after verification. A later fetch can therefore make
that hold eligible for synchronization again. Only the typed E2E hold is
automatically released on changed evidence; unrelated machine holds retain
their own recovery policy. Explicit `sync-base-only` requests for the retained
run bypass the E2E dispatch hold without authorizing verification or delivery.
If synchronization incorporates a changed base without changing the failed
HEAD, the saved synchronization tip becomes the dispatch baseline. The original
verification base and failure identity stay unchanged; that same base movement
cannot repeatedly release the hold. Independent task holds and conductor
questions retain their own notification and decision semantics.

An already-integrated PR whose closure failed is a separate resumable checkpoint:
resume rechecks integration and public ownership and retries closure without any
new synchronization allowance.

## 停止診断と消費数の表示

次の行動には、現在のエピソード番号、エピソード内の消費数／上限、
生涯の同期回数が一行で表示されます。付与済みなら、保存済みの実行を
再開すると新しい枠が開くことを示します。

停止記録の `unverified_sync` は、同期が成功したHEADについてゲートが
実行される前にbaseが再び進んだことを示します。これは原因を説明する
診断情報であり、新しい同期枠を付与する根拠にはなりません。
検証の進捗と同期の成功は区別して記録し、古い記録に同期の証拠がなければ
この診断は付けません。承認の拒否は `consumed` と `invalidated` の理由を
まとめて記録し、再開後にも拒否理由を確認できます。

A legacy resource stop with a standing scratch rebase can import that operation
once. Migration verifies its saved original HEAD, branch identity and target,
and the retained branch/worktree, then saves a spent reservation against that
saved target. It completes before a separate reservation follows newer main;
no interval renewal or repair-budget grant is inferred from the old wait.

Conflict-resolution validation saves the exact accepted result HEAD on the
matching base-sync reservation before removing scratch evidence. A restart can
accept that exact result even when resolution changed the original patch IDs.
It still checks the retained branch/worktree; a different HEAD does not inherit
this validation.

If Git continuation completed before result validation was saved, reconciliation
revalidates the remaining scratch using the same completion checks. Scratch
repository, branch, original HEAD, current HEAD, clean tree and recorded picks
must match the reserved operation. Validation is saved before cleanup; refused
or incomplete evidence stays intact for inspection and grants no new attempt.

## Verification

Run `RUSTUP_TOOLCHAIN=stable cargo test --locked --lib base_recovery` for the
recovery state-machine and real-Git scratch-rebase scenarios, and
`cargo test --locked --lib an_owner_release_after_the_loop_limit` for the
dispatch grant after an owner release, then the full `cargo make check` gate.
The legacy paused-conflict fixture has no recorded agent outage; it must retain
`RebaseFixRecord::outage = None` when the record gains outage bookkeeping.
