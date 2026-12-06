# Landing, merge gates and pull request text

Conventions for this area of magi. `AGENTS.md` indexes these files: read this
one before changing the code it covers.

## Two gates guard the merge, and both are on

`graph.land` and `graph.land_approval` both default to `true`, and neither is
redundant:

- `land` decides whether magi keeps watching the pull request after opening it.
  It only engages for `merge = "pr"`.
- `land_approval` decides whether a human sees the panel before the merge.
  Silence is a hold. Only the button, or the owner's own clear
  instruction to merge as the approval agent judges it (see the deputy
  section: it no longer has to be the single word), merges.

**CI failures are attributed before spending a fix round.** A red check with
unreadable (`UNKNOWN`) merge state waits up to three minutes per head, persisted
across resumes; rerunning CI does not extend that deadline. If a red check would
lead to repair, optional checks also receive the configured one automatic rerun
per head/workflow run. An independently reproduced failure on the current remote
base can park landing on a typed owner question and refund the task attempt once
per execution pass. Attribution requires complete structured failure annotations,
matching check/app identities and locations on base, a completed rerun, and no
intersection with changed paths or CI/build configuration. Missing or ambiguous
evidence retains the ordinary safe stop. This never authorizes merging over a
required failure or bypasses either approval gate. A resume reobserves the PR;
it cannot automatically rerun the same workflow run again.

An unattended merge requires flipping both, which is two deliberate choices.
Do not "simplify" them into one flag: the useful middle state - magi does the
watching and the fixing, a human owns the irreversible step - is exactly the
default, and one flag cannot express it.

**Retries publish the same task head.** `pr_head` is separate from the
per-run candidate branch. Before pushing, publication searches for an open PR
on that head and base; an unreadable or ambiguous answer stops. It reuses the
open PR or creates one when absent. Every task-head push (publication, fix,
rebase) uses an explicit `--force-with-lease=refs/heads/<head>:<sha>` measured
against `pr_pushed_head`, the last successful push, never a fetched tracking
ref. An absent remote requires an empty lease; an existing remote with an
unknown or different SHA is refused, preserving human pushes.
Landing resume may adopt an operator-published extension when the public head
equals the local winner and descends from the saved public head. It gates the
updated SHA before proceeding and requires fresh approval for the changed head;
remote-only and divergent updates remain protected.

On reuse, the guarded body replaces the body in full. The title refreshes only
if it equals the recorded `pr_posted_title` or `should_retitle` identifies a
machine-generated title; human title edits survive. Metadata errors stop with
`pr_publication_pending`, so a resume retries publication using the saved
lease and existing candidates.

Takeover uses `RunState::liveness_under`, the same driver judge as land and
worktree release. No daemon claim may remain: a matching held execution lease
protects a live driver; a matching released lease, explicit graph exit, or proven
process identity loss establishes a stopped driver. A free lock without matching
pass metadata is not evidence for a legacy run. Unknown stays unknown; an owner
answer never substitutes for proof. Questions offer executable retry/recheck or
hold actions, never ask the owner to certify death. Conductor decisions attach
`actions` by exact choice label: `{"do":"requeue"}` for retry/recheck and
`{"do":"hold"}` for an explicit operator hold. The daemon applies the selected
action once after resolving the question blocker; labels alone never act.

A predecessor with resumable publication, landing, approval, merge-decision,
armed-merge or repair work, or an open question, must keep its existing graph.
`handover::has_resume_checkpoint` is checked under the owner lock both before
worktree release and before publication retirement, including for earlier attempts
of the same task. Refusal leaves `released_to` and candidate ownership unchanged,
so `Runner::resume` remains available. Completed runs may retain historical
checkpoint fields without blocking handover.

A non-terminal predecessor with resumable work must resume its existing graph.
Publication retires it as `Superseded` only after a completed handover recorded
in `released_to` (the released worktree is absent), with no pending publication,
approval, merge decision, armed merge or repair checkpoint. That handover already checked clean worktrees
and branch tips and prevents the old graph resuming. This is the narrow rule for
an interrupted `gating` predecessor with no work left: it cannot block successors
forever once its worktree has actually transferred. Retirement preserves the
immediate `released_to` audit link: A→B→C does not require rewriting A→C, because
A has no graph to resume after its completed A→B handover. Each publisher still
passes its own liveness and pending-checkpoint checks. Handover holds the old
run's owner lock from its fresh read through deletion or rollback, so publication
cannot observe a half-completed transfer and driver claims cannot race it.

PID absence alone is still unknown for a legacy record. Such a run can be resumed
through the existing graph; an actual execution exit or park establishes stopped
driver evidence for a later handover. Never certify a legacy driver dead merely
because its old format did not record a pid.

Auto-merge is disabled before replacing the head. Successful publication saves
the new run's pushed SHA and PR record,
then marks *transferring* predecessors `pr_taken_over_by` (idempotently); their PR
records remain history and lifecycle writes still propagate to them. Reports and the
web show them as superseded, and they cannot re-enter the graph or land.

