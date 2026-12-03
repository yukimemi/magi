# Granting another repair attempt to a stopped run

`resume` does not replenish an exhausted repair budget. Use an explicit repair
grant after inspecting the owning task, retained winner, current failure and
last pass. The grant queues **that run**, not a replacement implementation or
another task:

```sh
magi task show <task> --json
magi show <run> --json
# Read winner HEAD from its retained worktree and passes[-1].index from the run.
magi task grant-repair <task> --run <run> --kind gate --rounds 1 \
  --head <full-winner-sha> --expect-pass <last-pass-index> \
  --request repair-ticket-1 --reason "One more attempt after inspecting the gate failure"
magi serve
magi task show <task> --json
magi show <run> --json
```

If the task is held by automatic recovery-budget exhaustion, use the same
command with `--kind review` or `--kind gate`. **Do not run `task release`
first.** The explicit grant clears that hold and pins the existing run in the
same write. Until that write succeeds, admission checks do not clear the hold.
The grant does not reset attempts or the automatic recovery budget.
In chat, send the request after the hold is placed. A queued send keeps its
original acceptance time, even if the chat processes it later. Automatic reports
and goal wakes cannot clear the hold. Older records qualify only if the saved
input generation, settled run and pass, and exact diagnostic agree without a
later owner decision. Updating task settings does not discard this evidence.
A matching reason prefix alone is not evidence. The current attempt limit
controls future automatic retries, not admission to repair an existing stop.

`gate` grants repair of an ordinary nonzero gate failure with diagnostic output,
including a failed landing gate. `review` grants repair of the final unfixed
exhausted review's blocking findings or failed E2E. `--rounds` is required and
must be 1 through 3. Budgets that are not exhausted are refused except for the
explicit conflict-repair follow-ups described below. Timeouts, infrastructure
failures and missing current-head failure evidence are refused. Existing run
configuration and its provenance stay unchanged; this command cannot change
timeouts or recover conversations. The separate `base-conflict` kind below
authorizes only an inspected textual merge repair.

The terminal command prints a JSON receipt. Authorized standing chats use
`magi task control grant-repair` with the same arguments and the existing
control bridge. Implementation and reviewer seats cannot grant themselves
budget. Run this command only for the particular task the owner requested.

The receipt and exact-run reservation are one atomic task write. After a lost
response or restart, repeat **identical arguments with the same request ID**.
This returns the original receipt, even after settlement, without queuing again.
Reusing an ID with different arguments is an error. A new intentional grant
needs a new ID and current pass/head evidence. Use the saved task and run JSON
to distinguish these states:

| Evidence | Meaning |
|---|---|
| Task `repair_grants` contains the request | The grant was accepted. |
| Task is `queued` and its forced `resume_override` pins that run at the receipt time | The exact run is queued. |
| Run has a new pass and contains the matching `repair_grants` checkpoint | The run imported the grant and started a pass. `spent` counts reserved fixer attempts, not completed fixes. |
| The run checkpoint is `Complete` | The grant finished. `succeeded` says whether fresh review and verification cleared the repaired head. |

A missing pin or a cleared hold does not prove execution. After an uncertain
publication error, inspect the task or retry the identical request. The reason
is retained in the receipt and run events.

### Repairing a run after a mistaken completion (`--reopen-occurrence`)

`task control reopen` turns a wrongly completed task into a manual hold, which a
`review` or `gate` grant normally refuses (`unresolved owner hold or dependency`).
Releasing it first would give up the exact-run pin and open a window for a fresh
competition. Instead, add `--reopen-occurrence <id>` (the `occurrence` printed by
`magi task show` / the reopen audit) to the same grant:

```sh
magi task grant-repair <task> --run <run> --kind review --rounds 1 --head <sha> \
  --expect-pass <n> --reopen-occurrence <occurrence> --request <id> --reason <text>
```

