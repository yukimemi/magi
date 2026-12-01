//! Durable ownership of the shared Cargo build cache (`CARGO_TARGET_DIR`).
//!
//! One cache, many borrowers: an implement wave's candidates, a review
//! round's E2E, the final gate, a human's `magi review` invoked by hand — all
//! of them may point `CARGO_TARGET_DIR` at the same directory, sometimes from
//! *different* worktrees, sometimes from a different `magi run` entirely. Two
//! failures came out of sharing it with no ownership record at all:
//!
//! - A read-only reviewer seat that inherited `CARGO_TARGET_DIR` tried to
//!   write into it, was refused by its own sandbox, and reported the refusal
//!   as a defect in the code under review rather than a property of its own
//!   seat. See `graph::wave`, which now only hands the variable to a seat
//!   that [`crate::agent::Invocation::allow_write`] actually permits to use.
//! - Two source trees building the same package name/version into one
//!   `CARGO_TARGET_DIR` in sequence can leave a stale artifact from the
//!   *older* worktree looking fresh to Cargo, and a later `cargo test` runs
//!   binaries compiled from source nobody is looking at. [`ensure_fresh`]
//!   selectively `cargo clean -p`s the workspace's own packages — never the
//!   downloaded dependency graph — the moment the recorded source identity
//!   for a cache directory changes.
//!
//! Both are consequences of one missing fact: *who is using this cache right
//! now, and against which source*. This module is that fact, made durable
//! (a JSON file per cache directory, surviving a process restart) and cheap
//! to ask (`classify`, `in_use`, `inventory`).
//!
//! ## Reclaiming a dead owner
//!
//! Liveness is [`crate::proc::pid_alive`] — the same conservative check
//! [`crate::daemon::sweep_stale_claims`] uses for the queue's own claim
//! locks: every uncertain outcome reads as alive, and a lease whose file
//! cannot even be parsed is never reclaimed automatically ([`Status::Unknown`]).
//! This is deliberately the same policy as the queue's `.lock` files, not a
//! new one — a bare lock file was never trusted alone there either; it is
//! always paired with a liveness check.
//!
//! Process cleanup additionally holds an OS output lease through termination of
//! managed tool descendants. Admission and destructive maintenance check that
//! lease too: reclaiming a dead JSON owner alone does not permit deleting or
//! reusing outputs still owned by cleanup.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::proc::{self, Quiet as _};

/// Who is holding, or wants, a cache directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    /// The run this borrow belongs to.
    pub run: String,
    /// The graph node, e.g. `implement`, `review`, `gate`.
    pub node: String,
    /// Seat key, or a fixed label for a borrow that is not seat-shaped
    /// (`"e2e"`, `"gate"`, `"janitor"`).
    pub seat: String,
    /// Process id of the magi process holding the lease — never the spawned
    /// agent CLI or `cargo` child, both of which end well before this
    /// process's own async task returns and releases the guard.
    pub pid: u32,
    /// The worktree the borrower is building from, for the report and for
    /// [`ensure_fresh`]'s identity comparison.
    pub worktree: String,
    /// The commit the borrower is building, same purpose as `worktree`.
    pub head: String,
}

impl Owner {
    /// An owner for the current process.
    #[must_use]
    pub fn here(run: &str, node: &str, seat: &str, worktree: &Path, head: &str) -> Owner {
        Owner {
            run: run.to_owned(),
            node: node.to_owned(),
            seat: seat.to_owned(),
            pid: std::process::id(),
            worktree: worktree.display().to_string(),
            head: head.to_owned(),
        }
    }
}

/// One held lease, as written to disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LeaseFile {
    /// The literal cache path, kept alongside the owner so [`inventory`] can
    /// report it without reversing the filename — the filename is a lossy
    /// slug, not the path itself.
    cache_dir: String,
    owner: Owner,
    acquired_at: Timestamp,
}

/// Where a cache directory's classification lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No lease file, or one whose owner is confirmed gone.
    Free,
    /// A live owner holds it.
    Active(Owner),
    /// A lease file names an owner whose pid is confirmed gone. Reclaimable.
    Stale(Owner),
    /// A lease file exists but could not be trusted — unreadable or
    /// unparseable. Never reclaimed automatically; a human decides.
    Unknown,
}

/// Why [`try_acquire`] did not hand back a [`Guard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Busy {
    /// Held by a confirmed-live owner.
    Active(Owner),
    /// A lease is present but could not be trusted.
    Unknown,
    /// Lost a race with another acquirer; the caller should just try again.
    Contended,
    /// A process cleanup owner still protects the cache outputs.
    Outputs,
}

pub(crate) fn named_holder_description(run: &str, node: &str, seat: &str, pid: u32) -> String {
    format!("held by run {run} node {node} seat {seat} (pid {pid})")
}

impl Busy {
    /// One line for an event log or an error message.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Busy::Active(o) => named_holder_description(&o.run, &o.node, &o.seat, o.pid),
            Busy::Unknown => {
                "an unreadable lease is present; refusing to guess who holds it".to_owned()
            }
            Busy::Outputs => {
                "cache outputs are still owned by running tools or process cleanup".to_owned()
            }
            Busy::Contended => "lost a race for the lease; retrying".to_owned(),
        }
    }
}

/// A held lease. Releases on drop, so a panicking or early-returning caller
/// never leaves the cache permanently marked busy — the same guarantee
/// [`crate::queue::Claim`] gives the task queue's own lock file.
#[derive(Debug)]
pub struct Guard {
    path: PathBuf,
    released: bool,
    outputs: Option<crate::retention::OutputLease>,
}

impl Guard {
    fn new(path: PathBuf) -> Guard {
        Guard {
            path,
            released: false,
            outputs: None,
        }
    }

    /// Release explicitly. Equivalent to dropping the guard; spelled out for
    /// call sites where "the build finished, release now" reads better than
    /// waiting for scope exit.
    pub fn release(mut self) {
        self.do_release();
    }

    fn do_release(&mut self) {
        if !self.released {
            let _ = std::fs::remove_file(&self.path);
            self.released = true;
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.do_release();
    }
}

/// The directory leases live under, inside the magi home — never inside the
/// cache directory itself, so [`crate::disk::prune_dir`]'s oldest-first sweep
/// of the cache can never delete a lease file it does not know exists.
fn leases_dir(home: &Path) -> PathBuf {
    home.join("cache-leases")
}

/// A stable, filesystem-safe name for one cache directory's lease file.
/// Human-legible prefix (so a directory listing is self-explanatory) plus a
/// hash suffix (so two paths that sanitize to the same prefix — unlikely,
/// but not impossible on a long path — never collide).
fn slug(cache_dir: &Path) -> String {
    if let Some(id) = crate::build_target::generation(cache_dir) {
        return format!("isolated-{id}");
    }
    let norm = normalize(cache_dir);
    let mut readable: String = norm
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    readable.truncate(80);
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    norm.hash(&mut hasher);
    format!("{readable}-{:08x}", hasher.finish() as u32)
}

/// Best-effort canonical form of a cache path, for hashing only — never
/// shown to a human, who gets the literal path out of the lease file's own
/// `cache_dir` field instead. Falls back to the literal string when the
/// directory does not exist yet, so a lease can be taken before the first
/// build creates it.
fn normalize(p: &Path) -> String {
    std::fs::canonicalize(p)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| p.display().to_string())
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn lease_path(home: &Path, cache_dir: &Path) -> PathBuf {
    leases_dir(home).join(format!("{}.json", slug(cache_dir)))
}

fn identity_path(home: &Path, cache_dir: &Path) -> PathBuf {
    leases_dir(home).join(format!("{}.identity.json", slug(cache_dir)))
}

fn catalog_path(home: &Path, cache_dir: &Path) -> PathBuf {
    leases_dir(home).join(format!("{}.catalog.json", slug(cache_dir)))
}

/// A cache directory magi has leased before, remembered past the point its
/// lease file is gone.
///
/// A lease file's whole reason to exist is contention, and [`Guard::release`]
/// deletes it the moment nobody holds it — correctly, since a stale lock file
/// left lying around is exactly the bug this module exists to avoid repeating
/// (see the module docs on the queue's own `.lock` files). But that means a
/// cache directory nobody is actively borrowing is, from a lease file alone,
/// indistinguishable from one magi never touched: both read as
/// [`Status::Free`]. `magi-land6`, `magi-land7` and `magi-landtimedout` — idle
/// Cargo caches worth tens of gigabytes each, found only by a manual sweep of
/// `Temp` during the 2026-09-12 recovery — are exactly this: real, orphaned,
/// magi-managed caches that [`inventory`] could not see because nothing was
/// still holding them. This record is what closes that gap: written on every
/// successful acquire, never deleted by [`Guard`], so a cleanup surface can
/// still find and size a cache days after the last borrower let go of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CatalogRecord {
    cache_dir: String,
    last_owner: Owner,
    last_used_at: Timestamp,
}

