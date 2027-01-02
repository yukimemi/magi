# Retained worktrees and disk pressure

Retaining unfinished source work does not require retaining its compiler outputs.
The daemon's bounded retention sweep covers all readable runs in its store and
uses each run's repository and worktree-root snapshot. Git registrations identify
candidate, reviewer and unrecorded preparation worktrees; the candidate array alone
is never a deletion inventory.

## Disk policy

`[disk] worktree_limit_bytes` defaults to 10 GiB across retained worktree Cargo
outputs, separately from the existing shared-cache `cache_limit_bytes`.
`worktree_reclaim_bytes` defaults to 16 GiB per pass; zero disables output
reclamation. With a positive budget, the first target whose deletion starts may
exceed the budget so oversized outputs cannot remain forever. No further target
is deleted after that exception, including when deletion fails partway through.
Otherwise, subsequent targets must fit the remaining budget. The budget uses only
dep-info-proven artifact bytes measured under locks, not the whole target size.
This exception can increase both deletion volume and pass duration.
`worktree_limit_bytes = 0` disables target eviction. The existing
`fold_grace_secs` (six hours by default) also protects recently used targets.
Artifact age uses persistent `output_activity_at`, advanced at execution start
and driver completion (including cancellation/recovery), plus recorded pass times.
`updated_at` remains the last state flush: unrelated bookkeeping cannot extend
artifact grace. Legacy records freeze their previous `updated_at` on load/save,
conservatively preserving their existing grace once. The exclusive output lease
also checks the last managed borrow/release timestamp, and Cargo identity,
profile files, artifacts, dep-info and fingerprints are checked for recent writes
under all locks. Missing/unreadable timestamps and future timestamps retain the
outputs. A failed lease-release timestamp write poisons the activity witness when
possible, retaining it until a successful borrower records activity again.
Empty maintenance-only/legacy output-lock files have no activity witness;
exclusive janitor acquisition does not refresh it. Folding and empty-worktree
retirement still use their existing `updated_at` policy.
Oldest run activity is considered first normally. Under low free space, targets
are remeasured and considered largest first, with oldest activity breaking ties;
ineligible targets do not consume the first-deletion exception. Low free space
permits reclamation below the cap, but does not override grace or ownership.

Two free-space thresholds, two meanings. `[disk] min_free_bytes` (default 8 GiB)
is the admission floor: below it no run starts or resumes, and a running writer
below half of it is stopped. `[disk] reclaim_free_bytes` is the collection
threshold: below it the shared cache and the retained-output sweep collect. The
registered isolated-build pool is not governed by it: it is collected to its cap
and, below the admission floor, by the deficit against `min_free_bytes`, exactly
as before the threshold existed. Unset, the threshold is twice `min_free_bytes`
(16 GiB by default); a value below `min_free_bytes` is raised to it (a warning is
logged at load), so an explicit `0` is not an off switch: the *resolved* value
decides, and it is `0` (free space never drives collection) only with
`min_free_bytes = 0` and the setting unset or `0`. An explicit positive value
collects even with the gate off. The retained-output sweep keeps its older rule
that a free-space measurement that fails counts as pressure, whatever the
resolved value.

A collection pass is *estimated-deficit collection*, not a promise to reach the
threshold. The shared-cache pass measures free space once, computes the deficit
against the threshold from that one number, and removes that many *logical*
bytes oldest-first (`disk::pressure_limit`); it does not re-measure in a loop.
Hard links and other writers mean the space actually freed can be less, so the
next pass measures again and continues; a pass that removes nothing ends without
error until the service's next period (30 s while work is running, the poll
interval when idle, 5 minutes between runs).

The shared build cache keeps a reserve. While free space is at or above the
admission floor and below the collection threshold the cache is never collected
below half its configured cap: a cache is only useful while something is left in
it, and on a disk whose free space other software controls a rule without a
reserve would empty it on every pass and make every build start cold. The ratio
is fixed, not a setting. The reserve is enforced where files are deleted, not
only in the limit: the pruning routine (`disk::prune_dir_keeping`, reached
through `cache::maintenance_prune_keeping`) works oldest-first as always but
*skips* a file whose removal would leave less than the reserve and carries on
with later candidates while the cache is still over its limit, using the
inventory it takes under the maintenance lease and Cargo locks. One artifact
larger than `size - reserve` is therefore kept, not deleted and rebuilt on every
pass. Below the admission floor there is no reserve (work is held anyway and
space outranks a warm cache): the limit shrinks by the deficit against
`min_free_bytes`, as before the threshold existed, and the bound is zero; so it
is at or above the threshold (the plain cap) and for manual `magi cache prune`.
A zero cap still means pruning is off. Retained worktree outputs of finished
runs get no reserve (nothing rebuilds from them); their per-pass byte budget and
eligibility rules bound them instead.