The hold is lifted, the receipt recorded and the same run queued in one task
write, only when all of these hold: the request comes from a current owner
terminal or chat request (never a standing or goal-wake turn); the task is still
held by exactly that reopen's manual hold for that run (any later hold, owner
decision, dependency, release or continuation makes it stale, even with the same
reason); and every ordinary check passes (budget exhausted, head and pass,
no live driver, no open question or unapplied owner effect, no other grant).
Abandoned questions are not waiting and do not block. Other manual holds are never
ignored. A retry with the same request ID returns the original receipt.
Legacy reopened tasks may lack a persisted reopen-hold identity. Matching
reason and timestamps cannot prove that no later manual hold replaced it.
Inspect `magi task show <task> --json`: confirm the latest completion history
entry is the intended reopen for the retained run, inspect `hold_reason`,
`held_at` and `operator_decided_at`, and obtain a fresh owner decision explicitly
lifting that **current** hold. Add
`--confirm-legacy-reopen-hold '<held_at>/<operator_decided_at>'` to the command
above, using the exact timestamp strings. This is an attestation of the
current ambiguous hold, not proof of its origin. Both timestamps, the reopen
occurrence and the ordinary run/head/pass guards must match; a later hold
recorded by this build invalidates the snapshot. The confirmation is retained
in the grant receipt and cannot be used for an unrelated manual hold.
Do not release the task first.

The task claim, run owner lock, driver execution lease and worktree output
leases exclude concurrent drivers and surviving tools. Live or unknown driver
ownership, a changed task/run/pass/branch/head, dirty worktree, moved or closed
PR, auto-merge reservation, unresolved question, owner hold or pending decision
refuse admission without a partial budget transition. Resolve genuine owner
holds and pending decisions explicitly. Commit retained dirty
work before requesting a grant; unpushed commits are preserved. The worker
checks ownership, task contract, owner decision and HEAD again before importing
the receipt. If these change after acceptance, the receipt remains audit history
and the worker refuses to spend it; no replacement run is started.

Attempts are reserved before the fixer runs. If the driver dies mid-fix, resume
preserves its files and commits, consumes that reservation once, and proceeds to
fresh assessment instead of dispatching the same fixer twice. A crash can
therefore consume an attempt without a completed fixer report. Another explicit
grant is needed if fresh assessment still fails after the allowance is spent.
Historical counters, fixer reports and failure evidence are retained. To resume
an interrupted pass explicitly, use `magi run --resume <run>` (or the existing
chat/Web resume control). This preserves the pending grant's authorization;
a newer owner hold or decision still refuses it.

Every repaired tree owes a complete fresh review, configured E2E and final gate.
A confirmation review creates no implicit fixer budget. Failed repair remains
blocked on subsequent resume, and red work is never published. PR delivery uses
the existing owner and push lease; repair does not transfer PR ownership. Local
modes finish with reviewed work ready for inspection. A grant never approves a
merge, closes or abandons a PR, or discards work. PR landing requires a fresh
owner decision after repair, even if the repaired HEAD did not change.

## Standing-chat decision application and receipt recovery

`magi task control decide` records the owner's response; its successful return
means **recorded, effect pending**, not applied. Inspect the original inquiry's
`decision.status` and application history. The worker must confirm a durable
effect receipt before the decision is resolved. An answered dependency question
can therefore remain queued across restart. Grant admission refuses that pending
effect under the same task claim used by answer recording and worker application.
Wait for application (or reconcile an uncertain effect through its own supported
control), then retry the identical grant request. Do not invent another request
ID to get past a pending decision. Pending decisions belonging to other tasks do
not block this task.

An older grant can already be accepted and unspent when a response recorded
before acceptance is applied afterward. Ordinary resume deliberately refuses the
changed decision generation. Dependency triage now reports **Retained repair
receipt needs reconciliation** with the retained IDs and original answer time,
rather than offering another generic resume. Keep the original receipt and run.
Inspect the original question, task resumption history and retained outputs, and
obtain the owner's explicit approval for this specific reconciliation:

```sh
magi task control reconcile-repair-grant <task> --run <retained-run> \
  --head <original-full-head> --expect-pass <original-pass> \
  --receipt <original-grant-request-id> --question <original-question-id> \
  --answer-at <exact-original-answered_at> \
  --request reconcile-ticket-1 --reason "Owner authorized the original receipt reconciliation"
```

The terminal equivalent is `magi task reconcile-repair-grant` with identical
arguments. The operation atomically appends reconciliation evidence and queues
that same run. It never replaces the grant, increases its rounds, resets counters
or starts a replacement competition. A lost response is recovered by repeating
**the same request ID and arguments**; the original reconciliation receipt is
returned even after dispatch, without queuing another repair. Confirm the receipt
before settling the recovery discussion in chat with `settle-decision` if needed.

