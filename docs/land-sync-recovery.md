# Recovering Exhausted Landing Base Synchronization

Landing base synchronization (`land.rs::rebase_landing_worktree`) tracks its own
cumulative attempt counter (`land_sync_attempts`) against `config.graph.land_rounds`
after a pull request is already open. It is distinct from:

- Pre-publication base synchronization (`base_sync`, see `docs/base-sync-recovery.md`),
- Review or base-conflict repair grants (`grant-repair`), and
- Unchanged-tree verification recovery.

When a run exhausts `land_sync_attempts >= land_sync_budget()` while synchronizing
an open PR against a moving base, magi stops the run (`RunStatus::Blocked`) with
`"landing base synchronization budget exhausted"` and holds the owning task.

## Automatic retry and owner release

magi retries that stop by itself (`docs/conventions/queue-daemon.md`, "Machine
stops retry while they make progress"): triage requeues the task after a
backoff, and dispatch calls `land_sync_recovery::authorize_automatic`, which
records one grant (request `auto/<run>/<n>`, also saved on the task in
`land_sync_recovery_requests`). The grant binds the task, assignment,
instruction, owner decision, stop, published PR head and base tip, and is
revalidated at dispatch and execution.

Once the same stop (run, retained head, PR head, base tip) recurs three times in
a row, automatic retries stop and the hold names `magi task release <task>`.
Releasing the task (CLI, web, chat or standing release of a machine hold) queues
it again, and that dispatch grants one new attempt the same way; the streak then
starts over. A pending grant is reused while it is bound to the task's current
owner decision, also when a crash lost the task's save of its request, so a
restart never grants twice; one a newer owner decision superseded is refused
and replaced. A `review_branch` the task retained from a hold is dropped with
the grant: the retry resumes the same run.

Only a structured stop qualifies. A legacy stop without a snapshot, or a retained
HEAD that differs from the published head without launcher checkpoint
provenance, is not retried automatically; inspect the retained branch and PR.
Landing exhaustion recorded before stop snapshots existed gets no recovery code:
magi neither retries nor grants it, so the owner closes the task.
An explicit exact-run resume can still reconcile an externally merged or closed
PR without granting or spending a synchronization attempt.

The retained and published SHAs can differ after the launcher finished a rebase
but stopped during verification before publishing it. Such a stop is retried
only if the run and its immutable stop contain the same launcher checkpoint:
the published SHA, exact rebase source, target base, restored HEAD and charged
attempt. Consecutive unpublished rebases must link to the previous exact result.
The checkpoint is recorded after successful restoration and cleared on publication.
It is not inferred from an exhausted stop, a Git ancestry relationship alone, or
an externally changed branch.

## Budget Bounds and Legacy Runs

- `land_sync_attempts` is **never** reset; it keeps full cumulative attempt history.
- Each consumed grant adds `GRANT_ATTEMPTS = 1` to
  `land_sync_recovery.extra_attempts`. The effective budget is
  `config.graph.land_rounds + land_sync_recovery.extra_attempts` minus grants
  invalidated before their attempt starts; actual synchronization attempts never
  change.
- No lifetime grant count exists. Grants are bounded by the triage streak
  (three identical stops) and the owner's release after it.
- Grants recorded by older owner requests stay readable; a pending one is
  consumed like an automatic grant.
- Legacy runs saved before `land_sync_recovery` existed are recognized centrally
  when all of the following hold simultaneously:
  - `status == Blocked` with an open PR landing checkpoint (`landing_checkpoint`),
  - `land_sync_pending == true`, `land_sync_target == None`,
    `land_rebase_from == None`,
  - `land_sync_attempts > 0` and `land_sync_attempts >= land_sync_budget()`,
  - known exhaustion diagnostic (`"landing base synchronization budget exhausted"`),
  - no pre-publication `base_sync_blocked`, no active scratch rebase, no resource
    or sequencer stop, no owner `merge_decision`, and no active repair checkpoint.

## Dispatch, Execution, Verification, and Approval

Pending grants are revalidated **again** at daemon dispatch and **again**
inside `land.rs` after acquiring the execution lease, before changing `status` to
`Landing` or adopting any observed PR head:

- Any change to ownership, task assignment, instruction, owner decision, retained
  HEAD, open PR state/head, or non-fast-forward base branch history invalidates
  the grant durably (`consumed = true`, `invalidated = Some(...)`) and
  holds the task without touching Git.
  An unavailable observation (including fetch failure) instead holds the task
  without invalidating the grant; the triage streak retries it with backoff on
  that same grant, as the same stop.
  A confirmed invalidation after consumption restores the same stop (no attempt
  was spent), so magi's automatic retry can grant another attempt.
- Normal fast-forward movement of the base branch is permitted.
- On valid execution, the grant is marked `consumed = true` and
  `extra_attempts` is incremented and saved to `run.json` **before** any Git
  operation.
  A restart before the granted synchronization starts revalidates the same
  binding without consuming another grant. A rewritten base is refused.
  If the retained head already contains the base, the attempt is charged and
  saved before verification or gate repair begins, not after publication.
  An interrupted repair resumes the same attempt without another charge or
  revalidation against the original granted HEAD.
- Prior gate, pre-gate, `head_e2e`, `gate_repair_e2e`, and review `verified_head`
  markers are archived into `land_sync_recovery.authorizations[*].archived_verification`
  and `verification_history` and cleared so **fresh head-bound E2E and gate**
  must pass before pushing to the existing PR (even if HEAD is unchanged).
  Pre-gate outcomes and their original `pre_gate_commit` are retained only
  in the grant's archive, not in `verification_history`.
- Prior merge approval questions asked before the consumed grant are never
  reused; fresh head-bound owner approval is required before merging.

## Inspecting Diagnostics and History

- `magi show <saved-run>` displays the **landing base sync** section with
  cumulative `attempts <used>/<budget>`, `grants <used>`, active stop
  details, next action, and every grant's status (`pending`, `consumed`, or
  `refused (<reason>)`).
- Machine holds, notices, and stop reasons include the exact attempt/grant counts
  and the automatic retry state; at the loop limit they name `magi task release`.