/// Remember `cache_dir` as one magi has leased, for [`inventory`] to find
/// after the lease itself is gone. Best-effort: a write that fails costs a
/// future cleanup listing one entry, never the acquire this rides along
/// with — an operator missing an inventory row is a much smaller problem than
/// a build that failed to get its cache.
fn record_catalog(home: &Path, cache_dir: &Path, owner: &Owner) {
    let path = catalog_path(home, cache_dir);
    let record = CatalogRecord {
        cache_dir: cache_dir.display().to_string(),
        last_owner: owner.clone(),
        last_used_at: Timestamp::now(),
    };
    let Ok(body) = serde_json::to_string_pretty(&record) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Read whatever JSON is at `path` as a [`CatalogRecord`], or `None` when it
/// is missing or does not parse — an unreadable catalog entry costs
/// [`inventory`] one row, not a wrong answer about who owns anything, since
/// ownership is always decided from the lease file, never the catalog.
fn read_catalog(path: &Path) -> Option<CatalogRecord> {
    let body = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&body).ok()
}

/// Read whatever JSON is at `path` as a [`LeaseFile`], or `None` when it is
/// missing or does not parse.
fn read_lease(path: &Path) -> Option<LeaseFile> {
    let body = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&body).ok()
}

/// Best-effort read of just the `cache_dir` field, for [`inventory`] to
/// report a path even when the rest of the record — the owner — does not
/// parse. A corrupt lease is still evidence of *which* directory is in a
/// state nobody can vouch for.
fn peek_cache_dir(path: &Path) -> Option<String> {
    let body = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&body).ok()?;
    value
        .get("cache_dir")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

/// Classify the lease at `path`, using the real process-liveness query.
fn classify(path: &Path) -> Status {
    classify_with(path, proc::pid_alive)
}

/// [`classify`] with its process-liveness query supplied by the caller —
/// mirrors [`crate::daemon::sweep_stale_claims_with`], which exists for the
/// identical reason: a real "confirmed dead" pid cannot be produced portably
/// from a test (an out-of-range value reads as *unavailable*, not dead, to
/// `tasklist`/`kill -0`, and the conservative policy those already apply -
/// correctly - treats an unavailable query as alive). Production code always
/// goes through [`classify`]; this is what a test calls directly to assert
/// the classification logic against an injected answer instead.
fn classify_with<F: Fn(u32) -> bool>(path: &Path, alive: F) -> Status {
    if !path.exists() {
        return Status::Free;
    }
    let Some(lease) = read_lease(path) else {
        return Status::Unknown;
    };
    let this_process = std::process::id();
    if lease.owner.pid == this_process || alive(lease.owner.pid) {
        Status::Active(lease.owner)
    } else {
        Status::Stale(lease.owner)
    }
}

/// Write a brand-new lease file, atomically — `create_new` refuses to
/// overwrite an existing one, exactly like [`crate::queue::Queue::claim`]'s
/// task lock, which this mirrors on purpose rather than inventing a second
/// exclusion primitive in the same codebase.
fn write_new(
    path: &Path,
    cache_dir: &Path,
    owner: &Owner,
    retry: crate::lock_file::Retry,
) -> std::io::Result<()> {
    write_lease(retry.create(path)?, cache_dir, owner)
}

fn write_lease(mut f: std::fs::File, cache_dir: &Path, owner: &Owner) -> std::io::Result<()> {
    use std::io::Write as _;
    let lease = LeaseFile {
        cache_dir: cache_dir.display().to_string(),
        owner: owner.clone(),
        acquired_at: Timestamp::now(),
    };
    let body = serde_json::to_string_pretty(&lease).unwrap_or_default();
    f.write_all(body.as_bytes())?;
    Ok(())
}

/// What [`try_acquire`] returned.
pub enum AcquireOutcome {
    /// The lease is now held by the caller.
    Acquired(Guard),
    /// Somebody else has it, or its state could not be trusted.
    Busy(Busy),
}

/// Take the lease for `cache_dir` if nobody live holds it, reclaiming a
/// stale one first. One attempt — a caller that wants to wait uses
/// [`wait_for`], which is this in a loop bounded by a budget.
pub fn try_acquire(home: &Path, cache_dir: &Path, owner: &Owner) -> Result<AcquireOutcome> {
    let Ok(_outputs) = crate::retention::OutputLease::cache(home, cache_dir, true) else {
        return Ok(AcquireOutcome::Busy(Busy::Outputs));
    };
    try_acquire_with(home, cache_dir, owner, proc::pid_alive)
}

/// Take both cache ownership and exclusive output ownership for a destructive
/// maintenance operation. Refuses while process cleanup still owns descendants.
pub fn try_acquire_maintenance(
    home: &Path,
    cache_dir: &Path,
    owner: &Owner,
) -> Result<AcquireOutcome> {
    crate::build_target::check_prune(home, cache_dir)?;
    let Ok(outputs) = crate::retention::OutputLease::cache(home, cache_dir, true) else {
        return Ok(AcquireOutcome::Busy(Busy::Outputs));
    };
    match try_acquire_with(home, cache_dir, owner, proc::pid_alive)? {
        AcquireOutcome::Acquired(mut guard) => {
            guard.outputs = Some(outputs);
            Ok(AcquireOutcome::Acquired(guard))
        }
        busy => Ok(busy),
    }
}

/// [`try_acquire`] with its process-liveness query supplied by the caller —
/// see [`classify_with`] for why this split exists.
fn try_acquire_with<F: Fn(u32) -> bool + Copy>(
    home: &Path,
    cache_dir: &Path,
    owner: &Owner,
    alive: F,
) -> Result<AcquireOutcome> {
    try_acquire_before(
        home,
        cache_dir,
        owner,
        alive,
        crate::lock_file::Retry::new(None),
    )
}

fn try_acquire_before<F: Fn(u32) -> bool + Copy>(
    home: &Path,
    cache_dir: &Path,
    owner: &Owner,
    alive: F,
    retry: crate::lock_file::Retry,
) -> Result<AcquireOutcome> {
    let dir = leases_dir(home);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("{}.json", slug(cache_dir)));

    // Two attempts: the first is the common case (free, or held by someone
    // live); the second only runs after reclaiming a confirmed-stale lease,
    // so this can never loop more than once per call — a caller that keeps
    // losing the race to genuinely live contenders is exactly what `Busy`
    // reports back, not something this function spins on.
    for _ in 0..2 {
        let result = write_new(&path, cache_dir, owner, retry);
        if let Some(outcome) = acquire_result(home, &path, cache_dir, owner, alive, result)? {
            return Ok(outcome);
        }
    }
    Ok(AcquireOutcome::Busy(Busy::Contended))
}