**Two sets of predecessors.** Every stopped run sharing the task head and
git-common-dir is scanned (non-terminal runs must satisfy the handover rule
above), locked and liveness-checked (an active or unknown
driver still refuses publication), and its `pr_pushed_head` is a candidate for
the push lease. Only a predecessor whose recorded PR is the *same open PR* being
published (`pr_head::transfers_ownership`: same url, state not merged/closed) is
superseded. A merged or closed run, a run pointing at another PR, and a run with
no PR record (ownership unknown, including `pr_publication_pending`) stay history:
no `pr_taken_over_by`, no takeover comment, no deputy-task supersession. The lease
no longer depends on `updated_at` order: with no own `pr_pushed_head`, a remote
head equal to any scanned predecessor's recorded push is accepted as the explicit
`--force-with-lease` value. Accepted trade-off: a person who resets the head to a
SHA magi once pushed can be overwritten. `dupes` drops the task-head claim of a run
whose own PR is merged/closed, since such a run is no longer superseded.
A takeover comment preserves the link between attempts. Writes are not atomic
with the push: a saved push lease permits a subsequent publication retry;
an unrecorded successful push fails closed rather than guessing ownership.

**Publication details.** A review-only run publishes to the task head only when it
inherited `pr_head` from an earlier attempt of the task whose work is the
reviewed branch (`Runner::review_taking_over`); a legacy `magi/<run>/<label>`
PR or a hand-named branch keeps its own head and adopts its own open PR. Auto-merge
is disabled on a reused PR only when `autoMergeRequest` is set. The takeover
comment is best effort. A run whose `pr_publication_pending` is set is resumed,
never re-competed: `daemon::exhausted_review_budget` does not count it as spent.

The new run owns its own land rounds and budget (`graph.land_rounds`), review
findings, contested hand-off, approval, and armed head. None is copied from the
predecessor. Checks start unknown and land awaits the newly pushed SHA before
deciding. Follow-ups are filed only after this run confirms merge; the old
run's deputy tasks naming this PR remain held with a `[superseded]` reason.

