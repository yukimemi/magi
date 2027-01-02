# Web UI and TUI

Conventions for this area of magi. `AGENTS.md` indexes these files: read this
one before changing the code it covers.

## The TUI: pure state, one render function, one terminal function

`src/tui.rs` keeps `App` as pure state with pure transitions, `draw` as the only
function that knows ratatui, and `run` as the only one that touches the real
terminal. That is what makes selection clamping, filter cycling and modal-help
behaviour unit-testable, and it is why the frame tests can use
`ratatui::backend::TestBackend` instead of a PTY.

Three things that are load-bearing:

- **`disable_raw_mode` runs LAST in `TerminalGuard::drop`.** On Windows the
  console-mode restore performed while leaving the alternate screen replays a
  snapshot taken *after* raw mode was enabled, so disabling raw mode first lets
  that restore put the cooked bits back to their raw values and strands the
  whole console after magi exits. Learned in yukimemi/shoka; do not "tidy" the
  order.
- **Quit is checked before anything modal.** A help overlay that swallows
  `Ctrl-C` is how a TUI earns a reputation for trapping people;
  `help_is_modal_but_never_swallows_a_quit` pins it, and it was a real bug in
  the first draft.
- **The report pane renders `report::run`'s own ANSI** through `ansi-to-tui`
  rather than reimplementing the report against ratatui spans. One
  implementation of the report, one place to change it. Colour therefore has to
  be *on* for the TUI, which is why `main` only disables it for non-terminals
  and explicit `--no-color`.

The deck is read-only. Adding a key that mutates a run means adding a
confirmation flow and an undo story; `magi fold` already exists for cleanup.

## Panels: the sandbox is the whole argument

Agent-authored HTML is rendered in the operator's browser, which the rest of
this UI refuses to do. Three things make that acceptable, and none of them is
optional:

1. **`<iframe sandbox>` carries exactly `allow-popups` and `allow-popups-to-escape-sandbox`.**
   One function in `app.js` builds it. `allow-popups` lets links open in a new
   tab (`target="_blank"`), and `allow-popups-to-escape-sandbox` prevents the
   opened tab from inheriting the sandbox (which causes destinations like
   github.com to break). The trade-off is accepted by the operator: link safety
   is left to the operator's judgement. `allow-scripts` would hand a scriptable
   document to agent HTML; `allow-same-origin` would give it the operator's
   origin. Neither is ever added, and a comment above the function says so.
2. **`PANEL_CSP`, asserted as a whole string** by a test, so weakening one
   directive fails it. `img-src 'self' data:` is what lets a panel show its
   own attachments while every external load is refused.
3. **Asset names validated twice** - on write and on read - against
   `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$` with no `..` anywhere. `:` is excluded
   deliberately: on Windows `Path::join` with a drive-absolute name discards
   the prefix and would serve any file on the disk.

**The panel's URL ends in a filename.** A document served at `.../panel`
resolves `shot.png` to `.../shot.png`, which is not the asset route, so panels
written exactly as the prompt instructs showed broken images. `base-uri 'none'`
means a `<base>` tag cannot fix it from inside, which is why the route does.

**Measure before you loosen a policy.** That broken image was diagnosed as
"a tokenless sandbox has an opaque origin, so `img-src 'self'` can never
match", and the fix was going to be widening `img-src` to a dynamic host. The
theory was wrong: `'self'` matches fine in a sandboxed frame, and the real
cause was a corrupt fixture PNG. Chrome's `Log.entryAdded` prints CSP
violations verbatim - read it instead of reasoning about it.

## The web UI: one binary, no authentication, and no lying empty states

`src/web.rs` serves `assets/ui/{index.html,app.css,app.js}` through
`include_str!`. **There is no `--assets-dir` and no filesystem fallback**, and
the front end has no build step, no CDN and no remote font, because
`cargo install magi-cli` has to yield a working phone UI with nothing else
fetched.

- The default bind is the Tailscale address, not `0.0.0.0`. There is no
  authentication: the tailnet is the security boundary, and that trade is only
  honest while the default cannot accidentally face the internet.
- `report::set_color(false)` is called once in `serve`, never per request — the
  flag is a process-global `AtomicBool` and a request-time toggle would race a
  concurrent render and leak escape codes into a browser.
- **An unreadable run must be counted, not hidden.** `/api/health` reports
  `runs_unreadable`, and the UI says so. The first live run of the server
  printed "Nothing has run yet" with six runs on disk: they were schema 1
  against a build speaking schema 2, and the list quietly dropped every one.
  The terminal deck was fixed for the same failure the same day. Any new view
  over runs owes the operator this number.