// Shared stale/conflict handling; only opening the file is retried.
fn acquire_result(
    home: &Path,
    path: &Path,
    cache_dir: &Path,
    owner: &Owner,
    alive: impl Fn(u32) -> bool + Copy,
    result: std::io::Result<()>,
) -> Result<Option<AcquireOutcome>> {
    match result {
        Ok(()) => {
            record_catalog(home, cache_dir, owner);
            return Ok(Some(AcquireOutcome::Acquired(Guard::new(path.to_owned()))));
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
    }
    match classify_with(path, alive) {
        Status::Free => {}
        Status::Stale(_) => {
            let _ = std::fs::remove_file(path);
        }
        Status::Active(o) => return Ok(Some(AcquireOutcome::Busy(Busy::Active(o)))),
        Status::Unknown => return Ok(Some(AcquireOutcome::Busy(Busy::Unknown))),
    }
    Ok(None)
}

async fn try_acquire_async(
    home: &Path,
    cache_dir: &Path,
    owner: &Owner,
    retry: crate::lock_file::Retry,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<Option<AcquireOutcome>> {
    let Ok(_outputs) = crate::retention::OutputLease::cache(home, cache_dir, true) else {
        return Ok(Some(AcquireOutcome::Busy(Busy::Outputs)));
    };
    let dir = leases_dir(home);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("{}.json", slug(cache_dir)));
    for _ in 0..2 {
        let opened = retry
            .run_async_unless(
                || {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                },
                cancel,
            )
            .await;
        let result = match opened {
            Ok(Some(file)) => write_lease(file, cache_dir, owner),
            Ok(None) => return Ok(None),
            Err(error) => Err(error),
        };
        if let Some(outcome) =
            acquire_result(home, &path, cache_dir, owner, proc::pid_alive, result)?
        {
            return Ok(Some(outcome));
        }
    }
    Ok(Some(AcquireOutcome::Busy(Busy::Contended)))
}

/// Is `cache_dir` in use right now — held by a live owner, or in a state
/// nobody can vouch for? The conservative half of the janitor's prune guard:
/// [`Status::Unknown`] refuses exactly like [`Status::Active`], because a
/// lease this process cannot read is not evidence the directory is free.
#[must_use]
pub fn in_use(home: &Path, cache_dir: &Path) -> bool {
    let path = lease_path(home, cache_dir);
    matches!(classify(&path), Status::Active(_) | Status::Unknown)
        || crate::retention::OutputLease::cache(home, cache_dir, true).is_err()
}

/// Read-only lease observation distinguishing active named holders, unnamed
/// OS output-lease ownership, stale PIDs, free caches, and unreadable leases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseInspection {
    /// No active lease file and no OS output lease held.
    Free,
    /// Confirmed live named holder with recorded acquisition timestamp.
    Active {
        /// Live borrower.
        owner: Owner,
        /// When the lease file was written.
        acquired_at: Timestamp,
        /// Whether an OS output lease is also held on this cache.
        outputs_held: bool,
    },
    /// Lease file names a confirmed-dead PID and OS output lease is free.
    Stale {
        /// Former borrower whose PID is confirmed dead.
        owner: Owner,
        /// When the stale lease file was written.
        acquired_at: Timestamp,
    },
    /// No active named holder, yet an OS output lease still protects outputs
    /// (e.g. descendant process cleanup). Never treated as named contention.
    UnnamedOutputs {
        /// Last recorded borrower from a stale lease or catalog, if any.
        last_owner: Option<Owner>,
    },
    /// Corrupt/unreadable lease file or failed output-lease probe. Fail closed.
    Unknown {
        /// Diagnostic detail.
        detail: String,
    },
}

/// Inspect `cache_dir`'s lease and OS output ownership without mutating or
/// clearing any lock.
#[must_use]
pub fn inspect(home: &Path, cache_dir: &Path) -> LeaseInspection {
    inspect_with(
        home,
        cache_dir,
        |pid, acquired| {
            if !proc::pid_status(pid)? {
                return Some(false);
            }
            // A reused PID does not establish that the named borrower is alive.
            let started: i64 = proc::process_started_at(pid)?.parse().ok()?;
            (started <= acquired.as_second()).then_some(true)
        },
        crate::retention::OutputLease::probe_cache_outputs,
    )
}

fn inspect_with<F, O>(home: &Path, cache_dir: &Path, alive: F, outputs_probe: O) -> LeaseInspection
where
    F: Fn(u32, Timestamp) -> Option<bool>,
    O: Fn(&Path, &Path) -> Result<bool>,
{
    if !cache_dir.is_absolute() {
        return LeaseInspection::Unknown {
            detail: "shared cache does not name an absolute filesystem path".into(),
        };
    }
    let outputs_held = match outputs_probe(home, cache_dir) {
        Ok(held) => held,
        Err(error) => {
            return LeaseInspection::Unknown {
                detail: format!("output lease probe failed: {error:#}"),
            };
        }
    };
    let path = lease_path(home, cache_dir);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if outputs_held {
                let last_owner = read_catalog(&catalog_path(home, cache_dir)).map(|c| c.last_owner);
                return LeaseInspection::UnnamedOutputs { last_owner };
            }
            return LeaseInspection::Free;
        }
        Err(error) => {
            return LeaseInspection::Unknown {
                detail: format!("inspect lease file {}: {error}", path.display()),
            };
        }
        Ok(meta) if !meta.is_file() => {
            return LeaseInspection::Unknown {
                detail: format!("cache lease is not a regular file: {}", path.display()),
            };
        }
        Ok(_) => {}
    }
    let body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(error) => {
            return LeaseInspection::Unknown {
                detail: format!("read lease file {}: {error}", path.display()),
            };
        }
    };
    let lease = match serde_json::from_str::<LeaseFile>(&body) {
        Ok(lease) => lease,
        Err(error) => {
            return LeaseInspection::Unknown {
                detail: format!("unreadable lease file {}: {error}", path.display()),
            };
        }
    };
    let recorded = Path::new(&lease.cache_dir);
    if recorded != cache_dir
        && !recorded
            .canonicalize()
            .ok()
            .zip(cache_dir.canonicalize().ok())
            .is_some_and(|(a, b)| a == b)
    {
        return LeaseInspection::Unknown {
            detail: format!("lease names a different cache: {}", recorded.display()),
        };
    }
    match alive(lease.owner.pid, lease.acquired_at) {
        Some(true)
            if crate::run::is_run_id(&lease.owner.run)
                && !lease.owner.node.trim().is_empty()
                && !lease.owner.seat.trim().is_empty() =>
        {
            LeaseInspection::Active {
                owner: lease.owner,
                acquired_at: lease.acquired_at,
                outputs_held,
            }
        }
        Some(false) if outputs_held => LeaseInspection::UnnamedOutputs {
            last_owner: Some(lease.owner),
        },
        Some(false) => LeaseInspection::Stale {
            owner: lease.owner,
            acquired_at: lease.acquired_at,
        },
        _ => LeaseInspection::Unknown {
            detail: "cannot confirm the identity of the named cache borrower".into(),
        },
    }
}

/// Prefix of a resource machine hold. `triage` uses it when rechecking
/// availability; the prefix alone does not establish an elapsed timeout.
pub const RESOURCE_HOLD: &str = "[resource] ";

/// A proven elapsed cache wait, distinct from cancellation and I/O errors.
#[derive(Debug)]
pub struct WaitTimeout(pub String);

impl std::fmt::Display for WaitTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WaitTimeout {}