**A stopped `Ready` owner remains terminal.** The bounded PR observation
pass compares the recorded base SHA with a freshly fetched base tip and
requires a `DIRTY` or `BEHIND` open PR. Both SHAs appear in the attention
detail and the `stale-pr:<run>` warning notice, independently of the old
run's base-sync budget. Recover its task with `magi task recover-pr <task> --pr
<url> --head <public-full-sha> --disposition land`. The successor selects
the public implementation by lease, rebases locally, and verifies before
updating the same PR. A content conflict stops with the exact head and
base tip for `magi task grant-repair --kind base-conflict`; it is not an
automatic fixer dispatch. Fresh landing approval is mandatory. Unknown
forge observations neither authorize recovery nor erase the stale marker.

Legacy PR heads (`magi/<run>/<label>`) are not migrated or automatically closed
by task-head publication; existing evidence-based closure rules still apply.

**Conditional owner approval for internal review objections.**
`land::approval_reasons` is the dedicated merge approval policy, independent
of repair-choice availability. `graph.land_approval` asks about every merge.
`graph.hold_contested_merge` (default on) asks when open Major-or-above
findings OR a final rejecting vote remain, including a reject with zero Major
findings. Final votes come from `ReviewRound::final_votes`: an answered
reconsideration replaces the initial vote, otherwise the initial vote stands.
The historical `ContestedHandoff` record describes the narrower AND case;
it is evidence, not the approval policy.

With both controls off, ordinary new approvals are skipped. Existing questions
and owner decisions cannot be bypassed by changing settings. Merge repair
always requires a fresh owner decision, even without a changed head. Silence
and hold never merge; head binding and owner authorization still apply.
Question text and the phone panel snapshot all applicable approval reasons,
final votes and reasons, and last-round internal findings including Minor.
Deputies use the saved question evidence, never infer a legacy question's
original reason from current settings. External PR comment resolution is
separate from internal findings; fixer adoption reports and a green gate do
not establish individual finding resolution.

**Every land decision is about the head magi observed, never an older one.**
After a push (a fix round or a rebase) `land` remembers the pushed SHA and
decides nothing until the pull request points at it *and* the rollup's commit
(`commits`, last entry) is that same head; `bound_head` returns `None`
otherwise and the loop re-polls, bounded by `WAIT_CEILING`, then stops naming
both SHAs - never a merge. The merge itself is `gh pr merge
--match-head-commit <observed sha>`, so a push between the look and the merge
is refused by the forge, and a refusal after which the head differs goes back
to observing without failing the run. The non-required-red policy is
unchanged. The successfully pushed SHA is persisted as `pr_pushed_head`, so
a resume also awaits that head. `gh` truncates `commits` near 100 entries, so
a very long pull request waits out the ceiling and stops (the safe direction).

**A conflict is a rebase, not a fix round.** `Step::Rebase` is decided before
the checks, because every check on a branch that cannot land is an answer
about a state that cannot land. It is bounded by the same budget as a fix and
spends none of it, since the change is not what is wrong. The rebase happens
in a throwaway worktree - this repository is jj-colocated, so a rebase in the
primary tree would move a detached `HEAD` under the operator - and pushes with
`--force-with-lease`, so a person's push to the same branch fails the step
instead of being lost. A rebase that conflicts is handed to the fixer seat
(`rebase::rebase_with_fixer`, shared by `graph::Runner::sync_to_base` and
land): the conflict is left standing in the throwaway worktree and the agent
resolves it and runs `git rebase --continue`. magi never resolves a conflict
itself. The budget is `graph.review_rounds`, counted in
`RunState::rebase_fixes` and saved *before* each call (so a park or crash
cannot hand a round back), shared by both callers, and touching neither the
task's attempts nor land's own rebase budget. An observed machine outage
retains the scratch rebase and its original index baseline, records
`RebaseFixRecord::outage`, and stops with a resource block instead of a
permanent conflict. Such records do not spend the conflict-round budget.
A round is judged by what git
says - rebase no longer in progress, nothing unmerged, no markers left in a
path that conflicted, the base an ancestor of the result - never by the
fixer's report. `git::rebase_start` records HEAD after each pick with
`--empty=drop --exec` and saves Git's exact pick list at the first conflict
in scratch-local gitdir files. Keep the todo order and recording exec commands
intact across fixer turns and resumes. Only picks whose HEAD did not advance
need content verification (`absorbed_in_result` permits later branch edits).
Missing or inconsistent records stop the rebase; author/date/subject matching
is not evidence of survival. Whether the tree builds is left to the review
and gate that follow. When the rounds are spent, the fixer hit its quota, or it could not
finish, the branch ref is restored, the worktree removed and the old
behaviour applies: `base_sync.conflict` (or land's `stop`) carries what was
tried - rounds spent and the paths still conflicted - for the conductor to
quote, and a person decides.

**A pull request is a hand-off, not a failure.** `settle` takes `left_pr`, and
a `Blocked` run that opened one holds its task instead of requeueing it. Run
01c2 spent two and a half hours on a competition, opened a green pull request,
and had the whole thing re-competed four seconds later because `land` read
`checks: unknown` on a pull request GitHub had not yet attached workflow runs
to. Two rules came out of that, and neither may be dropped:

- **Unreadable is not absent.** `land::CHECKS_GRACE` waits three minutes before
  believing a pull request has no CI. Refusing to merge without a signal is
  right; concluding there will never be one four seconds in is not.
- **Work that exists is never re-competed.** The artifact is on a branch
  waiting for CI or a person. A retry races a second branch against the open
  pull request and bills the whole roster again.

**A re-ask is not the original job.** `graph::retry_budget` gives a nudge a
quarter of the node's timeout, because a seat that already did the thinking
only has to restate it. Two judges restated a ranking in 41 and 133 seconds
while a third sat on a resumed session for eleven minutes, on the full 1200s
budget it had inherited - one stuck nudge nearly doubled a judging round whose
other seats had long finished. A retry that re-sends the whole prompt, because
the seat kept no context, keeps the whole budget: that one really is the job
again.

## Landing a run's winner by hand

A candidate branch holds one commit, subject `magi: candidate A (uncommitted
work)`. `gh pr merge --squash` prefers that commit's message over the PR title
when there is only one commit, so `main` ends up reading
`magi: candidate A (uncommitted work) (#16)` — which says nothing about what
landed. Pass the subject explicitly:

```sh
gh pr merge <n> --squash --delete-branch --subject "feat: what it actually did"
```

Also **rebase before opening the PR**. A run branches from the commit it
started on, and anything merged in the meantime shows up in its diff as a
deletion — the first autonomous run appeared to delete a test that had landed
while it was thinking. `magi run --merge pr` builds its title from the first
line of the body and is unaffected; this is only the hand-driven path.

**A non-zero `gh pr merge` does not mean the merge failed.** In this
repository it usually means the opposite. jj keeps git HEAD detached, so
`--delete-branch` finishes with

```
could not determine current branch: failed to run git: not on any branch
```

*after* GitHub has already merged. Every hand-driven merge in this repo prints
it. Check `gh pr view <n> --json state` — or `git log origin/main` — before
concluding anything, and never re-run the merge on the strength of the exit
code. `land::merged_after_all` is that rule for the unattended path: run ec12
landed pull request 28 and recorded `ok: false`, and its task was held waiting
for a merge that was already in `main`.

**When magi never got as far as opening a pull request at all** - `gh pr
create` itself failing (run 2963's title was over GitHub's 256-character
GraphQL limit for `createPullRequest`), a dead token, `gh` unreachable - there
is no PR for `land::merged_after_all` to recover through, because none of
magi's own machinery ever ran against one. If a human (or an agent acting for
one) then opens and merges a *different* pull request from the same branch by
hand, the run's own record is stuck exactly where `merge` left it: `status`
never becomes `Merged`, `merge` keeps recording the create failure, and the
run sits in the web UI's "In flight" section (and the terminal deck) forever,
usually with a `superseded_by` pointing at whatever later run actually got
the task done. `magi task done` closes the task; it never touches the run.