Recovery requires an unimported, unspent ordinary gate/review receipt and the
exact original triage release. The question's accepted answer must predate the
grant, its generation must match the preceding approval, and the durable task
application must identify that question, response and instruction. Modern task
records also bind the full source evidence and before/after application record;
legacy recovery requires the retained answer and resumption history to prove the
same transition. Missing evidence is refused, never inferred from a timestamp
alone. Unanswered generic dependency questions filed after this release are
explicitly superseded in the reconciliation ledger; they cannot authorize an
additional resume. Later answers, owner holds/refusals, changed source evidence,
contract, head, pass, ownership, live drivers and uncertain effects still refuse
execution. Imported receipts and foreign-review/base-conflict selections require
their own recovery workflow. Do not edit store JSON, issue duplicate grants or
merge retained feature branches to recover this ordering failure.

## Recovering a failed contested-PR repair (`--kind merge-repair`)

A `fix findings and re-review` decision on a contested PR starts a repair on the
run's retained winner. When that repair ends `Failed` (the repair record's
`failure` says why; its decision stays `retry_needed`), neither ordinary
`resume` nor `--kind review` can continue it: resume returns to the same blocked
state, a review grant requires the exact reviewed HEAD or a proven mechanical
transition, and the repair budgets exclude an unfinished or failed merge repair.
The retained head is often a rebased or gate-repaired descendant of the head the
panel reviewed, and the pull request still shows a third (published) head.

`merge-repair` is the explicit, owner-authorized, **single-attempt** recovery of
exactly that state. Inspect first:

```sh
magi task show <task> --json
magi show <run> --json
# merge_repairs[-1] must be phase Failed; note its question and failure.
# reviews[-1] shows the unresolved findings, gate/gate_head the verification result.
# Read the retained HEAD from the winner worktree, the last pass from passes[-1].index.
magi task grant-repair <task> --run <run> --kind merge-repair --rounds 1 \
  --head <full-retained-sha> --expect-pass <last-pass-index> \
  --request recover-1 --reason "Recover the failed contested repair on its retained head"
magi serve
magi task show <task> --json
magi show <run> --json
```

`--rounds` must be 1. The request takes no `--tip`, `--instruction`,
`--evidence-digest` or `--reopen-occurrence`, and resets no budget. Authorized
standing chats use `magi task control grant-repair` with the same arguments.
Repeating the identical request ID and arguments returns the original receipt;
a different argument set under the same ID is an error.

Admission, and again the worker before importing the receipt and before the
fixer is reserved, require all of the following. Anything else refuses with an
actionable message and changes nothing:

| Evidence | Requirement |
|---|---|
| Failed repair | The run's last `merge_repairs` entry is `Failed` with a recorded failure and has not already been recovered. |
| Original decision | Its question is answered `fix findings and re-review` for this run and is readable. Its decision may be `retry_needed`; any other unresolved decision, hold, dependency or open question still refuses. |
| Unresolved failure | The last review has blocking findings or a failed E2E, **or** the gate failed (not a resource block or timeout) at exactly the retained head. Unknown or infrastructure failures stay held. |
| Retained head | `--head` equals the clean winner worktree HEAD and its branch. It may differ from the reviewed head and from the published head. |
| Public lease | The PR is the one this run owns, is `OPEN`, same-repository, has auto-merge off and its head equals the recorded published head. |
| Ownership | Same task, run and pass; no live or unknown driver; no other grant queued or unfinished. |

The receipt pins the failed repair's record, the last review, verification
outcomes and the reviewed, retained and published heads in a digest. If any of
them change after acceptance (a new owner decision, a moved PR head, new
commits, unreadable evidence) the worker refuses to spend the receipt and
starts no replacement run.
After inspecting the new retained head and evidence, explicitly replace a stale
**unimported** `merge-repair` grant using the same command with the current
`--head` and `--expect-pass`, a new `--request` ID, and
`--replace-request <old-request-id>`. The old receipt stays in history and
cannot dispatch. Imported grants cannot be replaced; unresolved owner decisions
and changed PR ownership still refuse admission.

Execution reserves the single attempt before the fixer runs, so a crash never
dispatches it twice (see "Attempts are reserved before the fixer runs" above).
The fixer is shown the earlier findings together with the failed gate output,
and is told they may predate the retained head. It works locally and pushes
nothing. The old failed repair record and decision are never rewritten, replayed
or marked applied; only a *successful* recovery lets later logic stop treating
that failed repair as blocking. Then the same rules as every grant apply: a
complete fresh review of the resulting exact HEAD, configured E2E and the final
gate. Red work is never published. Only after all three pass does the existing
publisher push that head with the recorded lease, and **a fresh owner landing
decision is required**: the recovery never merges, closes or approves anything.
If the recovery attempt fails, the run stays blocked with its history intact;
another attempt needs a new request ID and a new inspection.
A later failed contested repair may receive its own grant. A prior successful
recovery exempts only its matching failed decision from admission checks; the
original failure and `retry_needed` receipt remain historical evidence. Other
pending or uncertain decisions still block admission.