/// Acquire the lease for `cache_dir`, waiting out contention rather than
/// failing on the first busy owner — but never past `budget`, and the wait
/// comes out of that same budget rather than a second, unbounded one. A
/// caller already has a node timeout; this is that timeout, not a new clock
/// next to it, which is what keeps a wait from becoming the "無期限待機"
/// AGENTS.md's own build-cache section warns is never acceptable. The error
/// on timeout names who is still holding it, for the event this gets logged
/// into.
pub async fn wait_for(
    home: &Path,
    cache_dir: &Path,
    owner: &Owner,
    budget: Duration,
    poll: Duration,
) -> Result<Guard> {
    match wait_for_unless(home, cache_dir, owner, budget, poll, &|| false).await? {
        Some(g) => Ok(g),
        None => bail!("the wait for the build cache was cancelled"),
    }
}

/// [`wait_for`] that also gives up, with `Ok(None)`, as soon as `cancel`
/// returns true. `cancel` is checked at each contention poll and before and
/// after delete-pending sleeps, so a park request does not wait out the budget. The
/// lease is never held on that path: nothing was acquired.
pub async fn wait_for_unless(
    home: &Path,
    cache_dir: &Path,
    owner: &Owner,
    budget: Duration,
    poll: Duration,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Guard>> {
    let start = std::time::Instant::now();
    // Delete-pending retries share the whole resource wait budget; the helper
    // checks cancellation before and after each retry sleep.
    let retry = crate::lock_file::Retry::new(Some(start + budget));
    loop {
        let Some(acquired) = try_acquire_async(home, cache_dir, owner, retry, cancel).await? else {
            return Ok(None);
        };
        match acquired {
            AcquireOutcome::Acquired(g) => return Ok(Some(g)),
            AcquireOutcome::Busy(busy) => {
                if cancel() {
                    return Ok(None);
                }
                let elapsed = start.elapsed();
                if elapsed >= budget {
                    return Err(WaitTimeout(format!(
                        "timed out after {}s waiting for the build cache at {} ({})",
                        budget.as_secs(),
                        cache_dir.display(),
                        busy.describe()
                    ))
                    .into());
                }
                tokio::time::sleep(poll.min(budget - elapsed)).await;
            }
        }
    }
}

/// One cache directory's state, for `a0fc`'s capacity/cleanup inventory (and
/// `magi cache show`, eventually). Every lease file on disk is reported —
/// including ones this process itself does not want to touch — because the
/// question this answers is "what is registered right now", not "what can I
/// safely act on".
#[derive(Debug, Clone)]
pub struct Entry {
    /// The literal cache path this entry describes.
    pub cache_dir: String,
    /// What [`classify`] made of the lease registered against it.
    pub status: EntryStatus,
}

/// [`Entry::status`]'s possible values.
#[derive(Debug, Clone)]
pub enum EntryStatus {
    /// Held by a confirmed-live owner.
    Active(Owner),
    /// Present, but the owner is confirmed gone — safe to reclaim.
    Stale(Owner),
    /// Present, but unreadable — never assume safe to reclaim.
    Unknown,
    /// No live lease right now — the borrower released it cleanly — but the
    /// catalog remembers this path was leased before, by the owner named
    /// here. Safe to reclaim: nothing holds it, and nothing has to guess that
    /// from the lease file's mere absence, which is indistinguishable from a
    /// path magi never touched (see [`CatalogRecord`]'s doc).
    Idle(Owner),
    /// Tools or their independent cleanup owner retain an OS output lease.
    /// The attached owner is the last recorded cache borrower.
    Outputs(Owner),
}

/// Every cache directory magi knows about under `home`, whether or not
/// anything holds it right now. A lease file reports the current borrower;
/// once released it is gone (by design — see [`Guard::release`]), so a
/// directory nobody is borrowing is reported from the catalog instead,
/// carrying its last known owner rather than nothing at all. There is
/// nothing here for a directory this process has never leased: `inventory`
/// answers "what has magi registered", not "what looks like a build cache".
#[must_use]
pub fn inventory(home: &Path) -> Vec<Entry> {
    let mut entries = inventory_with(home, proc::pid_alive);
    for entry in &mut entries {
        if let EntryStatus::Idle(owner) | EntryStatus::Stale(owner) = &entry.status
            && crate::retention::OutputLease::cache(home, Path::new(&entry.cache_dir), true)
                .is_err()
        {
            entry.status = EntryStatus::Outputs(owner.clone());
        }
    }
    entries
}

/// [`inventory`] with its process-liveness query supplied by the caller —
/// see [`classify_with`] for why this split exists.
fn inventory_with<F: Fn(u32) -> bool + Copy>(home: &Path, alive: F) -> Vec<Entry> {
    let dir = leases_dir(home);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json")
            || name.ends_with(".identity.json")
            || name.ends_with(".catalog.json")
        {
            continue;
        }
        let status = match classify_with(&path, alive) {
            Status::Free => continue,
            Status::Active(o) => EntryStatus::Active(o),
            Status::Stale(o) => EntryStatus::Stale(o),
            Status::Unknown => EntryStatus::Unknown,
        };
        // A lease so corrupted that not even its `cache_dir` field can be
        // read still has to be findable: the lease file's own name is a
        // one-way slug of the path it was for, so the file itself - not the
        // path it can no longer name - is what a human or `a0fc` gets
        // pointed at.
        let cache_dir = peek_cache_dir(&path)
            .unwrap_or_else(|| format!("(unreadable lease file: {})", path.display()));
        out.push(Entry { cache_dir, status });
    }

    // Second pass: a cache directory whose lease was cleanly released is
    // still registered, in the catalog, as long as its lease file has not
    // been reacquired since. Skip anything the first pass already reported —
    // a live or stale lease always outranks a catalog record, which only
    // ever describes the *last* borrower, not the current one.
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".catalog.json") else {
                continue;
            };
            if dir.join(format!("{stem}.json")).exists() {
                continue;
            }
            if let Some(record) = read_catalog(&path) {
                out.push(Entry {
                    cache_dir: record.cache_dir,
                    status: EntryStatus::Idle(record.last_owner),
                });
            }
        }
    }

    out.sort_by(|a, b| a.cache_dir.cmp(&b.cache_dir));
    out
}

/// Prune `cache_dir` to `limit`, but only while holding the lease — a prune
/// that raced a live build would delete files a compile in flight still
/// needs, on top of confusing whatever built them about why its own output
/// vanished. `Ok(None)` when the cache is in use right now; that is not an
/// error, it is the janitor's next pass catching it once the borrower is
/// done. Never touches a lease file itself — they live outside `cache_dir`
/// (see [`leases_dir`]), so [`crate::disk::prune_dir`]'s own sweep can never
/// reach one.
pub fn maintenance_prune(
    home: &Path,
    cache_dir: &Path,
    limit: u64,
) -> Result<Option<crate::disk::Prune>> {
    maintenance_prune_keeping(home, cache_dir, limit, 0)
}

/// [`maintenance_prune`] that never takes the cache below `keep` bytes
/// ([`crate::disk::prune_dir_keeping`]): the reserve pressure collection keeps
/// of a build cache while free space is at or above the admission floor and
/// below the collection threshold. The
/// inventory the bound is checked against is the one taken here, under the
/// lease and the Cargo locks.
pub fn maintenance_prune_keeping(
    home: &Path,
    cache_dir: &Path,
    limit: u64,
    keep: u64,
) -> Result<Option<crate::disk::Prune>> {
    let owner = Owner {
        run: "maintenance".to_owned(),
        node: "prune".to_owned(),
        seat: "janitor".to_owned(),
        pid: std::process::id(),
        worktree: String::new(),
        head: String::new(),
    };
    match try_acquire_maintenance(home, cache_dir, &owner)? {
        AcquireOutcome::Busy(_) => Ok(None),
        AcquireOutcome::Acquired(guard) => {
            let _cargo = crate::retention::cargo_locks(cache_dir)?;
            let result = crate::disk::prune_dir_keeping(cache_dir, limit, keep)?;
            guard.release();
            Ok(Some(result))
        }
    }
}

