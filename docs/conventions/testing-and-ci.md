# Tests and CI

Conventions for this area of magi. `AGENTS.md` indexes these files: read this
one before changing the code it covers.

## `kata status` will keep reporting AGENTS.md drift. Do not "fix" it.

`pj-rust/AGENTS.md.rust` is stored with **CRLF on all 130 of its lines** in the
template repository (`pj-base/AGENTS.md.base` is LF). kata copies those bytes
faithfully, so a local `kata apply` rewrites the `kata:agents:rust:*` block with
CRLF and leaves a 260-line whitespace-only diff plus a permanent
`update AGENTS.md` in `kata status`.

The fleet stays LF anyway because `kata-apply.yml` commits on ubuntu **through
git**, where `.gitattributes` (`* text=auto eol=lf`) normalises on commit. The
trap is local: **jj does not implement git's eol normalisation**, so a
`kata apply` followed by a jj commit lands CRLF that CI would have stripped.

So: this file stays LF. If `kata status` nags about `AGENTS.md`, that is the
upstream CRLF, not drift worth committing — normalise back to LF and
`jj restore .kata/applied.toml`. Tracked by yukimemi/pj-rust.

## The Windows `test` check is an aggregate over sharded jobs

The required check `test (windows-latest)` is not a matrix entry: it is the
`test-windows` job (ubuntu, `if: always()`) that fails unless `test-windows-unit`
(`cargo nextest run --locked --no-tests=pass --profile ci -E 'kind(lib) | kind(bin)'`,
`cargo test --locked --examples --benches`, and `--doc`) and every
`test-windows-shard` succeeded.
Integration binaries run with
`cargo nextest run --locked --no-tests=pass --profile ci -E 'kind(test)' --partition count:N/3`,
because the Windows runner is CPU-bound (summed test time ~3.8x wall time).
`test-windows-unit` and `test-windows-shard` keep separate rust-cache keys
(`windows-unit` vs `windows-shard`) and non-fatal JUnit uploads. Changing the
shard count means changing the matrix, the job name and the `--partition`
denominator together; the aggregate needs no edit, and its name must stay exactly
`test (windows-latest)` or the branch protection waits forever. Do not raise
`test-threads` or the nextest group caps to compensate: contention shows up as
node-timeout flakes. Each shard recompiles the integration binaries (~100 s), so
more shards give diminishing returns; the three ~80 s `graph_seat_handover*`
tests are a floor per shard.

## Test CLI futures with the production stack budget

Windows debug builds can exhaust the default test thread stack while parsing
the clap command tree or constructing and polling a large CLI future. Every bin
test in `src/main.rs` that parses with `Cli::try_parse_from`, builds
`Cli::command()`, or runs a CLI entry point (`task_cmd_on`, `*_cmd`) keeps its
name as a plain `#[test]` that calls `on_cli_stack(<name>_case)`, with the body
in `async fn <name>_case()`. `on_cli_stack` constructs and polls the future in
a current-thread runtime on a thread sized with the same `STACK_SIZE` as the
CLI, and propagates assertion failures to the test harness. Do not use
`#[tokio::test]` for these, enlarge the test harness stack globally, or skip
tests.
The two deliberate exceptions retain their small-stack contracts:
`subcommand_words_do_not_depend_on_the_callers_stack` invokes the uncached
command-tree builder on a 256 KiB caller stack regardless of test order.
`task_command_future_fits_the_default_thread_stack` constructs and measures
command futures on the default test thread without polling them.
For subprocess tests, keep the parent on the default thread if it only
launches the child and checks its exit status; wrap the CLI work in the child.

## Integration tests that mint runs must take `home_lock`

`run::set_home` is a process-global `OnceLock`, so every test in one
integration binary shares a magi home. Two that mint runs concurrently clobber
each other: a park test and a resume test in one file failed with "no
candidate produced a change" because the other test's fixture had taken the
home. `tests/common::home_lock()` serializes them.

This used to be a convention, not something the compiler checked, and that
gap bit twice: `graph_review_only`'s own test always took the lock and still
failed under the full suite, because `graph_split`, `graph_unanimous` and
`graph_uncontested` built fixtures without ever calling `home_lock`. The
tests that forgot stayed green — they never contended for anything — and the
one that paid for it was whichever unrelated test happened to be running
concurrently. `tests/common::fixture` (and every `fixture_with_*` variant)
now takes `&HomeGuard`, the value `home_lock().await` returns, as its first
argument, so a test that never called `home_lock()` fails to compile instead
of occasionally taking someone else's home. Do not add a `fixture*` helper
that can be called without one.

