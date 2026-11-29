# Cross-cutting invariants

Conventions for this area of magi. `AGENTS.md` indexes these files: read this
one before changing the code it covers.

## Facts duplicated with no compiler in between

- **Prompt phrasing is load-bearing for the tests.** `tests/common/mod.rs`
  dispatches its mock agent by grepping the generated prompt for
  `Final vote`, `deliberation round`, `independent judges`,
  `reviewers of a patch`, `Your patch was reviewed`, `Your revote`. Rewording a
  prompt heading in `src/prompt.rs` breaks the end-to-end tests — which is the
  intended alarm, but update both sides together.
- **`blind.strip_lines` is consumed twice**: as case-insensitive substrings by
  `blind::strip_attribution`, and as generated `sed` addresses by
  `blind::commit_msg_hook`. Entries must stay plain literals, not regexes.
- **Conversation titles are read in two places**: `talkOpener` / `firstLine`
  in `assets/ui/app.js` and `web::talk_search_doc`. Both prefer `Talk.title.text`,
  falling back to the first non-empty line of the first operator turn (96 chars).
  `src/talk_title.rs` counts operator/persona exchanges by sender provenance:
  initial successful reply, then five exchanges since the last attempt, even
  when generation failed. Manual titles survive automatic updates and stale saves.
- **`run::SCHEMA`** must be bumped whenever a `RunState` field changes meaning,
  or a resumed run will half-read someone else's state file.
- **The settings screen writes the machine layer only** (`settings::save`, path
  from `Config::machine_layer`, never from the request) and validates by
  re-loading the layered config with the proposal standing in for that file.
  It has no `toml_edit`: `settings::patch_role` is a line patch of `[roles]`.

## Invariants the blindness rests on

- Competition branch names carry the **label**, never the agent id
  (`RunState::branch_for`). Queue competitions publish to `magi/task-<task id>`
  initially, then `magi/task-<task id>-assignment-<generation>` after reassignment
  (`RunState::task_pr_branch`); neither label nor agent identity appears in
  that public head. Review-only and taskless runs keep their existing head;
  an invalid task ref falls back to the candidate branch.
  A judge inspecting `magi/<run>/B` with git must not be able to infer authorship.
- Sessions are keyed by **seat**, never agent id (`SeatState::key`). The same
  model may implement and judge in one run; its judge seat must never have seen
  the implementation.
- Rescue commits use a neutral identity (`git::commit_all`). A real `user.name`
  would name the operator; an agent-configured one would name the vendor.
- `blind::redact` must never rescan its own replacement. It once did, and
  `[REDACTED]` contains the letters of `codex` and `cursor` — an infinite loop.
