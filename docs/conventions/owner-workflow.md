# Owner's workflow notes

Conventions for this area of magi. `AGENTS.md` indexes these files: read this
one before changing the code it covers.

## What stays with the human

The graph implements intent; it does not decide what magi is for. These do not
go into a task file:

- **The rules and conventions themselves**, this section included. A candidate
  that could rewrite the standard it is judged against is not competing.
- **The task statement.** A vague task buys three vague candidates and a
  coin-toss tally. Write the mechanical constraints exactly and leave the design
  open — that gap is where blind judging does its work.
- **Visual and UX judgement.** No judge sees a rendered SVG or a running TUI.
  Someone has to look at the real thing on a real terminal.
- **Destructive or irreversible operations.** Three candidates run unattended
  and in parallel, and no node stops to ask. Anything that outlives deleting a
  worktree is not something to hand to three of them at once.

## Every friction with magi gets fixed

- If using magi is annoying, fix it, however small the fix looks. Left alone,
  the tool stays as inconvenient as the day it was written, because the one
  person who notices has memorised the workaround.
- **Changes to magi itself are made directly** (an interactive omp or other
  agent session in a renri worktree), not as magi tasks. A task that edits
  magi's own recovery, landing or review machinery is gated by that same
  machinery, which is how earlier fixes stalled on the stops they were meant to
  remove. Queue magi tasks for other repositories and for work worth competing
  over. Direct changes still go through `magi review <branch> --merge none`.
- **No new safety machinery by default** (budgets, receipts, one-shot
  reservations, extra hold kinds). A stop magi caused itself retries on its own
  and stops only when it is not making progress (see
  `docs/conventions/queue-daemon.md`, "Machine stops retry while they make
  progress"). Prefer deleting a guard to adding one; a wrong action is
  reverted (owner decision, 2026-10-23).
- **One change per competition.** Bundling unrelated fixes into one task makes
  the diff unjudgeable and the statistics meaningless.
- The examples already collected, which are the queue to work from:
  - Per-node durations are absent from the report, so the numbers had to be
    computed by hand out of `run.json`'s `events` with `jq`.
  - For the ten minutes the implementation nodes ran, `magi show` printed
    `0 files, 0 commits, 0s` for all three candidates. Telling a live agent from
    a dead one meant a human checking file mtimes in the worktrees and the
    absence of `artifacts/*.out`.
  - An opencode judge dropped out on a permission refusal, and the report showed
    it only as one ranking fewer.