## Never take a port you did not check

A UI verification fixture was started on **8791** in a temp directory, and that
is the port `nagi`'s market maker listens on. The fixture won the bind, the
agent that started it then died without cleaning up, and the trading service
sat unable to reclaim its port until someone noticed. Worse, the first
diagnosis was wrong: `Get-NetTCPConnection` showed `8791 python` and that was
read as "nagi is fine" — the fixture *was* the python process.

So, for anything that listens on this machine:

- **Bind port 0** and let the OS choose, or check the port is free first.
- The operator's occupied set today is `8080` kanade-backend, `8188` yaiba,
  `8788` / `8789` / `8791` nagi, `4222` / `8222` nats, `6123` glazewm,
  `6124` zebar, `7878` magi. Treat it as a floor, not a list: check.
- **Identify a listener by its command line, never by its process name.**
  `Get-CimInstance Win32_Process -Filter "ProcessId=<pid>"` and read
  `CommandLine`. Two unrelated services are both "python".
- A brief that tells a subagent to stand up a server MUST give it the port
  policy. This one only said "in a temp directory outside the repo", and the
  agent had no way to know 8791 mattered.

## Running magi on magi

`magi.toml` in this repo splits `cargo make check` in two, each half run once:
`e2e = cargo make test` (every test) and `gate = cargo make editorconfig-check`,
`fmt-check`, `clippy` (everything else), with a **shared** `CARGO_TARGET_DIR`
under `{{ vars.cache }}`. Without it every review round rebuilds this crate
from scratch in the winner's worktree, which dwarfs the agent latency it is
measuring. `magi fold --all` afterwards: `candidates + judges + reviewers`
worktrees exist at peak.

**The gate has no tests on purpose.** `e2e` used to be `cargo test
--all-targets` and `gate` the whole of `cargo make check`, so the suite ran at
least twice on the same commit: 3.6 suite runs per gated run on average over 59
runs in November 2026, a passing `e2e` at 36 min (median) and the gate another
42 min, all of it serialised on the shared build cache. Nothing is lost by
dropping the gate's copy: `graph::verify_current_head` runs `e2e` again whenever
HEAD is not the SHA it last passed on, in the graph (`Runner::gate`, before and
after the gate commands) and at publication (`land::publish_landing_head`), so
no commit is pushed or merged without the tests having passed on that exact
SHA. `tests/verify_covers_check.rs` fails when the two halves stop adding up to
`tasks.check`'s dependencies, or when a task is in both.

`cargo make test` runs lib, bin, and integration tests under cargo-nextest
(`PJ_RUST_TEST_RUNNER = "nextest-unit"` in `Makefile.toml`'s `[env]` and
`.kata/vars.toml`, mirrored in `.github/workflows/ci.yml`): one nextest run over
`kind(lib) | kind(bin) | kind(test)` under `.config/nextest.toml`'s group caps
and retries, followed by `cargo test --locked --examples --benches` (`[lib]` and
`[[bin]]` set `bench = false` in `Cargo.toml` so unit tests do not run twice)
and `cargo test --locked --doc`. Install cargo-nextest wherever verification
runs; without it the task warns and falls back to the serial
`cargo test --locked --all-targets` (measured locally under the earlier
integration-only split: ~21 min serial against ~12 min with nextest for the same
tests, on a loaded machine). The operator's Windows PC ran without it until
2026-11-21, and nothing but one warning line in the gate's output said so.

**Never build by hand into the directory `verify` uses.** Two different source
trees alternating through one `CARGO_TARGET_DIR` will link a test against the
other tree's stale `libmagi`, and the compiler then reports missing fields on
types that plainly have them — `no field met_quorum on type &Tally` for a struct
whose declaration is right there. That cost half an hour of chasing a phantom
rebase. Give every manual build its own directory:

```sh
CARGO_TARGET_DIR=/tmp/magi-dev cargo make check       # in the main worktree
CARGO_TARGET_DIR=/tmp/magi-<run> cargo make check     # in a candidate's
```

## The local toolchain may not be the one CI uses

`rust-toolchain.toml` pins `stable`, but a `RUSTUP_TOOLCHAIN` environment
variable overrides it silently, and this machine has had it set to an older
release — so a clippy lint that CI fails on is invisible locally. Verify with
the channel CI actually runs:

```sh
RUSTUP_TOOLCHAIN=stable cargo make check
```

## Tests must not touch the operator's history