- **A stalled run must never render as a decided one.** A collapsed panel still
  records a winner label, so the verdict marker is gated on `tally.met_quorum`
  and shows "provisional" when it is false.
- **Never tell the phone to open a terminal.** The delete control used to grey
  itself out with "Candidates must be folded before deleting. Run `magi fold`
  first." — in the one product whose whole argument is that an operator does
  not need a terminal. If a guard names a command, the command belongs on the
  screen: `POST /api/runs/{id}/fold` and `POST /api/runs/{id}/resume` exist
  for exactly that reason. The same applies to any future refusal.
- **Fold and resume are opposites and must read as opposites.** A fold throws
  away the worktrees a resume would continue from, so they share one row, the
  resume is offered first, and the fold's confirmation says the run can no
  longer be resumed. A resume that has nothing left to continue from is
  disabled with that sentence rather than left to fail on tap.
- **A refresh must never navigate.** `loadChat` opened by assigning
  `state.chatDetail`, which made every refresh a navigation: with a turn in
  flight, `tickWait`'s ten-second insurance refreshes the *waiting*
  conversation whatever the operator is reading, so the transcript on screen
  was replaced by a different one every ten seconds while the address bar went
  on naming the chosen conversation. Only `applyRoute` and an explicitly
  started interview choose what is displayed. A loader that finds its subject
  off screen settles whatever bookkeeping it owes and then returns.
- **Anything that spends agent calls answers 202 and runs in the background.**
  `say` and `resume` both take minutes; a held connection on a phone is a coin
  flip, and the change stream is how every other moving part reports itself.

## How the web UI looks: a workbench

The shape is an editor's, not a dashboard's. From 720px up: title bar
(`.top`, with the ask bar in its centre), activity bar (`.rail`, icons with a
hover / focus label), list pane, detail pane, status bar (`.daemon`). On a phone
the same elements stack over `.dock`. All of it is the one "shell" block in
`app.css`; the DOM order never changes.

- **Say a thing once.** A row is two lines: the title, then state, id, repo and
  time. What the chip says is not repeated as a tag, a sentence or an activity
  line, and what the detail pane shows is not unfolded in the list beside it.
  Row controls appear on hover with a mouse and collapse into one `⋯` on a
  phone. Before adding a note, a tag or a box, look for the line it repeats.
- **Colour has jobs.** Green (`--accent`, `--teal`) is "you are here" and passed,
  violet (`--fill`, `--violet`) is the chrome and merged, blue is running, red is
  broken. **Orange (`--gold*`) is the operator's turn and nothing else**;
  unread counts are violet for that reason. Every state keeps its glyph, so
  none of this is the only channel.
- **Tokens are written once**, as `light-dark(light, dark)`. `data-theme` only
  sets `color-scheme`. Text tokens clear 4.5:1 and `--edge` 3:1 in both.
- **Density follows the pointer.** `--tap` is 44px, and 26px only under
  `(min-width: 720px) and (pointer: fine)`. Size controls with `var(--tap)`,
  never a literal, and assert the same media query in `tests/web_render.rs`.
- Machine-written text (ids, states, times, counts) is `--mono`; people's text
  is `--sans`. A `.panel` is a ruled section, not a box.

## Local web client discovery

After binding, `magi web` atomically publishes
`<magi home>/web-listeners/<pid>.json` with
`{"version":1,"pid":1234,"instance":"8899aabbccddeeff","url":"http://127.0.0.1:7878"}`.
The URL uses the actual IP and port, including Tailscale or an OS-assigned
port (`--port 0`).
An explicitly requested wildcard bind is advertised as loopback of the same
address family. HTTP requests do not wait for publication. Publication failure
is logged and does not stop the server.

Use `MAGI_HOME` when set; otherwise use `dirs::data_local_dir()/magi`
(`%LOCALAPPDATA%/magi` on Windows, `$XDG_DATA_HOME/magi` or
`~/.local/share/magi` on Linux, `~/Library/Application Support/magi` on macOS).
An empty or relative value is resolved from the process's working directory;
use an absolute value to share an override across different working directories.
Read only `*.json` records from that trusted local directory. The publisher
removes its own record when the listener stops; a killed process can leave a
stale one. Before using an address, require a live PID matching the filename,
a version-1 record with a numeric-IP HTTP URL, and a direct
`/api/local-listener` response (no redirects) with matching `pid` and `instance`
values. The instance changes on restart. The identity route does not expose the
home path or read the worker or chat stores. If more than one listener
matches, require an explicit URL rather than picking one arbitrarily.
Rediscover on reconnect; the upgrade successor publishes under its own PID.
This is discovery, not authentication; it does not broaden the bind.