## Repairing a retained textual base conflict

A generic `retry`, release, resume or `--recover-base` does not authorize editing
through a textual conflict. `retry` and release report the dedicated transition
before changing the task. After inspecting the conflict, explicitly authorize
one narrow repair on the existing run:

```sh
magi task grant-repair <task> --run <run> --kind base-conflict --rounds 1 \
  --head <retained-full-sha> --tip <recorded-base-tip> \
  --expect-pass <last-pass-index> --request conflict-repair-1 \
  --reason "Inspected the retained conflict" \
  --instruction "Resolve only the timeout conflict by choosing 7200; preserve both histories"
```

The chat equivalent is `magi task control grant-repair` with the same arguments.
The instruction is saved separately from the original review criteria. If a
previous retry changed the task criteria, the command refuses with the retained
criteria: restore them using `task edit` before granting the narrow repair.
Review-only tasks retain their review selection; the grant resumes the same run,
not a new branch review. It does not change the saved runtime configuration.

The grant binds the exact stop, HEAD, recorded base tip, pass, task contract and
owner decision. Admission and execution recheck checkout and PR ownership. A
moved tracking tip requires inspection and a new authorization; use the explicit
replacement workflow below if an old approval is still queued. This transition
does not fetch or grant synchronization budget. Existing episode and lifetime
synchronization counters remain unchanged.

The one attempt is consumed before Git work. A detached scratch tree merges the
two recorded commits. The editing seat receives the approved instruction and may
change only the reproduced conflicted paths. Launcher checks reject markers,
Git-operation identity changes, edits outside those paths and staged changes to
the clean merge baseline. The launcher creates a two-parent merge commit,
compares and updates the retained branch, and keeps the result SHA in the grant
checkpoint. Both original histories remain ancestors. Foreign checkout delivery
still uses the existing guarded fast-forward path, after verification succeeds.

On interruption, resume validates and completes that saved operation; it never
restarts the editing seat for the consumed attempt. Missing checkpoints, changed
metadata or unresolved contents produce a precise blocker and retain the scratch
work for inspection. Repeating the same request returns its original receipt;
changing the instruction requires a different request ID and valid current
admission evidence. An unfinished grant must be reconciled before another grant. If interruption
occurred before the conflict checkpoint (so no editing seat could have started),
the consumed generation ends with a blocker naming the current pass; inspect the
scratch and explicitly grant a new request ID to try again.
Old review records remain historical; gate and E2E evidence are archived, and the
result owes a fresh complete review, configured E2E and gate. Publication and
HEAD-bound merge approval use their existing ownership checks.

A completed repair whose fresh review or verification is red keeps the same run
blocked. Generic retry and release refuse before changing the task, rather than
converting its retained review selection into a successor. Inspect the fresh
failure and explicitly authorize its remaining repair through the existing
review or gate repair workflow.

Follow-up review or gate grants accept the same retained review selection only
while its original criteria and branch ownership still match. After a completed
conflict repair leaves a head-bound confirmation failure, an explicit `review`
or `gate` grant can authorize bounded attempts even if the ordinary allowance
was not exhausted. This exception is confined to that repair lineage and current
failed head; it neither resets ordinary counters nor authorizes generic release.
Successful follow-ups also owe guarded delivery to the original checkout.

## Replacing an unused approval after the base advances

If the base advances before a conflict grant is imported, resume refuses with the
current tip and an explicit replacement command. Inspect that new base and use a
new request ID, restating the narrow instruction:

```sh
magi task grant-repair <task> --run <same-run> --kind base-conflict --rounds 1 \
  --head <same-retained-head> --tip <current-base-tip> \
  --expect-pass <current-last-pass> --replace-request <old-request-id> \
  --request <new-request-id> --reason "Inspected the advanced base" \
  --instruction "Resolve only the approved conflict; preserve both histories"
```

The chat control command accepts the same options. Replacement is one atomic
task-ledger append: the old receipt remains immutable and is never imported or
dispatched. Repeating either request returns its own original receipt and does
not queue it again. Stale queue writers cannot drop the replacement. A further
base advancement requires another explicit replacement naming the latest unused
request. No tracking ref is rewound, no run or stop is replaced, and no ordinary
synchronization allowance is renewed.

