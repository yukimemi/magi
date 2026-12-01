# Configuration layers and the base branch

Conventions for this area of magi. `AGENTS.md` indexes these files: read this
one before changing the code it covers.

## The repo config layer is read from `<remote>/<base>`, never the working tree

`Config::discover` takes the repository layers (`magi.toml`,
`.magi/config.toml`) from the commit of `refs/remotes/<remote>/<base>`
(`git show <sha>:<file>`, one commit for both files), extracted to
`<git-common-dir>/magi/config/<sha>-<hash of repo>/` (temp dir if that is not
writable) and loaded from there; a `.magi-repo` sidecar keeps `repo` /
`repo_name` in the render context pointing at the real checkout. A primary
checkout is often stale or detached: nagi's run ce6e failed its gate on a step
`origin/main` had already dropped.

- **Order for locating the ref**, first hit wins: `[merge] base` / `remote` in
  the machine layer (rendered like a real load, so env templates and includes
  count); then the same keys probed (rendered when possible, else plain `toml`;
  nothing but `[merge]` is read, unreadable ignored) from the checkout's
  `magi.toml` and `.magi/config.toml`; then `remote = origin` and `base` from
  `refs/remotes/<remote>/HEAD`. None of them: an error naming `[merge] base`.
- **`discover` does not fetch** (it is sync and called per web request); it
  reads the tracking ref `daemon::fetch_loop` keeps fresh, so a display can be
  up to `fetch_interval` behind. **`discover_fetched`** fetches first and is
  used by everything that starts work (`daemon::attempt`, `magi run` /
  `magi review`). A failed fetch or missing ref is an error, never a fallback to
  the local file or branch; the daemon holds the task with a `[config] ` reason
  and spends no attempt. `graph::resolve_base` follows the same rule.
- **Exceptions that are not fallbacks**: an explicit `--config` is read as
  named, and a directory that is not a git working tree (no branch to be stale
  against) reads its files from disk.
- A repository layer that mentions `include` gets the whole commit tree
  extracted (`git archive | tar -x`) so relative includes resolve against the
  same commit. The cache directory is built under a temp name and renamed in:
  never write into it in place, concurrent `discover`s read it. Settings
  (`view` / `save`) propagate an unreadable ref as an error instead of an empty
  layer list. Out of scope, still local-checkout reads: `release_local`'s
  `Cargo.toml`.
- Tests that start a run need a remote: `tests/common::fixture` pushes `main` to
  a local bare `origin`.

Approval policy has one additive exception: existing-branch reviews read literal
`graph.land_approval=true` and `graph.hold_contested_merge=true` from the pinned
reviewed commit's `magi.toml` and `.magi/config.toml`, again at the landing head.
Effective values are ORed with base policy and retained across resumes and later
removals. Only these allowlisted switches are read; includes and templates are
not evaluated. Gate, e2e, roster and prompts still come from the base layers.
Question evidence and run events retain the source file and commit.

## Candidate hooks belong to the linked worktree

Prep writes `core.hooksPath` to the candidate's `config.worktree`, not via
`git config --worktree`: that option can select the shared config when
`extensions.worktreeConfig` is off. Extension ownership is journaled by run
directory under the common Git directory, under the same cross-process lock
as Git format changes. Never disable it while a retained checkout still has
per-worktree settings (including `core.excludesFile`).

Housekeeping repairs unrecorded legacy shared and verified candidate hook
paths only when the path names this home's run hooks directory, its regular
`commit-msg` file has magi's known header, and the run is proven stopped in that repository under
the ownership and execution locks. Journaled settings still require their
write receipt. Resume checks legacy candidate settings before regenerating the
hook. Other unrecorded settings require explicit `magi repair-hooks`
authorization; included configs are never changed.

## `[worktree] setup` products are hidden, not committed

`src/worktree_setup.rs` runs after every worktree magi creates (candidates,
judges, advisors, reviewers, under-review, operator-fix; not the rebase or
release throwaways). Conventions that nothing but this note enforces:

- **Products are hidden per worktree.** Untracked paths left by setup are
  listed in `<worktree git dir>/magi-setup-paths` and pointed at by a
  per-worktree `core.excludesFile` (needs `extensions.worktreeConfig`, taken
  through `git::acquire_worktree_config` in `prep`; best effort elsewhere).
  `git::commit_all` / `rescue_commit` additionally `reset` those paths. Never
  hide them in the shared `info/exclude`: that changes the operator's checkout.