`magi fold --merged <pr-url>` is the fix: it reads the pull request back with
`land::lifecycle` (refusing outright if it is not actually merged - never
guess from a URL alone), then feeds it through `land::land` exactly as the
automatic post-merge loop would have, which rewrites `status` and `merge` to
match reality before the usual `fold` cleanup runs. **This path never calls
`bump::after_merge`** (`src/bump.rs`) - that call is made only from
`graph::Runner::run_land`, which a manually-corrected run never passes
through - so a release version bump the change might have earned is not
filed automatically even after the correction; request one by hand if the
change warrants it. Fixing that gap is future work, not something this
correction path attempts.

## A run record's `pr.state` is the last value *its own* land loop polled

A run handed over (`released_to`) or left blocked while another run landed the
same pull request never hears about it, so its record said `open` forever (7 of
9 such records on one machine were merged on the forge). Three layers, cheapest
first, none of them optional:

- **Source.** `land::land` (merge, already-merged, closed) calls
  `land::write_pr_state_through`, which rewrites `pr.state` on every *other
  terminal* run of the same repository naming the same url / number (never a
  non-terminal run, never one a live daemon claims, only a record still saying
  `open`, only `merged` / `closed`), through `RunState::save_under`, best effort.
  `magi fold --merged` goes through `land`, so it writes through as well.
- **Repair.** `magi fold --repair-prs` (idempotent) asks the forge about each
  distinct pull request a terminal run still records as open and rewrites the
  merged / closed ones; an open one or an unreadable forge changes nothing. The
  janitor (`clean::housekeep`) runs the same pass, capped at 5 lookups a pass.
- **Guard.** `dupes::Staleness`: a recorded-open PR on a *terminal* run claims
  only if its run was not released to a readable successor and the forge (one
  lookup per number, at most 5, none after the first failure, 5 s each) does
  not say merged / closed. Unreadable keeps the claim - claiming too much is
  the cheap error. Records written before the repair stay safe through this.

The web run page shows a finished run's recorded-open PR as "last seen open"
(`landView` in `app.js`), never as live landing state.

Remaining gap: the write-through only reaches runs under the same magi home, and
a run that was *not* terminal when the PR landed keeps `open` until it ends and
the repair / janitor pass reaches it.

## A merge must not take open findings with it

`src/followup.rs` files the findings a run's last review round left open as
queue tasks once the pull request is confirmed merged. The merge itself is
never blocked or changed by it (`land_approval`, `review_rounds` untouched);
`[graph] file_followups` (default on) switches it off.

- **What is filed.** Read from the last `ReviewRound` directly, never from
  `open_findings()` (empty on a clean round) or the fixer's report: every
  Major-or-above finding, plus every finding of a seat whose *final* vote
  (`final_votes()`) was reject - a vote has no per-finding reasoning, so that
  seat's Minor/Nit come with it. **Other Minor/Nit are not filed**; they are
  listed in the pull-request comment only.
- **Grouping is deterministic, never an agent call.** Same file with lines
  within 5 of each other, or, with no file, the same normalized title. One
  task per group, carrying every finding's full text.
- **Idempotent three ways.** The task id is derived from run id + the group's
  finding ids and written with `Queue::create_new` (never `put`, which would
  rewind a task that has since run); the queue is scanned for tasks whose
  `FollowUp::run` is this run; and `RunState::followups` remembers what was
  filed, so a completed or deleted follow-up is not recreated. Tasks found by
  the queue scan are written back into `RunState::followups`, so a crash
  between filing and the state save loses no record.
- **Attribution.** `Source::Agent { run, node: "followup" }` plus
  `Task::followup` (`queue::SCHEMA` 8). Anything counting agent-filed tasks
  from `MAGI_RUN` must look at `node`. Filed `solo`, through the normal
  attempts accounting. `dupes::check` is deliberately **not** run: the
  instruction names the merged pull request, which it would refuse.
- **Depth cap.** `Task::followup.generation` (ordinary task 0); a task of
  generation `MAX_FOLLOWUP_GENERATION` (2) files nothing and the event says so.
  The daemon records the task's generation in `RunState::followup_generation`
  when it starts or resumes the run, so deleting the parent later cannot reset
  it; a run with an origin task whose depth was never recorded and whose task
  is gone is treated as at the cap (nothing filed), never as generation 0.