Acceptance repeats the task claim, owner lock, proven-dead driver, execution and
output leases, HEAD, pass, task criteria, checkout and PR ownership checks. The
new target must be the observed current tip and descend from both the recorded
stop tip and the old approval's tip. Rewritten upstream history requires separate
reconciliation. Imported or dispatched grants cannot be replaced through this
option: their saved operations and any partial work must be inspected. The refusal
identifies that restriction rather than claiming a new request will retarget them.

Before any grant has been accepted, the owner may explicitly approve a current
descendant tip with `--tip`; the original textual stop remains bound as evidence.
The repaired merge records the newly approved tip and still owes fresh review,
E2E and gate checks on the same retained run.

## Legacy diagnostic-only textual stops

Inspect the actual owner and retained Git state before granting recovery:

```sh
magi task inspect-base-stop <task> --run <exact-run>
```

This read-only command does not fetch, release a hold, edit records or start a
worker. It reports the classification, retained branch HEAD, current tracking
base, scratch presence, and admission blockers. The classifications are
`modern-textual-conflict`, `legacy-textual-conflict`, `sequencer-infrastructure`,
`movement-exhaustion`, and `insufficient-evidence`. Tracking refs are a local
snapshot. The grant rechecks them and never silently changes its target.
The launcher fetches the prepared base.

`sequencer-infrastructure` does not authorize a conflict fixer. For a current
resource stop, restore the resource and resume the retained run. Inspection
also recognizes historical stops when Git reported a failed recording exec and
the matching fixer records list no conflicted paths or stopped pick. Inspection
is read-only. Ordinary resume can reopen the original reservation, without
spending another synchronization attempt, after revalidating task ownership,
the retained branch and the scratch Git state. If there is no matching
reservation or the retained state cannot be verified, the stop stays blocked.

Legacy compatibility requires the exact known terminal conflict diagnostic,
matching terminal land event, saved base reservation, and a complete unambiguous
set of unfinished old-format repair records with identical `from` HEAD and paths.
A later `Conflict` label does not replace that provenance. An empty repair list
does not establish modern provenance either: a structured synchronization
operation or sequencer stop must bind the retained HEAD. When that structured
proof matches the current stop, unrelated historical legacy repair records stay
historical and do not force legacy admission or block an interrupted grant.
Missing textual evidence is distinct from spending the movement budget;
`recover-base` cannot repair it.

For eligible legacy evidence, inspection prints the exact owner command:

```sh
magi task grant-repair <task> --run <exact-run> --kind base-conflict --rounds 1 \
  --head <inspected-full-head> --tip <inspected-current-base> \
  --expect-pass <inspected-pass> --evidence-digest <inspected-digest> \
  --request legacy-conflict-1 --reason "Owner authorized inspected legacy recovery" \
  --instruction "Resolve only the inspected conflict; preserve both histories"
```

A standing chat uses `magi task control grant-repair` with the same arguments,
through its existing control bridge. Obtain explicit owner approval for the
printed evidence and narrow instruction. Resolve owner holds and pending
decisions with their existing controls first; this operation does not bypass
them. Do not change the original task's review criteria to encode the repair.

The receipt atomically retains legacy provenance, derived stop identity and its
SHA-256 digest alongside the existing owner generation and task contract. It does
not manufacture a modern sequencer checkpoint. Grant, import and interrupted
execution revalidate the evidence, HEAD and base under the existing leases and
ownership guards. Retry the identical request after interruption; a receipt replay
does not queue again. If the base moves before import, inspect again and use the
existing `--replace-request` workflow with the new digest. Imported operations
cannot be retargeted.

The original scratch may be absent. Recovery creates a new scratch and uses the
existing one-attempt merge repair with the retained HEAD and approved base as
parents. This preserves all existing commits, but does not claim to restore lost
resolved contents. Conflict reproduction is an additional live check, not proof
of a historical rebase stop. Existing scratch contents and unrelated dirty work
are never overwritten. Launcher-owned validation, staging and delivery retain
their existing behavior. A consumed attempt never redispatches its fixer after
restart. Fresh review, E2E and gate are mandatory; merge consent remains separate.

If inspection reports insufficient or contradictory evidence, keep the original
records and retained branch intact. Locate the original terminal event, base
reservation or missing repair provenance named in `missing_evidence`, then repeat
inspection. If these cannot be recovered, present that diagnostic to the owner
through the task's existing conversation for explicit reconciliation; no safe
automatic grant is supported for that record. Do not hand-edit JSON, invent stop
fields, reset counters or history, start a replacement competition or run another
driver. Neither old artifacts nor a present-day merge conflict supply missing
historical evidence.