/// The source a build against a cache directory was last known to come from.
/// Compared by [`needs_refresh`] on every acquire, so a cache directory that
/// only ever sees one worktree/head pair never pays a clean it does not need.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// The worktree the build ran from.
    pub worktree: String,
    /// The commit it built.
    pub head: String,
}

impl Identity {
    /// Build an identity from a worktree path and the commit it is at.
    #[must_use]
    pub fn new(worktree: &Path, head: &str) -> Identity {
        Identity {
            worktree: worktree.display().to_string(),
            head: head.to_owned(),
        }
    }
}

/// Has the source building against `cache_dir` changed since the last record?
/// True (needs a refresh) whenever nothing was ever recorded — the
/// conservative default for a cache directory this process has not tracked
/// before.
#[must_use]
pub fn needs_refresh(home: &Path, cache_dir: &Path, current: &Identity) -> bool {
    let path = identity_path(home, cache_dir);
    let Ok(body) = std::fs::read_to_string(path) else {
        return true;
    };
    match serde_json::from_str::<Identity>(&body) {
        Ok(recorded) => &recorded != current,
        Err(_) => true,
    }
}

/// Persist `identity` as the last known source for `cache_dir`.
pub fn record_identity(home: &Path, cache_dir: &Path, identity: &Identity) -> Result<()> {
    let path = identity_path(home, cache_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(identity).context("serialize cache identity")?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &body).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

/// Forget the recorded source identity for `cache_dir`, so the next
/// [`ensure_fresh`] call cannot skip its clean on the strength of a stale
/// match.
///
/// For a builder that does not itself have one coherent (worktree, head) to
/// record - an implement or fix wave, where several different worktrees
/// deliberately share the cache concurrently - there is nothing correct to
/// write in place of the old identity. Removing the record is still correct:
/// it costs the next tracked caller ([`ensure_fresh`] at `e2e`/`gate`) one
/// clean it might not have strictly needed, in exchange for never trusting a
/// match against a write this module never observed. Best-effort: a stale
/// record surviving a failed removal is no worse than the record this
/// replaces.
pub fn invalidate_identity(home: &Path, cache_dir: &Path) {
    let _ = std::fs::remove_file(identity_path(home, cache_dir));
}

/// Parse `cargo metadata --no-deps`'s JSON for the names of packages defined
/// in the workspace itself — never a dependency, which is exactly the
/// distinction that keeps a freshness fix from also discarding a downloaded
/// crate's compiled artifacts on every worktree switch. Pure, so the parse
/// is tested against fixture text without a `cargo` on the test machine.
#[must_use]
pub fn parse_workspace_package_names(metadata_json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata_json) else {
        return Vec::new();
    };
    value
        .get("packages")
        .and_then(|p| p.as_array())
        .map(|packages| {
            packages
                .iter()
                .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Every `--manifest-path` the given verify commands pass, in order of first
/// appearance, without duplicates. Understands `--manifest-path X` and
/// `--manifest-path=X`, with `'` / `"` quoting. Pure.
#[must_use]
pub fn extract_manifest_paths(commands: &[String]) -> Vec<PathBuf> {
    const KEY: &str = "--manifest-path";
    let mut out: Vec<PathBuf> = Vec::new();
    for command in commands {
        let mut rest = command.as_str();
        while let Some(at) = rest.find(KEY) {
            rest = &rest[at + KEY.len()..];
            let value = if let Some(r) = rest.strip_prefix('=') {
                r
            } else if rest.starts_with(char::is_whitespace) {
                rest.trim_start()
            } else {
                continue;
            };
            let value = if let Some(s) = value.strip_prefix('\'') {
                s.split('\'').next().unwrap_or("")
            } else if let Some(s) = value.strip_prefix('"') {
                s.split('"').next().unwrap_or("")
            } else {
                let end = value.find(char::is_whitespace).unwrap_or(value.len());
                &value[..end]
            };
            if !value.is_empty() {
                let path = PathBuf::from(value);
                if !out.contains(&path) {
                    out.push(path);
                }
            }
        }
    }
    out
}

/// Where cargo is asked about the workspace's own packages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The worktree root, as before (no `--manifest-path`).
    Root,
    /// A manifest named by a verify command, resolved against the worktree.
    Manifest(PathBuf),
}

/// Decide which manifests `cargo metadata` / `cargo clean -p` run against: the
/// root when it has a `Cargo.toml`, plus every verify-named manifest that
/// exists. Nothing at all is a valid answer (no crate, or one the commands do
/// not name). Pure apart from `exists`.
fn plan_targets(
    worktree: &Path,
    manifests: &[PathBuf],
    exists: impl Fn(&Path) -> Result<bool>,
) -> Result<Vec<Target>> {
    let mut targets = Vec::new();
    if exists(&worktree.join("Cargo.toml"))? {
        targets.push(Target::Root);
    }
    for m in manifests {
        let full = if m.is_absolute() {
            m.clone()
        } else {
            worktree.join(m)
        };
        if exists(&full)? {
            targets.push(Target::Manifest(full));
        } else {
            tracing::warn!(
                manifest = %m.display(),
                "build cache: --manifest-path from a verify command does not exist; skipped"
            );
        }
    }
    Ok(targets)
}

/// Existence of a file: only NotFound counts as "no"; any other I/O error
/// propagates so an unreadable tree is never mistaken for an empty one.
fn file_exists(path: &Path) -> Result<bool> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
    }
}