- **The approval deputy's tasks are released, and deduped against these.**
  `followup::after_merge` first calls `settle_deputy_tasks` (and again after
  filing when the switch below is off). A candidate is a task that is `Held`,
  has no `followup`, has `Source::Agent { run: <this run>, node: "deputy" }`
  and a hold reason (manual or machine) naming this pull request (`names_pr`,
  bounded number or URL); nothing else is ever touched, never by text
  similarity alone, and the conditions are re-checked under the queue's lock
  (`Queue::modify`). Release is one queue write: `Task::release` plus a
  `FollowUp` stamp (generation = parent + 1), so it happens once, survives a
  restart (a held task is no longer a candidate; `RunState::deputy_followups`
  is rebuilt from the queue) and counts for the cap. At
  `MAX_FOLLOWUP_GENERATION` the task stays held with a `[generation cap]`
  reason. `[graph] release_deputy_followups` (default on) switches the
  release off; it is independent of `file_followups`, which still only
  governs automatic filing.
- **Two paths, one run.** A deputy task and an automatic follow-up cover the
  same finding when the deputy task names the finding id, names a `file:line`
  within the 5-line window, or has the finding's normalized title; matches
  widen to the whole defect group. The order does not matter: if the
  automatic task is still queued the owner's deputy task wins and the
  automatic one is held (`[superseded]` reason); if it is running, done or
  otherwise not idle, the deputy task stays held with a `[superseded]`
  reason naming it. Nothing is deleted, an event is recorded on the run, and
  the reason is the note on the dropped task. A released deputy task stamps
  its findings, so `file` reports them as covered. Held duplicates left by
  runs merged before this existed are not cleaned up: it only runs at merge.
- **Best-effort.** `followup::after_merge` returns `()`, records failures as
  run events and never touches `status`. It is called from
  `Runner::run_land` after `bump::after_merge`, independent of it, and from
  `land::correct_merge`, so `magi fold --merged` and the janitor's external
  merge reconciliation file follow-ups too.
- **Visibility.** A `filed N follow-up task(s): ids ...` event, a "follow-ups"
  section in `magi show`, task links on the web run page, and one English
  comment on the pull request (marker `magi-followup run=<id>`), posted only
  when something is filed, and retried by a re-entered `land` if it failed.
  The child links back to its parent too: `web::followup_origin` resolves
  `FollowUp::origin_task` (falling back to the merged run, then to no link
  at all, never a dead href) once per task page, and the task page shows it as
  the flow chart's first node (`kind: "followup"`, edge "open findings ..."),
  a "Follow-up of" block and a "follow-up" chip on the Queue card. A task whose
  *source* is a chat keeps the chat node first and the follow-up node second;
  an inherited `Task::origin_chat` alone adds no chat node. The pull request
  is the one raw value, passed through `forgeUrl()` in the client.

## GitHub text posting gate

`src/github_text.rs` checks titles and bodies before magi posts or edits GitHub
text; this is a gate, not a prompt. `[graph] github_text_guard` defaults to true.
Language checks exempt code and quoted original tasks; sensitive data is always
scrubbed, including those sections, using the shared rules in `src/scrub.rs`.

`[graph] github_language` (default `"en"`) names the language of pull request /
issue titles, bodies and GitHub comments, independent of `[graph] language`
(operator prose). A non-English value is an **intentional, explicit exception**
to the kata English-text rule and switches off only the language gate:
`github_text::check_for` drops `TitleLanguage` / `BodyLanguage` (sensitive data
and scrubbing always stay), `judge_language` spawns nothing, `prepare_with`
never swaps in `NEUTRAL_*`, `vet_title` skips the language check, and the
title heuristics (`english_title` / `english_subject`) accept non-ASCII.
`Graph::language_gate` / `github_english` and `lang::is_english` are the single
deciders. Prompts use `prompt::github_rule` (English output is byte-identical to
`github_english`, heading `GITHUB_ENGLISH_HEADING`; otherwise
`GITHUB_LANGUAGE_HEADING`). Commit messages are always English. Fixed text magi
writes itself (`NEUTRAL_*`, follow-up and land comments, bump PR body and
reason prompt) stays English.

## A withheld pull request title or body is asked about, never silently replaced

`graph::Runner::guarded_pr_message` used to swap a title or body the posting
gate rejected for `NEUTRAL_TITLE` / `NEUTRAL_BODY` and tell nobody; a merged
squash commit then carried "chore: update repository". Now, after the one
rewrite attempt (language violations only; a rewrite cannot fix sensitive
data), a still-rejected text (language rules and sensitive data) goes to the
owner through `ask::Questions`. The gate has many false positives and the
question is read only by the owner, locally, so it offers to post the
**original**. A field withheld only for sensitive data is redacted in place on
fallback; a language-withheld field becomes neutral.