Library unit tests never adopt inherited `MAGI_HOME`. `run::home()` lazily
pins a private process home if there is no explicit fixture pin. Optional
`run::try_home()` callers skip work until the home is pinned; tests that assert
those effects must set up their own home first. The creating process removes
its private directory at normal exit without scanning other test homes.
Forced termination can leave leftovers: when measuring, use a private OS temp
root outside the checkout and remove it only after the children exit.

Integration tests and bin unit tests link the normal library build, so the
library's unit-test guard does not apply. Pass a fixture root explicitly or
pin it before calling code that needs the global home. `report::set_color`
lets the terminal renderer be tested without relying on terminal detection.

## Unit and integration tests retry under nextest, locally and in CI

`[profile.default]` in `.config/nextest.toml` (what `cargo make test`, and so
`verify.e2e`, uses) and `[profile.ci]` (what `ci.yml` uses) both set
`retries = 2`, so the local gate still runs the tests the way CI does. Keep the
two counts equal.

- **Why.** The machine runs several magi runs at once, so the suite always runs
  under load. Between 2026-11-12 and 2026-11-22 `verify.e2e` failed 65 of 113
  times; the most frequent single failures were integration tests that pass
  when run again, each costing a
  ~36 minute suite rerun and often a fixer round on a test the change never
  touched. The old comment ("flakes must show, not be retried away") is
  reversed on purpose.
- **Visibility is kept.** A test that fails and then passes is printed by
  nextest as `FLAKY` (with `TRY n FAIL` lines for the failed attempts) and the
  command passes; CI also records it in `junit.xml`. A test that fails every
  attempt still fails.
- **CI retries too.** It first kept `retries = 0`, and a release PR whose whole
  diff was the version number was then held by one timing-dependent test on
  one runner. Retrying a test takes seconds; rerunning the job takes its whole
  duration (about 17 minutes on macOS).
- **Scope.** Under `PJ_RUST_TEST_RUNNER = "nextest-unit"`, lib, bin, and
  integration tests all run under nextest and share the same `retries = 2`
  policy locally and in CI. Examples, benches, and doc tests stay on
  `cargo test` and are not retried.
- **Known interaction.** `run::summarize_verify` treats `FAIL [` lines (so
  `TRY n FAIL [`) and the failed attempts' `panicked at` / `STDERR` blocks as
  failure excerpts when it has to reduce a long output. A passing command with a
  retried test can therefore show those excerpts; the final `FLAKY` line is not
  a trigger and nothing reads `FLAKY` as a failure.

## Opt-in `nextest-unit` runner adoption

Upstream `yukimemi/pj-rust` PR #42 added `PJ_RUST_TEST_RUNNER = "nextest-unit"`
and magi has adopted it across local verification and CI while keeping both
nextest profiles at `retries = 2` and keeping `verify.e2e` + `verify.gate`
split unchanged:

- `Makefile.toml` `[env]` and top-level `.kata/vars.toml` both set
  `PJ_RUST_TEST_RUNNER = "nextest-unit"`. `tasks.test-targets` (synced from
  `pj-rust`) runs `cargo nextest run --locked --no-tests=pass -E "kind(lib) | kind(bin) | kind(test)"`
  and `cargo test --locked --examples --benches`, falling back to
  `cargo test --locked --all-targets` when `cargo-nextest` is absent.
  `tasks.test-doc` still runs `cargo test --locked --doc`.
- `Cargo.toml` sets `bench = false` on `[lib]` and `[[bin]]`. Without it,
  `cargo test --locked --examples --benches` includes Cargo's default lib/bin
  benchmark harnesses and re-runs every unit test a second time after nextest.
- `.kata/applied.toml` keeps `.github/workflows/ci.yml` marked `ignored = true`;
  `ci.yml` is synchronized manually with the rendered `nextest-unit` split:
  Linux/macOS `test` runs the combined `kind(lib) | kind(bin) | kind(test)`
  nextest filter, examples/benches, and guarded doctests; Windows splits into
  `test-windows-unit` (`kind(lib) | kind(bin)`, examples/benches, guarded
  doctests, non-fatal `junit-windows-unit` upload) and three
  `test-windows-shard` integration-only jobs (`kind(test)`, `--partition
  count:N/3`), with separate cache keys and the required aggregate check
  `test (windows-latest)` unchanged.
- `tests/verify_covers_check.rs` asserts alignment across `Makefile.toml`,
  `.kata/vars.toml`, `Cargo.toml`, `.config/nextest.toml`, and
  `.github/workflows/ci.yml` alongside the `verify.e2e` + `verify.gate` split.