## Bare `magi` must not raise a screen in a pipe

`main` resolves an absent subcommand to `Tui` only when `stdout` is a terminal,
and to `Show` otherwise. Without that, `magi | head` and any CI invocation would
enter the alternate screen and block on input forever.

## The web UI is checked in a real browser (`tests/web_render.rs`)

`web.rs`'s own tests cannot see a layout: a Queue row that lost its title, or
two labels on top of each other, only exists once CSS has run.
`tests/web_render.rs` starts the real router on `127.0.0.1:0` over a seeded temp
home (tasks in every state, runs, chats), opens Queue / Runs / Chat in headless
Chrome at 1280px and 390px (mobile), and asserts structure, not pixels: every
visible row has a visible non-empty `.card-title`, titles do not overlap the
chips beside them, nothing spills out of the list pane, the sticky header does
not cover the `<h1>` (`elementFromPoint` at its centre), and the console is
clean (exceptions, `console.error`, `Log.entryAdded` errors such as CSP
violations; only a favicon request is tolerated).

```sh
RUSTUP_TOOLCHAIN=stable cargo test --locked --test web_render -- --nocapture
MAGI_CHROME=/path/to/chrome cargo test --test web_render   # name a binary explicitly
```

- **No Chrome, no failure — locally.** Without `MAGI_CHROME`, a Chrome/Chromium
  on `PATH`, or a default macOS/Windows install, the test prints `SKIP` and
  passes. With `CI` set a missing browser is a **failure**: a check that quietly
  stops running is worse than a red one. `ubuntu-latest` ships Chrome;
  `ci.yml` is kata-managed and is not edited for this. A Chrome that is found but
  will not start is a failure, never a skip.
- **No dependency for the shipped binary.** The DevTools client is
  `tests/web_render/cdp.rs` over the dev-only `tokio-tungstenite`; Chrome gets
  `--no-sandbox` (CI containers run as root) and `--remote-debugging-port=0`.
  The server binds port 0 too. Never hard-code a port in this test (see "Never
  take a port you did not check").
- **Known failures are per assertion.** `KNOWN_FAILURES` lists `(page, check,
  reason)` for layouts another task is already fixing. A hit is reported, not
  failed; an entry that no longer fires prints `NOTE: ... remove it`. Do not
  add page-wide exclusions or `#[ignore]`; when you fix the layout, delete the
  entry.
- The Runs page keeps finished runs in a collapsed section that renders no rows
  until opened, so the harness seeds one in-flight run and only requires that
  one (`Case::expect`).
- **On Windows every launch seeds the profile's `Local State`**
  (`cdp::seed_os_password_cache`, called from `Browser::launch_once`). Since
  Chromium 153 a fresh `--user-data-dir` makes Chrome call `LogonUser` with an
  empty password at startup (crbug.com/541310282): one failed interactive logon
  per launch, and a full `cargo test` launched enough browsers to lock the
  operator's Windows account three times in one morning (policy: 10 failures in
  10 minutes). The seed is the cached answer Chrome would otherwise probe for;
  its timestamp must be a JSON string. Start real Chrome only through
  `Browser::launch`. The playwright launchers (`tests/web_run_layout.mjs`,
  `tools/demo/record.mjs`) are not covered: each of their launches still costs
  one failed logon on such a machine.

## `--no-color` reaches clap through a pre-scan of argv

clap renders `--help` and usage errors inside parsing, before `Cli::no_color`
exists, so `main::clap_color` looks for a literal `--no-color` before any `--`
and hands clap `ColorChoice::Never`; otherwise `Auto` leaves `NO_COLOR`, pipes
and `CLICOLOR_FORCE` to clap. A false positive (the flag as a value) only turns
colour off. The `styles` (`cli_styles`) are always set. `tests/cli_help_color.rs`
runs the real binary.

## Re-recording the README's demo gif

Run `cargo make demo-shots`, inspect the PNGs in `$CARGO_TARGET_DIR/demo-shots`
(or `target/demo-shots` when unset), then run `cargo make demo-gif` to replace
`assets/demo.gif`. Both build the release binary and typed `demo_seed` example.
Prerequisites: Node, npm and Chromium; encoding also needs ffmpeg. Set
`MAGI_CHROME` to an existing browser to skip the browser download. These opt-in
tasks are outside `check` and CI; building Rust never installs a browser.