/// Selectively invalidate the workspace's own compiled artifacts in
/// `cache_dir` — `cargo clean -p <name> --target-dir <cache_dir>` for every
/// package `cargo metadata` reports as local to `worktree`, never a bare
/// `cargo clean` (which would throw away every dependency's compile too).
/// Returns `None` when there is no manifest to ask (no cargo is spawned).
/// Real subprocess execution: never called from a test, only from
/// [`ensure_fresh`] in the running binary.
fn refresh_stale_packages(
    worktree: &Path,
    cache_dir: &Path,
    manifests: &[PathBuf],
    isolated: bool,
) -> Result<Option<Vec<String>>> {
    let targets = plan_targets(worktree, manifests, file_exists)?;
    if targets.is_empty() {
        return Ok(None);
    }
    let mut all = Vec::new();
    let mut failed = Vec::new();
    for target in &targets {
        let manifest_arg = match target {
            Target::Root => None,
            Target::Manifest(m) => Some(m),
        };
        let mut cmd = if isolated {
            crate::build_target::command::cargo(cache_dir)?
        } else {
            std::process::Command::new("cargo")
        };
        if !isolated {
            crate::build_target::command::clear_std(&mut cmd)?;
        }
        cmd.args(["metadata", "--no-deps", "--format-version", "1"]);
        if let Some(m) = manifest_arg {
            cmd.arg("--manifest-path").arg(m);
        }
        let meta = cmd
            .current_dir(worktree)
            .quiet()
            .output()
            .context("run `cargo metadata`")?;
        if !meta.status.success() {
            bail!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&meta.stderr)
            );
        }
        let names = parse_workspace_package_names(&String::from_utf8_lossy(&meta.stdout));
        for name in &names {
            let mut clean = if isolated {
                crate::build_target::command::cargo(cache_dir)?
            } else {
                std::process::Command::new("cargo")
            };
            clean.arg("clean").arg("-p").arg(name);
            if let Some(m) = manifest_arg {
                clean.arg("--manifest-path").arg(m);
            }
            if !isolated {
                crate::build_target::command::clear_std(&mut clean)?;
                clean.arg("--target-dir").arg(cache_dir);
            }
            let out = clean
                .current_dir(worktree)
                .quiet()
                .output()
                .with_context(|| format!("cargo clean -p {name}"))?;
            if !out.status.success() {
                // A failure here — a Windows test executable still holding its
                // own file open is the case the evidence log records — means the
                // stale artifact this was meant to remove may still be sitting
                // in `cache_dir`. Collecting it rather than only warning is what
                // lets `ensure_fresh` refuse to record the new identity: the
                // next reuse must not be told this cache is confirmed to match
                // `identity` when a piece of the *previous* one could not be
                // proven gone.
                failed.push(format!(
                    "{name}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        for n in names {
            if !all.contains(&n) {
                all.push(n);
            }
        }
    }
    if !failed.is_empty() {
        bail!(
            "cargo clean -p failed for {} package(s): {}",
            failed.len(),
            failed.join("; ")
        );
    }
    Ok(Some(all))
}

/// What cargo itself writes into a target directory it creates.
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by cargo.\n\
# For information about cache directory tags see https://bford.info/cachedir/\n";

/// Recreate `CACHEDIR.TAG` in a cargo target directory that lost it, so
/// `cargo clean -p` stops refusing. Returns whether a tag was written.
///
/// Heals caches an older prune already broke. Safe because the caller holds the
/// lease, `cache_dir` is the directory magi itself handed cargo as its target,
/// and it is only done when `.rustc_info.json` proves cargo has built there — a
/// misconfigured path is never dressed up as a cargo target. An existing tag is
/// never touched (`create_new`), and a missing directory is left for cargo.
fn restore_cachedir_tag(cache_dir: &Path) -> Result<bool> {
    use std::io::Write as _;
    if !cache_dir.is_dir() || !cache_dir.join(".rustc_info.json").is_file() {
        return Ok(false);
    }
    let tag = cache_dir.join("CACHEDIR.TAG");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tag)
    {
        Ok(mut f) => {
            f.write_all(CACHEDIR_TAG.as_bytes())
                .with_context(|| format!("write {}", tag.display()))?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e).with_context(|| format!("create {}", tag.display())),
    }
}

/// Guarantee that a build against `cache_dir` from `(worktree, head)` never
/// silently reuses another source's compiled output: clean the workspace's
/// own packages out of the cache when the recorded identity disagrees, then
/// record the new one. A no-op — no subprocess spawned — when the identity
/// already matches, which is the common case once a cache directory settles
/// on one worktree for a while.
///
/// Called with the lease already held: this is a mutation of the cache
/// directory's contents, and it must never race a concurrent build the same
/// way a plain `cargo clean` run by hand would not.
pub fn ensure_fresh(
    home: &Path,
    cache_dir: &Path,
    identity: &Identity,
    manifests: &[PathBuf],
) -> Result<()> {
    ensure_fresh_with(home, cache_dir, identity, manifests, false)
}