Historical Windows measurement before opt-in (base `cb49796`, 16 logical CPUs,
stable toolchain, warm launcher-managed target): `cargo nextest run --locked
--lib --no-fail-fast --retries 0` ran 2,734 tests, with 7 skipped. On the base
it failed one isolated-launcher setup in 33m55.824s; the run initially sampled
35% CPU and later overlapped two to three running tasks. After the changes it
passed all 2,734 in 21m10.407s, versus 27m33.122s for `cargo test --locked
--lib` (2,734 passed, 7 ignored). These are command wall times, not isolated
process startup costs. The default nextest schedule was 6m22.715s faster in this
comparison; it does not justify a unit-test thread cap.
The baseline `cargo test --locked --lib` log ended before its summary.
Running the preserved baseline libtest executable directly completed in
29m37.995s (2,734 passed, 7 ignored; excludes Cargo startup and build time).

## Test temp directories live under one owned root per run

Issue #1275: fixtures kept `.tmpXXXXXX` directories in the system temp directory
and relied on destructors, so killed runs left thousands of them (59 GB on one
Windows machine).

- **Layout.** `<system temp>/mt/<slot>/` holds `owner.json` (pid **and** process
  start time; a pid alone is reused on Windows), `tmp/` (the root) and
  `monitor/` (a private copy of the monitor executable, so a rebuild of
  `examples/test_root.rs` never collides with a running monitor).
  `src/test_root.rs` is the mechanism, `examples/test_root.rs` the entry point.
- **nextest.** `.config/nextest.toml` runs `cargo run --example test_root -- setup`
  as a setup script (`[profile.default]` and `[profile.ci]`; the feature is
  `experimental = ["setup-scripts"]`). Before any test it removes slots whose owner is
  *proven* dead, owns a new slot by the nextest process, starts a detached
  monitor and exports the root as `TMP`, `TEMP`, `TMPDIR` and `MAGI_TEST_ROOT`
  to every test process, so `tempfile`, git, cargo, the `magi` binary under test,
  Chromium and `run::test_home` all land inside it. All the processes of one run
  share the root. nextest has no end-of-run hook, so the monitor waits for the
  owner to die and removes `tmp/`. The monitor's stderr is opened as
  `remove-failed.txt` before detaching; the next sweep reports errors even
  for slots it cannot reclaim, and reports a missing cleanup confirmation
  if the root remains and the diagnostic stream is empty.
- **Sweep rules.** Owner alive, unknown (query failed), unreadable, missing or
  corrupt record, a link instead of a directory, or a live process whose cwd,
  executable, environment or command line references the slot: left alone.
  The cleanup path is compared both as supplied and after resolving aliases
  (including macOS `/var` versus `/private/var`). Unix slots are private
  (`0700`): Linux checks open descriptors and mapped files via `/proc` for
  processes with the test user's filesystem UID (not merely its real UID),
  and macOS checks that user's open paths via `lsof`. Linux associates
  inspection failures with process creation times: a process predating the
  run cannot be its descendant, so an inspection failure for it alone does
  not block reclamation. Unknown or newer inaccessible processes still defer
  cleanup, as does a failed `lsof` invocation. A newer unrelated long-lived
  process can therefore postpone reclamation indefinitely. The sweep reports
  the blocking reason rather than silently leaving the slot behind. This
  assumes fixtures are used by the run and its children, not passed to
  unrelated pre-existing processes. Privileged processes and races between
  inspection and deletion remain outside this protection.
  Windows also relies on the filesystem refusing deletion of files held open
  without delete sharing. A namespace-wide OS lock serializes sweep and
  monitor cleanup. Only the namespace is examined for removal.
  A concurrent run from another checkout is alive and is left alone. Removal
  never follows a symlink or junction, clears read-only attributes, uses `\\?\`
  paths and keeps the owner record until last.
- **Raw `cargo test` is not covered.** Without the setup script there is no
  owner to record, so the process keeps the ambient temp directory and its own
  destructors. `run::test_home` and `tests/common` fixtures print one line saying
  so (`test_root::note_if_ambient`). The same holds for
  `cargo test --examples --benches` and `--doc`, which `cargo make test` runs
  after nextest, and for a `cargo nextest run` that does not read this config.
- **Children that clear their environment** (`env_clear` fixtures running cargo)
  must pass `TMP`, `TEMP` and `TMPDIR` through, or they fall back to the
  profile's temp directory.
- **Tests of the mechanism** pass a private namespace explicitly and never sweep
  the real temp directory. Linux mechanism tests inspect their own real child
  processes rather than unrelated host services; an incomplete inspection is
  separately tested through both sweep and end-of-run removal. Unix socket
  directories shorten their names when needed for `sun_path`; `/tmp` fallback
  is disabled under an owned test root.