The take is fully scripted in `tools/demo/record.mjs`: Chat → Queue → blind
A/B/C competition → judging/review → question → merge approval. The real Chat
persona picker selects Asuka; `fake-agent.mjs` verifies her briefing, replies
with `あんたバカァ！` and files the task through the real `magi task add`.
Keep that short reply in the fake agent, never in `src/persona.rs`.
Runs and questions are seeded through public Rust types, with dates relative
to today. Field changes are caught when `demo_seed` compiles. The final merged
transition is also seeded: the two approval taps save a real answer, but the
demo runs neither a forge nor the landing/queue loop. Never inject DOM.

**Profiles.** `record.mjs` takes `--profile=mobile|desktop` (default mobile) from
one `PROFILES` table; server, seeding, capture and encode are shared.
`cargo make demo-gif` / `demo-shots` stay mobile; `demo-gif-desktop` /
`demo-shots-desktop` write `assets/demo-desktop.gif` and
`$CARGO_TARGET_DIR/demo-shots-desktop`, and `demo-gif-all` records both. Desktop
is 1100x660 at 1x with a mouse (limit 4 MB; mobile 3 MB). It shows the two-pane
layout, which app.js enables at `SPLIT_QUERY` `(min-width: 1080px)`: the take
waits for `body[data-split="1"]` and fails otherwise, so keep the width above
that. Desktop navigates with `.rail-link` and clicks (no touch context; `tap`
would throw), mobile uses `.dock-item` and taps; desktop panes scroll on their
own, so `scrollTo` is a no-op there. `kata apply` may drop the appended
`Makefile.toml` demo tasks (the English four, the four `-ja` ones and `demo-gif-all`).

**Language.** `--lang=en|ja` (default `en`) is independent of the profile and
changes only operator-visible *content*: the Chat request the take types, the
seeded task, run summaries, candidate / judge / review text, the agent question
and its choices, and the merge-approval text. The UI chrome stays English (the
web UI has no i18n; do not add one for this) and Asuka's reply is unchanged.
`--lang=ja` writes `assets/demo-ja.gif` / `assets/demo-desktop-ja.gif` and
`demo-shots-ja` / `demo-shots-desktop-ja` under the target dir; English names
are untouched. Tasks: `demo-shots-ja`, `demo-gif-ja`, `demo-shots-desktop-ja`,
`demo-gif-desktop-ja`; `demo-gif-all` records all four gifs.

- **The words live in one place**: `Content` (`EN` / `JA`) in
  `examples/demo_seed.rs`. `demo_seed <stage> <repo> [en|ja]` seeds with it and
  `demo_seed strings [en|ja]` prints the few the recorder types or taps (JSON:
  `request`, `choice`, `question`). `seed.mjs` hands the request to
  `fake-agent.mjs` as `DEMO_REQUEST`, so the typed text, the filed task and the
  seeded task are the same string. Never copy a sentence into JS. The request
  may not contain `'`, a newline, `{{` or `{%` (TOML literal + teravars);
  `prepare` refuses it. `merge` / `hold` tokens are not translated; the approval
  panel follows the seeded run's `[graph] language`.
- Check CJK rendering in the `reply`, `typed` and `question` shots (macOS records
  with Hiragino; a Linux box without a Japanese font shows boxes or Chinese
  glyph forms). Japanese has no spaces, so keep summaries short: card titles
  and `.ask-summary` truncate mid-sentence otherwise. Never set a `lang`
  attribute or inject DOM to fix glyph shapes.

Traps:

- The recorder isolates `MAGI_HOME` and `MAGI_CONFIG_DIR` in a temp tree with a
  local bare origin and only the scripted command agent. Updates, fetch timers
  and deputies are disabled; browser requests outside the scratch server are
  blocked. Never substitute an operator home or a real agent CLI.
- The OS chooses a port, then it is checked against the occupied list in
  “Never take a port you did not check” and TCP-probed. Update `OCCUPIED` in
  `record.mjs` when that list changes. Health must report the scratch home.
  `magi web --port 0` does not report its actual port. Shutdown is awaited
  before removing the scratch tree.
- Use Node, not Bun: the latter loses Playwright's CDP pipes. Capture lossless
  PNGs rather than VP8 video; ffmpeg uses a two-pass palette and loops forever.
  Keep the take below about 25 seconds and the GIF below about 3 MB.
- Check Japanese font rendering and reply wrapping in the `reply` shot.
  Browser installation may download files; the take itself stays offline.
- `Makefile.toml` is kata-managed; `kata apply` may remove the appended demo
  tasks. Restore them from history rather than adding recording to CI.