pub(crate) fn ensure_fresh_with(
    home: &Path,
    cache_dir: &Path,
    identity: &Identity,
    manifests: &[PathBuf],
    isolated: bool,
) -> Result<()> {
    match restore_cachedir_tag(cache_dir) {
        Ok(true) => tracing::info!(
            cache = %cache_dir.display(),
            "build cache: restored a missing CACHEDIR.TAG"
        ),
        Ok(false) => {}
        // Not fatal: `cargo clean -p` below reports the real consequence.
        Err(e) => tracing::warn!(error = %e, "build cache: could not restore CACHEDIR.TAG"),
    }
    if needs_refresh(home, cache_dir, identity) {
        let worktree = PathBuf::from(&identity.worktree);
        match refresh_stale_packages(&worktree, cache_dir, manifests, isolated)? {
            Some(cleaned) => tracing::info!(
                ?cleaned,
                cache = %cache_dir.display(),
                "build cache: source identity changed; cleaned the workspace's own packages before reuse"
            ),
            None => {
                // No Cargo.toml at the root and none named by a verify
                // command: there is nothing to clean by name, and a crate
                // we could not locate may have left stale output behind, so
                // the identity is not vouched for either.
                tracing::warn!(
                    cache = %cache_dir.display(),
                    "build cache: no Cargo manifest found for the freshness check; skipping the package clean"
                );
                invalidate_identity(home, cache_dir);
                return Ok(());
            }
        }
    }
    record_identity(home, cache_dir, identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(pid: u32) -> Owner {
        Owner {
            run: "r1".to_owned(),
            node: "gate".to_owned(),
            seat: "gate".to_owned(),
            pid,
            worktree: "/w".to_owned(),
            head: "deadbeef".to_owned(),
        }
    }

    #[test]
    fn inspecting_ownership_requires_the_named_cache_and_a_confirmed_live_run() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        let mut who = owner(321);
        who.run = "20260904-014540-88c0".into();
        let _lease = match try_acquire(home.path(), &cache, &who).unwrap() {
            AcquireOutcome::Acquired(guard) => guard,
            AcquireOutcome::Busy(busy) => panic!("{busy:?}"),
        };
        let probe = |live| inspect_with(home.path(), &cache, |_, _| live, |_, _| Ok(true));
        assert!(matches!(probe(None), LeaseInspection::Unknown { .. }));
        assert!(matches!(
            probe(Some(false)),
            LeaseInspection::UnnamedOutputs { .. }
        ));
        assert!(matches!(probe(Some(true)), LeaseInspection::Active { owner, .. } if owner == who));

        let path = lease_path(home.path(), &cache);
        let mut record = read_lease(&path).unwrap();
        record.cache_dir = home.path().join("other").display().to_string();
        let raw = serde_json::to_vec(&record).unwrap();
        std::fs::write(&path, &raw).unwrap();
        assert!(matches!(probe(Some(true)), LeaseInspection::Unknown { .. }));
        assert_eq!(std::fs::read(path).unwrap(), raw);
    }

    #[test]
    fn a_missing_cachedir_tag_is_restored_only_for_a_cargo_target() {
        let t = tempfile::TempDir::new().expect("temp");
        let cache = t.path().join("cache");
        assert!(!restore_cachedir_tag(&cache).expect("missing dir"));
        assert!(!cache.exists(), "a missing directory is left for cargo");

        std::fs::create_dir_all(&cache).expect("mkdir");
        assert!(!restore_cachedir_tag(&cache).expect("no rustc info"));
        assert!(!cache.join("CACHEDIR.TAG").exists());

        std::fs::write(cache.join(".rustc_info.json"), "{}").expect("info");
        assert!(restore_cachedir_tag(&cache).expect("restore"));
        let body = std::fs::read_to_string(cache.join("CACHEDIR.TAG")).expect("tag");
        assert_eq!(
            body.lines().next(),
            Some("Signature: 8a477f597d28d172789f06886806bc55")
        );

        std::fs::write(cache.join("CACHEDIR.TAG"), "custom").expect("custom");
        assert!(!restore_cachedir_tag(&cache).expect("existing"));
        assert_eq!(
            std::fs::read_to_string(cache.join("CACHEDIR.TAG")).expect("tag"),
            "custom"
        );
    }

    #[test]
    fn an_uncontended_lease_is_acquired_and_freed_on_release() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let this = std::process::id();
        match try_acquire(home.path(), &cache, &owner(this)).expect("acquire") {
            AcquireOutcome::Acquired(g) => {
                assert!(in_use(home.path(), &cache), "held while the guard lives");
                g.release();
            }
            AcquireOutcome::Busy(b) => panic!("unexpectedly busy: {b:?}"),
        }
        assert!(!in_use(home.path(), &cache), "freed after release");
    }

    #[test]
    fn a_lease_held_by_a_live_pid_is_reported_active_and_refuses_a_second_acquire() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let this = std::process::id();
        // Acquire as one owner, then try again as a different one — same
        // live pid (this test process), different run/seat, which is exactly
        // "another owner, still alive" without needing to fork a process.
        let _first =
            try_acquire(home.path(), &cache, &owner(this)).expect("first acquire succeeds");
        let mut second_owner = owner(this);
        second_owner.run = "r2".to_owned();
        match try_acquire(home.path(), &cache, &second_owner).expect("no io error") {
            AcquireOutcome::Busy(Busy::Active(held_by)) => assert_eq!(held_by.run, "r1"),
            other => panic!("expected Busy::Active, got a different outcome: {other:?}"),
        }
        assert!(in_use(home.path(), &cache));
    }

    impl std::fmt::Debug for AcquireOutcome {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                AcquireOutcome::Acquired(_) => write!(f, "Acquired"),
                AcquireOutcome::Busy(b) => write!(f, "Busy({b:?})"),
            }
        }
    }

    #[test]
    fn a_lease_whose_pid_is_gone_is_stale_and_reclaimed_by_the_next_acquirer() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        // Liveness is injected rather than asked of the real OS - a "known
        // dead" pid cannot be produced portably (see `classify_with`'s doc):
        // an out-of-range value reads as *unavailable* to `tasklist`, not
        // dead, and the conservative policy then reports it alive, which is
        // exactly what made this test flaky before this fix.
        let dead_owner = owner(999_999);
        let path = lease_path(home.path(), &cache);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_new(
            &path,
            &cache,
            &dead_owner,
            crate::lock_file::Retry::new(None),
        )
        .expect("seed a stale lease");
        assert_eq!(
            classify_with(&path, |_| false),
            Status::Stale(dead_owner.clone())
        );

        match try_acquire_with(home.path(), &cache, &owner(std::process::id()), |_| false)
            .expect("acquire")
        {
            AcquireOutcome::Acquired(_) => {}
            other => panic!("stale lease should have been reclaimed: {other:?}"),
        }
    }

    #[test]
    fn an_unreadable_lease_is_unknown_and_never_reclaimed() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let path = lease_path(home.path(), &cache);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(classify(&path), Status::Unknown);
        assert!(in_use(home.path(), &cache), "unknown counts as in use");
        match try_acquire(home.path(), &cache, &owner(std::process::id())).expect("no io error") {
            AcquireOutcome::Busy(Busy::Unknown) => {}
            other => panic!("expected Busy::Unknown, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn waiting_for_a_busy_lease_times_out_within_its_own_budget() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let _held = try_acquire(home.path(), &cache, &owner(std::process::id()))
            .expect("acquire")
            .pipe();
        let mut waiter = owner(std::process::id());
        waiter.run = "r2".to_owned();
        let started = std::time::Instant::now();
        let err = wait_for(
            home.path(),
            &cache,
            &waiter,
            Duration::from_millis(150),
            Duration::from_millis(20),
        )
        .await
        .expect_err("still held, must time out");
        assert!(started.elapsed() < Duration::from_secs(2), "bounded wait");
        assert!(
            err.to_string().contains("r1"),
            "names the current holder: {err}"
        );
    }

    #[tokio::test]
    async fn a_wait_succeeds_as_soon_as_the_lease_is_released() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let guard =
            match try_acquire(home.path(), &cache, &owner(std::process::id())).expect("acquire") {
                AcquireOutcome::Acquired(g) => g,
                AcquireOutcome::Busy(b) => panic!("unexpectedly busy: {b:?}"),
            };
        let home_path = home.path().to_path_buf();
        let cache_path = cache.clone();
        let mut waiter = owner(std::process::id());
        waiter.run = "r2".to_owned();
        let wait = tokio::spawn(async move {
            wait_for(
                &home_path,
                &cache_path,
                &waiter,
                Duration::from_secs(5),
                Duration::from_millis(10),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        guard.release();
        let acquired = wait.await.expect("task").expect("acquire after release");
        acquired.release();
    }

    #[test]
    fn inventory_reports_active_stale_and_unknown_but_not_free() {
        let home = tempfile::TempDir::new().expect("temp");
        let active_cache = home.path().join("active");
        let stale_cache = home.path().join("stale");
        let unknown_cache = home.path().join("unknown");

        let _held =
            try_acquire(home.path(), &active_cache, &owner(std::process::id())).expect("acquire");
        let stale_path = lease_path(home.path(), &stale_cache);
        std::fs::create_dir_all(stale_path.parent().unwrap()).unwrap();
        write_new(
            &stale_path,
            &stale_cache,
            &owner(999_999),
            crate::lock_file::Retry::new(None),
        )
        .unwrap();
        let unknown_path = lease_path(home.path(), &unknown_cache);
        std::fs::write(&unknown_path, b"garbage").unwrap();

        // Liveness injected as `false` for everyone but this test process -
        // see `a_lease_whose_pid_is_gone_is_stale_and_reclaimed_by_the_next_acquirer`
        // for why the real OS query cannot portably produce a "confirmed
        // dead" answer.
        let entries = inventory_with(home.path(), |pid| pid == std::process::id());
        assert_eq!(entries.len(), 3, "{entries:?}");
        let by_dir = |dir: &Path| {
            entries
                .iter()
                .find(|e| e.cache_dir == dir.display().to_string())
                .unwrap_or_else(|| panic!("no entry for {}", dir.display()))
        };
        assert!(matches!(
            by_dir(&active_cache).status,
            EntryStatus::Active(_)
        ));
        assert!(matches!(by_dir(&stale_cache).status, EntryStatus::Stale(_)));
        // A lease this corrupted cannot name its own `cache_dir` - the point
        // of this third case - so it is found by status instead of by path,
        // and its reported path must still point somewhere a human can act
        // on: the lease file itself.
        let unknown = entries
            .iter()
            .find(|e| matches!(e.status, EntryStatus::Unknown))
            .unwrap_or_else(|| panic!("no Unknown entry: {entries:?}"));
        assert!(
            unknown
                .cache_dir
                .contains(&unknown_path.display().to_string()),
            "{unknown:?}"
        );
    }

    #[test]
    fn a_released_lease_is_reported_idle_from_the_catalog_not_dropped_entirely() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let this = std::process::id();

        match try_acquire(home.path(), &cache, &owner(this)).expect("acquire") {
            AcquireOutcome::Acquired(g) => g.release(),
            AcquireOutcome::Busy(b) => panic!("unexpectedly busy: {b:?}"),
        }

        // The lease file is gone - `in_use` reads this path as free - but the
        // catalog written on acquire must still name it as a cache magi once
        // leased, exactly the gap the 2026-09-12 recovery evidence found:
        // an orphaned cache indistinguishable from one that never existed.
        assert!(!in_use(home.path(), &cache));
        let entries = inventory_with(home.path(), |pid| pid == this);
        let entry = entries
            .iter()
            .find(|e| e.cache_dir == cache.display().to_string())
            .unwrap_or_else(|| panic!("no entry for a released cache: {entries:?}"));
        match &entry.status {
            EntryStatus::Idle(o) => assert_eq!(o.run, "r1"),
            other => panic!("expected Idle, got {other:?}"),
        }
    }

    #[test]
    fn reacquiring_a_released_cache_reports_active_not_idle() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let this = std::process::id();
        match try_acquire(home.path(), &cache, &owner(this)).expect("acquire") {
            AcquireOutcome::Acquired(g) => g.release(),
            AcquireOutcome::Busy(b) => panic!("unexpectedly busy: {b:?}"),
        }
        let _held = try_acquire(home.path(), &cache, &owner(this)).expect("reacquire");
        let entries = inventory_with(home.path(), |pid| pid == this);
        assert_eq!(
            entries.len(),
            1,
            "the catalog row must not duplicate the live lease: {entries:?}"
        );
        assert!(matches!(entries[0].status, EntryStatus::Active(_)));
    }

    #[test]
    fn maintenance_prune_refuses_a_cache_a_live_owner_holds() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("big"), vec![0u8; 100]).unwrap();
        let _held = try_acquire(home.path(), &cache, &owner(std::process::id())).expect("acquire");

        let result = maintenance_prune(home.path(), &cache, 1).expect("no io error");
        assert!(
            result.is_none(),
            "must not prune while a live owner holds it"
        );
        assert!(cache.join("big").exists(), "nothing was deleted");
    }

    #[test]
    fn maintenance_prune_acts_once_the_cache_is_free_and_releases_after() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("big"), vec![0u8; 100]).unwrap();

        let pruned = maintenance_prune(home.path(), &cache, 1)
            .expect("no io error")
            .expect("cache was free");
        assert!(pruned.freed > 0);
        assert!(
            !in_use(home.path(), &cache),
            "the maintenance lease was released"
        );
    }

    #[test]
    fn identity_drift_is_detected_once_and_then_settles() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let a = Identity {
            worktree: "/w/a".to_owned(),
            head: "aaaa".to_owned(),
        };
        let b = Identity {
            worktree: "/w/b".to_owned(),
            head: "bbbb".to_owned(),
        };
        assert!(
            needs_refresh(home.path(), &cache, &a),
            "nothing recorded yet"
        );
        record_identity(home.path(), &cache, &a).expect("record");
        assert!(
            !needs_refresh(home.path(), &cache, &a),
            "same identity, no refresh needed"
        );
        assert!(needs_refresh(home.path(), &cache, &b), "different source");
        record_identity(home.path(), &cache, &b).expect("record");
        assert!(!needs_refresh(home.path(), &cache, &b));
    }

    #[test]
    fn invalidating_forgets_a_recorded_identity_so_the_next_check_refreshes() {
        let home = tempfile::TempDir::new().expect("temp");
        let cache = home.path().join("cache");
        let a = Identity {
            worktree: "/w/a".to_owned(),
            head: "aaaa".to_owned(),
        };
        record_identity(home.path(), &cache, &a).expect("record");
        assert!(!needs_refresh(home.path(), &cache, &a));

        // An untracked writer (an implement/fix wave, which shares the cache
        // across several worktrees at once and so has no single identity of
        // its own to record) touched the cache in between; the next tracked
        // caller must not trust the old match anymore.
        invalidate_identity(home.path(), &cache);
        assert!(
            needs_refresh(home.path(), &cache, &a),
            "invalidation must not be skippable by asking about the same identity again"
        );

        // Invalidating a cache directory nothing ever recorded is a no-op,
        // not an error.
        invalidate_identity(home.path(), &home.path().join("never-recorded"));
    }

    #[test]
    fn workspace_package_names_are_read_from_cargo_metadata_json() {
        let fixture = r#"{
            "packages": [
                {"name": "magi", "version": "0.1.0"},
                {"name": "magi-cli", "version": "0.1.0"}
            ],
            "workspace_members": []
        }"#;
        let mut names = parse_workspace_package_names(fixture);
        names.sort();
        assert_eq!(names, vec!["magi".to_owned(), "magi-cli".to_owned()]);
        assert_eq!(
            parse_workspace_package_names("not json"),
            Vec::<String>::new()
        );
        assert_eq!(parse_workspace_package_names("{}"), Vec::<String>::new());
    }

    #[test]
    fn slugs_are_stable_and_filesystem_safe() {
        let a = slug(Path::new(r"C:\Users\op\Temp\magi-target"));
        let b = slug(Path::new(r"C:\Users\op\Temp\magi-target"));
        assert_eq!(a, b, "same input, same slug");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "filesystem-safe: {a}"
        );
    }

    #[test]
    fn busy_active_describes_the_holder() {
        let b = Busy::Active(owner(123));
        let s = b.describe();
        assert!(
            s.contains("r1") && s.contains("gate") && s.contains("123"),
            "{s}"
        );
    }

    trait Pipe: Sized {
        fn pipe(self) -> Guard;
    }
    impl Pipe for AcquireOutcome {
        fn pipe(self) -> Guard {
            match self {
                AcquireOutcome::Acquired(g) => g,
                AcquireOutcome::Busy(b) => panic!("expected Acquired, got Busy({b:?})"),
            }
        }
    }

    fn cmds(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn manifest_paths_are_read_in_every_spelling() {
        let got = extract_manifest_paths(&cmds(&[
            "cargo test --manifest-path tools/a/Cargo.toml",
            "cargo build --manifest-path=tools/b/Cargo.toml --release",
            "cargo fmt --manifest-path 'q q/Cargo.toml'",
            "cargo clippy --manifest-path \"d/Cargo.toml\" && cargo test --manifest-path tools/a/Cargo.toml",
        ]));
        let want: Vec<PathBuf> = [
            "tools/a/Cargo.toml",
            "tools/b/Cargo.toml",
            "q q/Cargo.toml",
            "d/Cargo.toml",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(got, want);
        assert!(extract_manifest_paths(&cmds(&["cargo test", "cd x && cargo test"])).is_empty());
    }

    #[test]
    fn plan_targets_covers_blog_root_both_and_none() {
        let w = Path::new("/w");
        let only = |set: &'static [&'static str]| {
            move |p: &Path| Ok(set.iter().any(|s| p == Path::new(s)))
        };
        let m = vec![PathBuf::from("tools/postprocess/Cargo.toml")];
        let blog = plan_targets(w, &m, only(&["/w/tools/postprocess/Cargo.toml"])).unwrap();
        assert_eq!(
            blog,
            vec![Target::Manifest(PathBuf::from(
                "/w/tools/postprocess/Cargo.toml"
            ))]
        );
        let root = plan_targets(w, &[], only(&["/w/Cargo.toml"])).unwrap();
        assert_eq!(root, vec![Target::Root]);
        let both = plan_targets(
            w,
            &m,
            only(&["/w/Cargo.toml", "/w/tools/postprocess/Cargo.toml"]),
        )
        .unwrap();
        assert_eq!(both.len(), 2);
        assert_eq!(both[0], Target::Root);
        assert!(plan_targets(w, &m, only(&[])).unwrap().is_empty());
        assert!(plan_targets(w, &[], only(&[])).unwrap().is_empty());
    }

    #[test]
    fn a_repo_without_a_reachable_manifest_passes_untouched() {
        let home = tempfile::TempDir::new().expect("temp");
        let wt = tempfile::TempDir::new().expect("temp");
        // Only a nested crate, which no verify command names.
        std::fs::create_dir_all(wt.path().join("sub")).unwrap();
        std::fs::write(wt.path().join("sub/Cargo.toml"), "").unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("artifact"), "x").unwrap();
        let old = Identity {
            worktree: "/w/old".to_owned(),
            head: "old".to_owned(),
        };
        record_identity(home.path(), &cache, &old).unwrap();
        let id = Identity::new(wt.path(), "head");
        ensure_fresh(home.path(), &cache, &id, &[]).expect("must not fail");
        assert_eq!(
            std::fs::read_to_string(cache.join("artifact")).unwrap(),
            "x"
        );
        assert!(
            needs_refresh(home.path(), &cache, &old),
            "identity was invalidated, not recorded"
        );
        assert!(needs_refresh(home.path(), &cache, &id));
    }
}