- **Setup may not change tracked files** (`seal` fails the worktree), which is
  what stops a `kata apply`-shaped step.
- **Reviewer seats re-run setup after every `reset_detached`** (`clean -fdx`
  wipes the products). A failed prep removes everything it created so a resume
  starts over.
- The command's environment has `MAGI_RUN` / `MAGI_NODE` removed (blindness).

## The base branch is the remote's default, never the checkout's

`git::merge_base_branch` is the one place that names the base. Order: an explicit
`[merge] base`; else the branch `refs/remotes/<remote>/HEAD` names; else one
`git remote set-head <remote> -a` (moves only `refs/remotes`) and a re-read; else
an error telling the operator to set `[merge] base`. **Never `current_branch`**:
jj keeps the primary HEAD detached and a checkout can be arbitrarily stale.
`Config::discover` shares the pure `git::remote_head_branch`, and
`discover_fetched` calls the same resolver first, so the branch magi reads its
config from and the one a run branches off cannot disagree. A repo whose default
branch is not the intended base must set `[merge] base`.

- Everything that acts (`start_naming`, `review_taking_over`, `resolve_base`, the
  approval panel's diff and log, PR-mode `merge_is_empty`, the conductor's
  "already in the base?" fact) reads `<remote>/<base>` and treats an unreadable
  one as unknown (a hold, an error, or "less evidence"), never as the local
  branch. Display of history uses the SHAs the run stored.
- The `is_clean` warning in `start_naming` is gone: nothing reads the working
  tree any more, so "uncommitted work is not part of this run" informed nobody
  and a failing `git status` could only block a start.
- **Exceptions that are not fallbacks**: `MergeMode::Local` (really writes to the
  primary checkout, so its `current_branch` / `is_clean` guards stay) and
  `refs::commit_for` (reads a *named* local `magi/...` candidate branch).
  `release_local` / `bump` read a worktree pinned to a commit.
- Test fixtures: `tests/common::fixture` pushes `main` to a bare `origin`
  without setting `origin/HEAD`; the resolver recovers it, so leave it unset to
  keep that path covered.

## teravars renders the whole config file

`Config::load_layers` runs every layer through teravars, so:

- **Comments are stripped before Tera renders** (teravars >= 0.2.2), so a
  comment may quote `{{ ... }}` or `{% ... %}` freely — it is gone before the
  template parser sees it. Before 0.2.2 the opposite held: `# see {{ system.* }}`
  was a render error, not a comment, and `Config::starter_toml` warned about it.
- **Rendering happens before TOML unescaping.** `value=\"/tmp\"` inside a TOML
  string reaches Tera as `value=\"/tmp\"`, backslashes included, and fails. Use
  single quotes: `value='/tmp'`.
- **teravars ships `system.*` and `vars` only.** magi adds `env`, `repo` and
  `repo_name` to the context in `load_layers`; there is no `env` upstream.
- **`[vars]` stays in the merged table**, so `load_layers` removes it before
  deserializing — `Config` has `deny_unknown_fields`.
- **`env` is keyed by the OS's exact spelling.** Windows reports `Path`, POSIX
  reports `PATH`, and `std::env::vars()` passes that through verbatim into a
  case-sensitive map, so a config or test written against `{{ env.PATH }}`
  passes on one runner and fails on another —
  `env_is_available_to_templates_with_a_default` learned this from a red
  `test (windows-latest)`. Name only variables you set yourself, and always pair
  them with `| default(...)`.

## origin/main is kept fresh by its own task, and only refs/remotes move

`daemon::fetch_loop` runs `clean::fetch_origins` every `[repos] fetch_interval`
seconds (default 600, `0` disables) over the checkouts `magi repos` lists. It
is `git fetch origin` and nothing else, so only `refs/remotes/origin/*`
changes: never a branch, HEAD, index or working tree (primary checkouts are
detached and often dirty). It is its own task rather than part of the janitor
because the janitor only runs on idle ticks, so `origin/main` would go stale
during a long run, and a slow remote must not hold up the poll loop. Failures
and the 30 s per-repo timeout are warnings; `talk::briefing` tells the Chat to
read code from `origin/main`.