A shared-cache pass that runs to completion - it measured free space, took the
maintenance lease and walked the cache - logs one `info` line, whichever caller
ran it (the busy-time disk-pressure service, idle housekeeping, the between-runs
cache service): the admission floor, the collection threshold, the free bytes
measured, the size the pruning routine's own inventory reported, the logical
bytes removed and an outcome: `collected`, `nothing eligible` (over its limit but
no file could be removed, including everything protected by the reserve), `at
reserve` (nothing needed removing because the cache is at or below its reserve)
or `within limit`. None of them is an error. A pass that is refused or fails (a
build holds the lease or a Cargo lock, an I/O error, an unreadable free-space
measurement) reports as it did before and logs no such line. The busy-time
disk-pressure service receipt (`source-eviction-disk-pressure-worker.json`)
records the resolved collection threshold as `reclaim_free_bytes`, and the sweep
report (`retention.json`) the same value as `reclaim_free_bytes`.

Only plain, canonical, registered worktrees are eligible. A legacy `target` must
be ignored, contain no tracked files, carry Cargo's standard
[cache directory tag signature](https://bford.info/cachedir/) and rustc identity,
and have plain canonical directories for any existing `debug` and `release`
profiles. Artifact-only eviction has one alternative for **NotFound on the tag
path only**: a plain rustc identity with a numeric fingerprint, a cached successful
rustc version response and a successes map, plus plain profile directories and
`.cargo-lock` files. The profile must prove one known layout: v1 has both `deps`
and `.fingerprint`; v2 has `build/<package>/<16-hex-unit>/fingerprint` and `out`
with a plain fingerprint timestamp. Mixed, incomplete and symlinked layouts fail
closed. The nonempty dep-info and
individual artifact signature/path/name proof remain mandatory. Malformed tags,
symlinks (including dangling tags), other I/O errors and incomplete layouts retain
outputs. Cleanup never creates or repairs a tag. The ledger distinguishes
`cache-tag` from `rustc-profile-dep-info` authority. Tagless eviction never creates
a residue proof and never authorizes worktree retirement; residue recording and
verification still require the valid tag. Unrelated root entries, including logs,
`tmp` and `magi-tools`, are retained and do not veto artifact eviction. They provide no ownership evidence
and never expand the artifact search. These checks do not authorize recursive
deletion. Cleanup removes only regular artifact files declared as outputs in
rustc dep-info (`.d`) records in
`debug`, `release`, their v1 `deps` directories, or v2 unit `out` directories.
V2 dep-info must match the plain lib/bin fingerprint, JSON and fingerprint
dep-info files: libraries use `<crate>-<unit-hash>` stems, binaries use `<crate>`
stems within their hashed unit directory. Arbitrary build-script output is not traversed.
Every output still requires matching artifact names and
recognized binary/library extensions and compiler-artifact signatures. Text that
replaced a stale output remains. Dependency inputs never authorize deletion.
Canonical paths and plain-file checks exclude symlinks and traversal. Unknown
files, including notes anywhere under a profile, build-script outputs, incremental
caches and dep-info metadata remain. Unsupported or missing dep-info retains the
outputs for inspection. Custom locations and cross-compilation layouts are not
adopted automatically. The exact deletion list is recorded before removal in the
run's `build-outputs.json`; a Cargo tag alone never owns all ignored contents.
When the only remaining files are the cache identities, empty profile locks and
dep-info corresponding to the reclaimed artifacts, cleanup also archives their
exact contents per worktree in `build-residue/` under the run's reports.

Deletion requires confirmed driver death, no daemon claim, the public-owner lock,
the execution lease, an exclusive worktree-output lease and the Cargo profile
locks (`.cargo-lock`, and existing `.cargo-build-lock` / `.cargo-artifact-lock`). Registration and target identity are checked again inside those locks.
A blocked or landing status does not prevent output eviction. Source changes,
branches, commits, run reports and recovery checkpoints remain untouched.
Unknown ownership closes cleanup. Do not run unmanaged background builds in
retained worktrees while performing maintenance: external tools must honor the
output lease as well as Cargo's own lock.

Managed seats (including read-only reviewers) borrow the worktree-output lease.
Verification borrows it too. Shared-cache output leases additionally prevent a
new cache borrower, prune or clear while process cleanup still owns tools from
a cancelled invocation. The independent process cleanup owner retains these
leases until the CLI and discovered descendants terminate. These protections do
not depend on optional repository coordination configuration. On Windows,
automatic output reclamation removes the whole ignored `target/` of a finished
run (ready, blocked, merged and the other terminal states) once the same
ownership checks pass, no Cargo lock is held and no file in it is open without
delete sharing; nothing else in the worktree is touched.
Managed tools also inherit the actual output and shared-cache lock descriptors:
loss of the launcher and its cleanup thread does not alone make those outputs
eligible for reclamation while a surviving tool retains its descriptors.

The sweep runs its filesystem walks, metadata loads and history inspection on a
blocking worker, keeping the async runtime available for heartbeats and claims.
Registration inventory is shared per repository within a pass. Logical sizes are
cached for five minutes in `output-measurements.json`; low free space bypasses
that cache, and reclaimed outputs invalidate their entry. Disabled output eviction
does not enumerate or measure targets. Deletion always revalidates registration,
ownership and current output lengths, regardless of cached inventory size.

Every 30 seconds of daemon polling, cleanup can reclaim inactive artifacts while
other runs are busy, then attempts shared-cache pruning through its ownership
protocol. Continued pressure asks active runs to checkpoint and park. Managed
seat and verification waits also measure their checkout/cache volumes every five
seconds: below half `min_free_bytes`, or when measurement fails, they stop their
owned process trees and record a disk resource hold. Partial source changes are
kept for recovery; implementation rescue still runs. New starts and resumes
remain subject to the ordinary free-space gate. A zero floor disables monitoring.
Post-spawn interruption carries a typed resource error and durably marks the
implementation for snapshot/rescue before entering the hold. A failed rescue
keeps that barrier on disk; resume retries persistence before dispatching seats.
An interrupted turn with no source change remains pending, rather than becoming
a completed empty candidate. Its durable `interrupted_implementations` checkpoint
survives rescue failures and reloads; resumption dispatches the same seat again.
Admission waits that never started a process do not mark candidates completed.
The reserve and cadence are safeguards, not a filesystem quota: unrelated
writers and sudden allocations can still exhaust a volume between measurements.

## Recovery lineage and obsolete attempts

`[disk] retained_attempt_limit` defaults to eight unretired, unreleased run
records per task. Before creating a competition or review run, the daemon
deduplicates the task's history and holds when this bound is reached. Unknown
records also hold admission. Completed labels, empty candidate arrays, changing
upstream commits, refunds and even explicit releases do not prove retirement or
reset this count. The bound does not prevent resuming an existing owner, release
a hold, choose a source or delete anything. A selected review source is preserved
when admission holds. Verified retirement or ownership transfer frees a slot;
an operator can deliberately change the configured limit (`0` disables it).
This caps accumulation even when input changes create new failure generations.

The public-owner resume scan logs and skips run directories that no longer
exist. These historical entries do not count toward the retained-attempt
limit. Unreadable state in a remaining directory and missing failed-startup
records still block new attempts.

Before candidate creation, a durable `prep-intent` event records the planned
branch, worktree, starting commit and cherry-picks. A creation failure or crash
before candidate registration therefore leaves an inventory for diagnosis.

`Task.recovery_budget` records failures against authored instructions, fetched
base, resolved reference identities and candidate patch fingerprints. Branch
containment prose, repeated history entries, automatic conductor requeues and
machine triage releases do not replenish it. Equivalent patches under different
commit identities are unchanged work. A changed input or patch starts another
generation; an explicit operator release approves another generation. Switching away from inputs and back retains their previous failure count. The daemon
holds exhausted generations before minting a new run, using its attempt limit.
Quota/resource waits and intentional parks do not spend this failure budget.

The sweep deduplicates all task history and establishes recovery authority from
one explicit public-head selection, otherwise one existing PR owner, otherwise
one useful historical candidate run. Multiple distinct sources without a unique
authority, unreadable history and unanswered task decisions retain the backlog.
Creation time is never a reason to prefer an empty newer attempt. Every selected
lineage durably records the full source-run set in `recovery-lineages` before
retirement. This inventory preserves other candidate changes as recovery sources;
it does not merge or discard them or transfer PR ownership.

At most five obsolete empty attempts are retired per pass. Each removed worktree
must still be clean, contain no untracked or ignored files except archived Cargo
residue, have HEAD exactly at
its original base, and have no unfinished Git operation. Recorded and unrecorded
candidate branches must also be at that base. Changed worktrees, unique commits,
PR owners, review/recovery checkpoints, explicit retention markers, operator pins,
selected replacement sources, pending candidate-preservation barriers and
unanswered run decisions are kept. A task's hold
is not released or completed. No PR is closed and no question is answered.
Cargo residue qualifies only after artifact reclamation recorded a complete
inventory, and only if every remaining file still matches that inventory under
the output and Cargo locks. Added files, changed metadata, symlinks and missing
proof retain the worktree. Unknown target-root entries, including empty
directories, prevent both residue adoption and verification of an existing proof;
artifact eviction can still proceed. These leftovers also prevent whole-worktree
retirement and folding. The archived metadata survives worktree removal.

`retired_to` prevents execution independently of run status, before any worktree
is removed. Reports, branch refs and the retirement event remain. Interrupted
removal can retry its proof and finish; it never revives the obsolete attempt.
On ordinary release, resume follows `retired_to` to its recorded authority within
the task's history, checking repository identity, cycles and resumability. If the
authority cannot be validated or no longer matches the task's authorized
instructions, the task is held rather than starting a replacement competition.
Explicit fresh competitions and selected public-head recovery retain their normal
precedence. The ordinary fold path preserves every unmerged source still referenced
by a queue task, including completed tasks, and reports the task and refusal reason;
explicit folds return an error and automatic folds log the reason.
Retirement of a proved-empty attempt uses its own proof.
The existing `Superseded` status is not used to retire unfinished work because
it has separate settlement and publication effects. Historical recovery sources
retained by an earlier explicit recovery stay retained, even if that means a
backlog needs a later owner decision rather than automatic deletion.
History inspection and Git proof run without holding the task write lock, so
owner updates and run links can be saved during slow inspection. Immediately
before committing retirement, a short write critical section re-reads the task
and requires the entire snapshot to be unchanged, rechecks owner pins and open
questions, and persists the lineage and retirement flag. Any intervening update
retains the worktrees for a fresh pass. Deletion happens after that lock is
released, under the run/driver/output leases and the durable retirement fence.
Age alone still cannot revoke a live task writer; unknown process liveness
retains its lock. Old identified locks require confirmed process death.

Ordinary folding of a confirmed `Merged` run with a successful merge record
admits source preflight even before its queue task settles. This does not prove
every source landed: current candidate branches and worktree HEADs are checked
against a pinned fetched base. Ancestry or an exact historical squash-patch match
can prove incorporation. Other tips are archived under `artifacts/fold-evidence`
before any deletion, subject to the existing storage limits. Obsolete reflogs and
ORIG_HEAD do not establish additional retention obligations. Git operation
checkpoints, source changes, unknown ignored files and unproved Cargo residue
still refuse folding.

### Operator override

`magi fold <run-id> --override-recovery-retention` explicitly bypasses only
queue recovery-lineage retention and `retain-recovery-sources`. It requires a
readable, finished, non-resumable run and proven driver death; live or unknown
ownership refuses. `--all` may also drop that run's winner. It cannot be combined
with merge correction, PR repair or archived-seat inspection/restoration.
The same source preflight and evidence archive used for confirmed merges must
succeed first; the flag neither fabricates a merge nor relaxes incorporation
proof. An operator CLI event records the full run ID, flag and bypassed reason
before deletion starts. Run records and sidecars remain. Candidate preservation,
dirty-source, coordination, ownership, execution and output-lease protections
remain enabled. Automatic housekeeping always uses the ordinary path.

## Observability and incident evidence

`retention.json` records measured logical target bytes, logical bytes removed,
retirement count, retention reasons and failures. It is exposed in disk health
and `magi cache show`; tracing records pass totals and detailed reasons. A
persistent cap failure raises a deduplicated notice. Logical lengths are not a
promise of physically reclaimed bytes on copy-on-write filesystems.

Investigation compared upstream `9fad4a6` with the implementation base; only the
release version differed. The earlier incident had 108 retained attempts and
only the first two recorded candidates. Later inspection found 218 history
entries but 109 distinct runs, and a later useful candidate: historical counts
are snapshots, not deletion authority. The repeated empty attempts recorded the
same reference cherry-pick conflict during preparation at the same upstream base.
The conductor's fresh Requeue calls `Task::requeue` then `release`, resetting
`attempts`; therefore the ordinary per-task attempt limit could not bound that
loop. Machine triage also calls `release`, but the preparation conflict is not a
resolved disk/cache hold and does not establish triage as this incident's cause.

Upstream already includes `f817610`, which records preparation failures, preserves
incomplete candidates and requires an explicit preparation retry/public-head
recovery, plus later operator-resumption protections. The durable failure budget
adds a bound across fresh automatic attempts and ordinary execution failures.
No historical task or worktree is modified by the implementation tests. No
operational cleanup task is created.

The continuation checked the launcher-pinned upstream `4a3aa69` without moving
the base. Its preparation failure hold and explicit retry protections are
already present. Read-only inspection again found 218 history entries, 109
distinct runs, three candidate-bearing runs, and 106 occurrences of the same
referenced-commit cherry-pick failure. The two old useful candidates and the
later candidate all remain recovery evidence. A completed task label does not
authorize discarding that work. No local historical run was changed.

The real-Cargo retention regression builds a dependency-free temporary crate offline
with stable Cargo, an isolated Cargo home and an explicit temporary target directory.
It passes Cargo's unchanged cache identity and dep-info through the production sweep,
checking artifact reclamation and its ledger while preserving source, an unknown
profile file, root logs and sentinel contents in `tmp` and `magi-tools`. Compiler
bytes and dep-info outside supported profiles remain untouched. Synthetic fixtures
continue to cover the other safety protections and the oversized-target budget
exception.

Cargo's [upstream backup-exclusion test](https://rust.googlesource.com/cargo/+/f8984e1169dc670fd1c002d68c8c5efee63ff514/tests/testsuite/build.rs)
confirms that builds do not add a tag to a pre-existing target directory or repair
a removed tag. The isolated real-Cargo fixture reproduces this by creating
`target/magi-tools` before the first build, then rebuilding. This establishes a
possible legitimate cause, not the historical creator of any production target.
The incident's recent run flushes coincided with pass endings; they do not prove
that bookkeeping alone caused those particular grace holds. The unconditional
flush-based postponement was independently reproducible and is now covered.
The launcher supplied fetched base `473914ad`; prior standard-tag and root-leftover
fixes (`1080e650`, `d4f7971e`) were reviewed as context. The older shared-cache fix
`968c9ebd` already preserves the root tag during oldest-first pruning and repairs
known managed shared caches before package cleaning. That repair is not used to
establish retained-worktree deletion authority. Neither that historical pruning
bug nor pre-creation is established as the creator of these production targets.
No production identities,
run state, worktrees or disk policy were changed by this investigation.

Focused regression verification:

```sh
RUSTUP_TOOLCHAIN=stable cargo test --locked --lib retention::tests
RUSTUP_TOOLCHAIN=stable cargo test --locked --lib -- driver::tests run::tests cache::tests
RUSTUP_TOOLCHAIN=stable cargo test --locked --lib disk::tests::a_root_cachedir_tag
RUSTUP_TOOLCHAIN=stable cargo test --locked --lib retained_attempt_bound
RUSTUP_TOOLCHAIN=stable cargo test --locked --lib preparation_records_creation_intent
```

Full review and verification remain owned by the enclosing run, including
`cargo test --locked --all-targets` and `cargo make check`.

## Operator reconciliation of blanket retention

`magi task reconcile-retention <task> --authority-run <full-run-id>` saves a
versioned `retention-reconciliations/<plan-id>/plan.json` under the state store.
It does not retire anything. Inspect this file before approving it: it records
all historical source states (including selections and rebase provenance), the
explicit retained implementation authority, artifact fingerprints, every
candidate's proof or refusal, and the worktree removal paths. The plan ID is
content-derived; editing the saved approval inputs invalidates it. At most five
provably empty startup attempts are selected per plan. Other implementations
may coexist; their uniqueness is never resolved by choosing the newest run.

Approval is a separate direct operator invocation of the same command with
`--apply <plan-id>`. The full history must still be readable and unchanged.
Task claims, public-owner locks, driver maintenance leases, worktree-output
leases and Cargo residue locks protect the transition. A short task-write lock
checks the task and filesystem witnesses again before recording retirement.
A changed selection, report, marker, question, source ref, reflog or Git
administration file invalidates the plan. Ordinary folding and automatic
cleanup continue to refuse retention markers. Only this approval path accepts
a plain, canonical historical blanket marker whose complete contents equal the
task ID; the marker stays in place.

### Standing conversation and phone approval

From the task's standing conversation, ask for a retention plan. The chat runs:

```sh
magi task control reconcile-retention <task> --authority-run <full-run-id>
```

The existing `magi task reconcile-retention` spelling also routes through the
same control channel when launched in a verified standing chat. Other seats
cannot use it. No environment-variable changes or additional filesystem grants
are needed. Planning saves a plan without an approval record or retirement.
The response includes the exact plan ID, full task and authority IDs, expiry,
protected historical sources, selected source, candidate paths and refusal
reasons. Review the complete summary on the phone. If the response says
`INCOMPLETE PRESENTATION`, obtain and inspect the complete saved plan through
operator access; do not authorize from an incomplete display.

When the owner asks to apply it, in their own words, the chat runs:

```sh
magi task control reconcile-retention <full-task-id> --authority-run <full-run-id> --apply <plan-id>
```

Plans bind the conversation that planned them and expire 24 hours after
creation; legacy operator plans require fresh chat planning. Changed task,
plan, authority or Git artifacts require inspection and replanning. Before the
first durable retirement fence, the versioned approval audit records the
conversation that applied the plan.

After interruption, inspect the existing receipts and repeat the same apply.
A valid durable approval made within the deadline permits recovery even after
the plan expires; expiry does not strand already fenced work. All original
proof and stale-write checks remain on every retry. Older audits that recorded
the owner's former `retention-apply:` line stay readable.
Neither this workflow nor cleanup resumes the task or approves any merge.

Only registered, canonical worktrees with recorded candidate/preparation
identity can establish emptiness. Every entry in the run's worktree root must
match that inventory. HEAD and candidate/preparation branches must equal the
original base; ORIG_HEAD and reflogs must contain no commits outside that base.
Tracked source bytes are hashed against the original tree independently of index
stat caches and assume-unchanged flags. Unsupported tracked symlinks, submodules
or checkout transformations refuse this proof. Dirty tracked files, untracked or
ignored source, unregistered preparation artifacts, unfinished Git operations, unique implementations, unknown/live
ownership, pins, questions, review/publication/recovery checkpoints and unknown
run fields all refuse retirement. A missing worktree or failed startup status
alone supplies no proof. Cargo residue requires the existing exact residue
proof; an ignored `target` directory alone never qualifies. Keep unmanaged
writers stopped during maintenance; managed writers must honor the leases.

Approval is persisted and synced in `approved.json`, followed by an immutable
per-run `*-fence.json` containing the exact next state. The run's durable
`retired_to` fence precedes worktree removal. Reports, all history entries,
commits, refs and retention markers remain available; the operation records
all sources and the authority as auditable lineage. Repeat the **same** apply
command after interruption to reprove and finish remaining removals. Already
removed paths are accepted only with this operation's exact fence; changed or
recreated artifacts refuse continuation. No queue hold is released, attempt
limit changed, question answered or PR mutated. Completed applies can also be
repeated safely. Create a fresh plan for the next batch.

For the retained recovery task, perform maintenance only after installing the
updated CLI and parking its work. Do not edit queue/run JSON or remove markers.
The following commands are an operator procedure; this change does not run
them against the target repository:

```sh
magi task show 20261011-214217-9462 --json
magi task reconcile-retention 20261011-214217-9462 \
  --authority-run 20261018-200357-f0ee
# Read the printed plan.json, including every protected source and refusal.
magi task reconcile-retention 20261011-214217-9462 \
  --authority-run 20261018-200357-f0ee --apply <plan-id>
magi task show 20261011-214217-9462 --json
```

Inspect each historical run with `magi show <full-run-id> --json` and count runs
with neither `retired_to` nor `released_to` (deduplicating task history IDs).
Replan, inspect and approve further batches until this count is **below** the
configured limit (fewer than eight at the default), leaving room for the next
recovery. The existing admission check still refuses a count at or above the
limit.
If proof refuses all remaining attempts, retain them and investigate; do not
raise the limit or force-release the backlog hold. Preserve the public source
`3cb6ba206bc4f4d15b3b2b4d91e85012fbd1e659`, reviewed source
`57cace1b9160fe340b2b4757b6153aa7d76e35e9`, authority run
`20261018-200357-f0ee`, every distinct alternative and all rebase provenance.
Unavailable protected sources require investigation, never a substitute SHA.

After cleanup, use the [existing-PR recovery procedure](existing-pr-recovery.md)
with the existing `kanade-recovery.toml`. Read the public PR first:

```sh
gh pr view 1598 --repo kanadehq/kanade \
  --json state,headRefName,headRefOid,baseRefName
```

Only when it remains open on the expected task branch with the approved public
head, select the retained reviewed implementation:

```sh
magi task recover-pr 20261011-214217-9462 \
  --pr https://github.com/kanadehq/kanade/pull/1598 \
  --head 3cb6ba206bc4f4d15b3b2b4d91e85012fbd1e659 \
  --source-head 57cace1b9160fe340b2b4757b6153aa7d76e35e9 \
  --source-run 20261018-200357-f0ee \
  --disposition land \
  --config "$HOME/.cache/kanade-work/kanade-recovery.toml"
```

This queues recovery, fresh review, configured verification and a fresh landing
approval for the exact final head. It does not authorize deployment, credential
or service changes, or merging/closing unrelated PRs. Do not run it while the
backlog still exceeds the configured bound, and do not use `release` to bypass
that bound. If the public head moved, inspect its ownership and source lineage
before making a new explicit selection.

### Incremental cache growth and admission

Managed agent seats, verification commands, worktree setup and release builds
now default to `CARGO_INCREMENTAL=0`. This takes precedence over Cargo profile
settings; an explicit environment assignment can opt in. Reusing ordinary
non-incremental Cargo artifacts remains unchanged.

On Unix linked worktrees the launcher installs a compiler wrapper in the
worktree Git directory. It preserves an existing `RUSTC_WRAPPER` and Cargo's
`RUSTC_WORKSPACE_WRAPPER` chain. Explicit incremental builds must use the local
`target/debug/incremental` or `target/release/incremental` root. Shared/custom
incremental targets are refused; use non-incremental builds there. Replacing the
wrapper inside a command opts out of this management and supplies no cleanup
provenance.

Each incremental compiler invocation gets a fresh generation within a 512 MiB
worktree budget. Live and unproven generations reserve 128 MiB each; completed,
unchanged generations charge their actual logical bytes. A separate limit of
1024 provenance records bounds metadata growth. Admission waits up to 30 seconds
for the namespace lock instead of rejecting temporary contention. Completed
cache hashes are verified before that lock is taken, under shared owner guards
retained through the atomic reservation check. Newly appearing or unverified
owners still receive full reservations. A lock-wait timeout is reported separately
from budget exhaustion. Each generation has a 128 MiB monitored budget. Sampling can overshoot; these are admission and growth controls, not
filesystem quotas. Exceeding the budget stops that invocation's compiler, not
unrelated jobs. The wrapper uses the existing descendant cleanup supervisor and
waits for the invocation’s compiler descendants before releasing ownership.
Setup commands use the same descendant supervisor, so a setup timeout or
cancellation also owns cleanup of compiler groups created by the wrapper.
Incomplete, unknown or oversized generations keep their reservations
and their data; repeated failure therefore closes admission instead of creating
unlimited new directories. A completed generation is sealed only after checking
compiler file signatures and recording exact paths, hashes and Unix inode
identity. This deliberately gives up incremental reuse across invocations.
Unfinished session directories and unknown directory structures cannot be sealed.
Compiler wrapper scripts are published atomically so concurrent command setup
cannot observe a partially written wrapper.

Reclamation checks this proof independently of dep-info. It requires the existing
registration, dead run/driver, activity/output grace, canonical target boundary,
owner, maintenance, output and Cargo locks. Generation and rustc session locks
stay held through deletion. Added files/directories, replaced files, symlinks or
changed bytes refuse reclamation. Partial deletion can be revalidated on retry.
Only matching regular files are unlinked and empty recorded directories removed.
This proof never authorizes worktree retirement. Legacy incremental caches and
build-script output are not adopted, even if their bytes look compiler-authored.
A cache tag, target name, output lease or ignored status is insufficient.

Managed editing/verification admission also reserves 1 GiB per writer per volume
under one magi home, in addition to `min_free_bytes`. Admission is serialized per
volume, deduplicates paths on that volume, and includes other live reservations.
Reservations follow the existing process cleanup owner and inherited descriptors
until tool descendants terminate. They are conservative estimates: active writes
can exceed them and unrelated processes still consume space, so the emergency
monitor and disk floor remain in force. A reservation/floor blocker is a resource
hold, not permission to delete unproven data. A zero disk floor retains the
existing explicit opt-out behavior.
Triage rechecks a recorded disk-admission machine hold with the reservation
validator over repository/worktree and saved/current cache locations. It drops
the probe reservation immediately and requeues only when admission succeeds;
cancelled operations, missing run evidence and incremental provenance failures
remain held. The existing daemon maintenance path also checks these waits while
other tasks run. A persisted per-task cadence limits probes to once per minute;
continued pressure or a failed measurement creates no questions and spends no
attempts. Automatic recovery preserves attempts and pins the retained execution,
so an unavailable or incompatible run cannot become a new competition.

An untouched automatic triage question from the same hold and decision generation
may be abandoned through the question lifecycle; a routed inquiry is settled as a
system supersession under its execution claim, without inventing an owner answer.
Question abandonment precedes the compare-and-save queue transition: interruption
leaves a held task for the next pass. Owner requests, discussion, manual holds and
other approval gates remain protected and produce a stable exception notice after
capacity recovers. Unknown legacy reasons are never inferred from keywords.

In `retention.json`, `measured_bytes` is logical inventory and `freed_bytes` is
logical bytes unlinked. Neither means physical disk space recovered.
`measured_allocated_file_bytes` deduplicates Unix device/inode file allocations;
it excludes directory blocks. `proven_reclaimable_bytes` counts candidates
inspected under locks during this pass; protected, unproven and uninspected data
remain in `protected_or_unproven_bytes`. The cap describes total logical
inventory, not how much cleanup is authorized to reclaim.
`estimated_released_allocated_bytes` counts allocated blocks only when all
observed hard links have been removed. Open descriptors, shared extents and
filesystem behavior can reduce actual recovery. `observed_home_free_change_bytes`
is a separate signed observation on the home volume and includes concurrent
activity; it is not attributed to cleanup. Capacity warnings remain visible
when either pressure or excess inventory persists, including after partial
progress. Inspect retained reasons instead of assuming the old cache can be
removed automatically.

### Cargo layout regression evidence

The first matching failure in the inspected CI history is
[run 43358670512](https://github.com/yukimemi/magi/actions/runs/43358670512)
(kata-apply, commit `f4f5f6af2d`, November 13): Ubuntu/macOS unit tests and
coverage fail the same three retention tests. Renovate jiff
[run 43358811490](https://github.com/yukimemi/magi/actions/runs/43358811490)
repeats that signature. The preceding successful main
[run 43230630543](https://github.com/yukimemi/magi/actions/runs/43230630543)
(commit `daa11fe54b`) used rustc 1.99.1; failing jobs install rustc 1.100.0.
The kata-apply commit changes only two maintenance workflows and `.kata/applied.toml`;
its retention code, fixture code and CI workflow are unchanged from that passing base.
Earlier November 11 main failures inspected here are browser-test failures;
Renovate sysinfo run 43322668125 fails to compile against changed sysinfo APIs.
They are separate failures, not evidence that retention already failed then.

A dependency-free crate built offline with the fixtures' cleared environment,
explicit target directory, isolated Cargo home, one job and custom incremental
RUSTFLAGS produces these measured layouts:

```text
Cargo 1.99.1 (5f94df478), rustc 1.99.1 (58cf8f9c3)
  target/debug/{deps,.fingerprint}/
  target/debug/deps/<crate>-<hash>.d
Cargo 1.100.0 (3acc79c0c), rustc 1.100.0 (0ef1bc386)
  target/debug/build/<package>/<hash>/fingerprint/
  target/debug/build/<package>/<hash>/out/<crate>-<hash>.d
```

Cargo's JSON compiler-artifact messages point to the corresponding rmeta in
`deps` or unit `out`; uplifted rlibs remain directly under `debug`.
A release binary instead has `build/<package>/<hash>/out/<crate>{,.d}` without
a filename hash, plus the uplifted `release/<binary>{,.d}`. Both references must
be proven to release their shared inode. The v2 build
has no `debug/deps` or `debug/.fingerprint`. This explains both fixture NotFound
panics and the missing-tag profile rejection; it reproduces without CI,
coverage instrumentation, inherited Cargo configuration or concurrent builds.
Holding rustc fixed at 1.99.1 and changing only Cargo reproduces the same
transition: Cargo 1.99.1 creates `deps`, Cargo 1.100.0 creates one v2 unit and
no `deps`; both offline builds succeed. This isolates Cargo's layout change
from rustc changes. Precreating the target for managed incremental output also
leaves it without `CACHEDIR.TAG` under both versions, so the stricter missing-tag
proof applies.
Cargo documents the [1.100 layout change](https://doc.rust-lang.org/cargo/reference/build-cache.html).

Clearing the environment and setting `CARGO_HOME` does not disable Cargo's
ancestor `.cargo/config.toml` discovery from its working directory. Real-build
fixtures explicitly set both target and build directories; an ancestor-config
regression verifies that intermediate artifacts cannot escape into an operator's
configured build directory. This configuration issue is independently guarded;
it is not required to reproduce the CI failure.

Focused verification on Cargo/rustc 1.100.0 passed all nine incremental,
missing-tag and ancestor-config regressions with `cargo llvm-cov --lib --locked
--no-clean --no-rustc-wrapper --lcov` (using the shared target directory), and
produced a nonempty LCOV report. The same nine tests also passed with their
nested Cargo commands routed through `rustup run 1.99.1 cargo`. Existing tagged
real-Cargo reclamation, target identity/profile validation, owner/driver locks
and last-hardlink allocation tests passed too. Full verification and review
belong to the parent run.