- **The question** (`github_text::ASK_NODE` `github-text`, seat `posting-gate`)
  has no `cwd`, `answer_timeout` set, and a fixed `asked_at + answer_timeout`
  clock (`deputy::fixed_clock`), so the waiter ignores it and a Generic deputy
  may serve it. Choices: `use fallback` (post the FALLBACK text),
  `post original` (post the ORIGINAL text of every withheld field,
  whatever rule fired, past the gate), `use rewrite` when a usable rejected
  rewrite exists (post both saved fields unmodified, past the gate), and, when
  the title is withheld, `use my text` (the replacement title is the owner's latest operator say,
  sent before picking the choice; no new `Question` field, `ask::SCHEMA`
  unchanged). The detail is English, keeps the "What triggered each rule"
  diagnosis, and shows for each withheld field the ORIGINAL text exactly as the
  agent wrote it next to the FALLBACK text, in fences longer than any backtick
  run in the text. `github_text::fallback_text` is the one function that
  produces FALLBACK, for the display and for the posting alike. The original is
  **not** redacted or hidden in the question (the old "shown only if `scrub`
  leaves it unchanged" rule is gone; do not bring it back): it is shown up to
  `SHOWN_MAX_CHARS` when the artifact file holds the full text, in full when
  that file could not be written. The artifact
  (`github-text-<fingerprint>.md`, ORIGINAL, FALLBACK and optional REWRITE,
  full text) stays in the run directory. The retry question after a rejected
  replacement title compares the same original and names only the replacement's categories. Only the
  summary line follows `[graph] language`. Nothing of this reaches a remote
  surface: `ask::notify` / notices send the summary only, and the event log
  never records the text (only field names, e.g. `posting the original text
  for: title, description`). The detail is readable by the Generic deputy (an
  agent CLI); accepted, because the agent wrote the text in the first place.
- **Web comparison metadata is display-only.** `Question::posting_comparison`
  (ask schema 9, optional for older questions) records actual scrub edit ranges,
  composed across both redaction passes. `QuestionView` checks UTF-8 boundaries,
  unchanged intervals and the generated Markdown comparison before exposing
  fragments. The UI uses text nodes and matching numbered markers, keeps the
  artifact excerpt limit, and identifies omitted spans. Language fallbacks link
  the whole field to one replacement group, while retaining each sensitive
  trigger as a separately numbered original span. The fallback lists those
  markers as group members, without implying a separate replacement span.
  Never use these ranges or markers
  to construct a post or interpret an answer. The renderer regression check is
  `node --test tests/posting_comparison.mjs` (no installed packages needed).
- **The run parks, the daemon resumes it.** `merge` returns before pushing or
  opening anything with `parked = true`; `daemon::land_resume_state` reads the
  `github-text` question for such a run (told apart from a land approval by
  `RunState::github_text`, not by status), abandons it at the deadline, and
  resumes as soon as it is answered. Silence, abandonment and `use fallback`
  all end in the FALLBACK text, so an unattended run still finishes and only
  the withheld field is replaced. Needs `magi serve`: a run started in-process
  with no loop alive waits in `daemon::run_claimed` (claim held, `land_resume_state` polled every 15 s) and finishes itself at the answer or the deadline; only Ctrl-C leaves it parked for a later `magi serve`.
- **`post original` overrides the gate, for the fields it was chosen for.**
  `settle_withheld` records `GithubTextChoice::Original` (`GithubTextAsk::choice`,
  `#[serde(default)]`) and `resolved` before anything is opened, then takes
  `pr.title` / `pr.body` as written for the withheld fields (fields that were
  not withheld still go through `prepare_with`). An adopted open pull request's
  title is refreshed through `land::set_pr_title_verbatim`, which skips the
  re-scrub that `set_pr_title` applies. The original is not stored in the run
  state: `settle_withheld` is only entered with a matching fingerprint, so `pr`
  is the text that was asked about.
- **Rejected rewrites stay available.** `GithubTextAsk::rewrite` stores an optional
  `GithubTextRewrite` with `title`, `body` and `failed` rule categories, after
  scrubbing and run marker insertion. Empty or malformed output and agent failure
  leave no rewrite. The English question shows REWRITE with remaining rules and
  diagnostics. When a rewrite exists all three versions show both fields,
  using the same excerpt limit and fences; its local artifact holds the full
  pair. `use rewrite` saves
  `GithubTextChoice::Rewrite` before posting and uses both saved fields without
  another gate, including a title that was not originally withheld. Adopted PRs
  update both fields through `set_pr_text_verbatim`, even when the title already
  matches; an edit failure blocks the run. A missing rewrite falls back, as do
  silence, timeout and abandonment. Restart and retry reuse the saved pair;
  no text is copied into event messages or notifications.
- **A deputy or chat records `post original`, `use rewrite` or `use fallback`
  as the owner asks**, by *label* (never position: the retry question has the
  same choices). No wording check applies. `github_text::deputy_brief` is
  appended to the Generic brief for this node and explains what each choice
  publishes.
- **A replacement goes through the same gate** (`github_text::vet_title`, with
  the `language_judge` when configured). Sensitive data is rejected, never
  redacted into text the owner did not write. A failing reply gets one more
  question naming the categories; the second failure falls back.
- **Once, and across restarts.** `RunState::github_text` (`GithubTextAsk`,
  `#[serde(default)]`, `run::SCHEMA` unchanged) holds the fingerprint of the
  rejected text, the question id, `asks` (max 2) and `resolved`. The rejected
  rewrite, when available, is saved with the question id before the question is
  written; `resolved` is saved before the pull request is opened. A resume with
  the same fingerprint skips the judge and the rewrite and asks nothing new;
  a different text retires the old question and starts over.

## Public pull request prose is independent of internal reports

`graph::Runner::summarize_change` runs in both full and review-only runs before
posting a PR. The read-only `change-summary` seat uses the synthesizer chain to
read the final HEAD diff against the merge-base with the remote base and nearby
code. `pr_outcome::summary_evidence` supplies structured review/verification
facts, open findings and decline reasons for independent paraphrasing; fixer
notes and candidate reports are never public body material. Their originals
remain in RunState and local artifacts in the operator's language.

**GitHub-bound seats override the operator's CLI answer language.** The
change summary, the description rewrite and the release-bump decision run
with `agent::for_github_text`, which for claude adds
`--settings {"language":"<github_language>"}`. claude applies the operator's
user-level `language` setting (`"language": "Japanese"` in
`~/.claude/settings.json`) over the prompt's "Write ... in English": the change
summary came back in Japanese on every replay without the override and in
English with it. The other CLI kinds are passed through unchanged. Any new seat
whose answer is posted to GitHub must go through the same function.

`ChangeSummary` is reusable only for the same HEAD, merge-base and evidence
fingerprint (generation specification, GitHub language, verification and
findings). Missing fingerprints on older records force regeneration. Required
open/declined finding IDs must appear in the generated description. Evidence
snapshots are saved locally even when generation fails; failure uses the
explicit unavailable-description fallback and a resume retries. Shared resource
blocks hold before publication. The posting gate remains the final language and
sensitive-data check; its original/rewrite choices refer only to independent
public prose, never internal reports. Review rounds, verification provenance
and the run marker are appended from structured records. Local previews may
still show the task/candidate summary. A later landing fix does not edit an
already posted description.

## Approval decisions and replacement implementations

Approval choice tokens are stable; `Question::merge_target` holds the displayed
PR/head independently of localized labels. Stop actions survive head movement;
merge approval does not. Closed owner decisions retire the old execution even
before a replacement run exists. Replacement ownership stays in the same queue
task, with `Task::replacement` and `RunState::replaces` linking the attempts.
`graph.selected_implementer` pins both the implementation seats and their
fallback roster; it does not change reviewer, advisor or fixer assignments.
Append inherited review context **after** `Runner::start_naming` resolves seeds:
review evidence contains commit SHAs and must not seed the old patch into a
replacement implementation.

## Confirmed-merge folding

Confirmed merged runs (`Merged` plus `merge.ok`) reclaim their owned candidate
and reviewer worktrees through `graph::fold_run`, including the normal
`clean::fold_due` retry path for historical leftovers. Missing owned trees and
obsolete reflog/ORIG_HEAD history do not block this cleanup. Before any deletion,
`artifacts/fold-evidence/` stores unincorporated source-tip binary patches, raw change
indexes (NUL-delimited metadata/path pairs), and changed files' original blobs.
Tips proven incorporated in the fetched base (including exact squash-patch proof)
need no patch archive. The index supplies original paths/modes and blob IDs;
`blob-<id>` supplies their bytes, so reconstruct those files and apply the corresponding `<head>.patch`
without depending on surviving Git objects. This intentionally discards obsolete
intermediate history. Evidence is bounded to 128 source tips per pass, 4,096
files and 64 MiB per run; a limit or write failure retains all remaining trees.
Run metadata, review records and existing artifacts survive. Unfinished-run,
ownership, recovery-source, output-lease and Git-checkpoint protections still
apply; fold never authorizes deletion of another run's source.

## `gh` stdout and stderr separation (`land::GhOutput`)

`gh` (for example `gh` 2.105.0) can print advisory hints on `stderr` even when a
read-only `--json` or API command exits 0. `land::gh` and `chat_merge::gh`
return `land::GhOutput { ok, stdout, stderr }` (keeping `GH_REPO` stripped):

- Structured reads (`--json`, REST `gh api`, GraphQL) must check `ok` and pass
  only `stdout` to a strict parser — never fall back to `stderr` on empty
  `stdout`, never concatenate `stderr` into JSON, and never strip hint lines or
  extract JSON substrings.
- Failed invocations (`!ok`) and human-facing or mutating commands (`pr merge`,
  `pr close`, `pr edit`, `pr comment`, `run rerun`, `run view --log-failed`)
  must use `GhOutput::combined()` so actionable diagnostics from both streams
  (including `404` responses and refused-merge output) are preserved.
- Non-empty `stderr` on exit 0 is logged via `tracing::debug!` inside
  `GhOutput::from_output` without recording command arguments.

## Revised instruction on a retained run (`instruction_revision_control`)

`retry` edits only the task; a run holding an older `task_instruction_rev` stays
unresumable (`daemon::compatible_run_instruction`), and that fence is not
loosened. The one way across it is `magi task control adopt-instruction <run>
--request <id> --head <sha>` (terminal or explicit owner chat input, never a
standing or goal turn):

- Receipt phases `prepared` → `authorized` → `applied`; the same request id and
  arguments replay from the saved phase, other arguments are refused.
- Admission proves, under the task claim, owner lock and maintenance lease: a
  dead driver, latest task ownership, a newer task generation, no in-flight
  repair or owner stop, spare `land_rounds`, and local HEAD = saved
  `pr_pushed_head` = public branch = observed open PR head = `--head`.
- Adoption rewrites `instruction`/`task_instruction`/`task_instruction_rev`,
  records a `Revision`, files one `MergeRepair` on the same PR, and drops
  `land_approval`, `land_armed_head` and the head verification. Queued answers
  to the revoked approval resolve `Stale` (`approval_revoked_by_revision`). The
  existing repair path then runs the fixer, a fresh review wave, E2E and gate,
  and asks a new head-bound approval.
- A failed revision repair stays held on ordinary resume. Only completion of
  the repair bound to the latest instruction revision permits normal landing;
  explicit recovery must review the revised instruction, not reuse the old review.
- `run.pr_publication` is saved before a repair push. `land` treats a forge
  still showing the leased head as lagging only when that checkpoint, the saved
  lease, retained HEAD and the public ref all name the new commit; any other
  head still refuses with `public head moved outside this run`.

## Landing lanes: one final landing at a time per repository and target

`src/landing_lane.rs` is the only coordination for the tail of a landing. Parallel
work (candidates, initial review, ordinary tests) is untouched; the graph takes
its lane before the post-review base sync and gate, retaining it through
publication and landing. The final base look, any base synchronisation
publication, integrated check wait and merge hold a **lane**, one per canonical
forge repository (host/owner/name,
folded from any remote, SSH, HTTPS or pull request URL, so aliases and worktrees
share it) and target branch. A repository without a forge keys on its shared git
directory. Independent targets never wait on each other.

Invariants:

- **Ownership is an OS lock, never a clock.** `lane.lock` belongs to the holder
  process and disappears with it; a live holder is never displaced for running
  long, a dead one never blocks. `holder.json`/`generation` fence side effects
  (`LaneGrant::assert_current`).
- **FIFO among live waiters.** A waiter's ticket is locked by its executor; the
  lowest live ticket takes the lane. A crashed, cancelled or parked executor's
  ticket is dead and pruned by the next contender, so it cannot block successors.
  Standalone runs wait and prune themselves, so no daemon is needed for progress.
- **Durable writes.** Sequence, generation, holder and receipt records use
  `fold_evidence::atomic_write` to sync the file before atomic publication and
  sync the containing directory on Unix.
- **Hold only what must be exclusive.** `land_with` takes the grant before
  recovery, base synchronization and integrated CI, and returns it by returning
  from the function before every owner approval wait. A
  grant that had to queue forces one fresh observation (base, head, checks,
  approval binding) before merging; head and exact-head approval are re-checked
  under the grant, and a changed head goes back through the existing resync and
  re-approval path. No approval is ever created by the lane.
- **Same run re-enters.** Acquisition is keyed by run id, so publication and merge
  repair nested in the merge stage never deadlock. Never hold a lane while waiting
  for another lock that a lane holder may need; chat takes the lane after its PR
  lock with a bounded wait that ends before anything is written.
- **Waiting is free.** Lane waits end only in `ResourceBlocked` (refunded); they
  never touch `land_sync_attempts`, repair rounds or attempts.
- **No replay of an uncertain submission.** Every forge merge records a durable
  receipt (`receipts/<op>.json`: owner, head, base, PR, generation) before calling
  the forge. A readable OPEN state or successful command exit alone does not
  resolve the receipt. Even if the original executor crashes, a successor holds
  the OS lane lock while observing the predecessor's PR before accepting a grant;
  it cannot submit a different operation while a receipt remains. A terminal
  lifecycle settles the receipt. The persisted submission time, not the number
  of polls, bounds observation to 45 minutes (including accepted merge-queue
  requests). Other lanes keep going. A quarantined lane rechecks the PR on
  its next acquisition and reopens only after terminal forge evidence.
  Operators can also run `magi landing-reconcile <repository-or-pr-url>
  --base <target>` to recheck without submitting anything. OPEN or unreadable
  PRs stay fenced; cancel an outstanding request and close the PR on the
  forge before reconciling a definitively abandoned submission.

Entry points through the lane: land (disarm, base synchronization, publication,
merge), local-mode merge in `Runner::merge`, chat merge and release watcher
merge. Magi does not arm release auto-merge; outside magi, forge-side auto-merge
is governed by the forge's own head pin and branch protection.
