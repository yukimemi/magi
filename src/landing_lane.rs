//! Fair, durable coordination of final landings per forge repository and
//! target branch.
//!
//! Everything that happens before the last base synchronisation (candidate
//! work, review, ordinary tests) stays parallel. What this module serialises is
//! the tail: the final base sync/publication, the integrated check wait and the
//! merge itself. One *lane* exists per canonical forge repository (host, owner,
//! name: SSH, HTTPS and clone aliases collapse into one) and target branch;
//! independent lanes never wait on each other.
//!
//! # Ledger (`<home>/landing-lanes/<hash>/`)
//!
//! * `tickets/<seq>.t` - a waiter's place in line. The waiter holds an OS lock
//!   on its own ticket for as long as it wants the place, so a crashed or
//!   parked executor's ticket is provably dead (lock free) and is pruned by the
//!   next contender. Nothing here depends on a clock.
//! * `lane.lock` - held by the current owner. The OS drops it when the holder
//!   dies, so ownership can never go stale, and it is never taken from a live
//!   process because it ran long.
//! * `guard.lock` - short critical section for ticket allocation, pruning and
//!   the grant decision, so "lowest live ticket takes the lane" is atomic.
//! * `holder.json` / `generation` - informational owner record; the generation
//!   increases with every grant and fences side effects ([`LaneGrant::assert_current`]).
//! * `receipts/<op>.json` - written before a forge submission, removed once the
//!   outcome is known. After [`RECEIPT_WAIT_LIMIT`] unresolved submissions
//!   quarantine the lane (`quarantine.json`). A later acquisition observes
//!   the PR again and reopens the lane only on terminal forge evidence.
//!
//! Waiting here spends no repair or attempt budget: the only errors are
//! [`crate::repo_lock::ResourceBlocked`], which the graph refunds.
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::fold_evidence::atomic_write;
use crate::repo_lock::ResourceBlocked;

/// Maximum elapsed time for observing a submitted merge before escalation.
pub const RECEIPT_WAIT_LIMIT: Duration = crate::land::WAIT_CEILING;
const RECEIPT_POLL: Duration = crate::land::POLL;

/// How long a standalone or daemon executor queues before giving the attempt
/// back (a refunded resource block, never a failure).
pub const DEFAULT_WAIT_LIMIT: Duration = Duration::from_secs(6 * 60 * 60);

/// Identity of one lane.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LaneKey {
    repo: String,
    branch: String,
}

impl LaneKey {
    /// A lane for a forge repository named by any URL form of it (remote,
    /// pull request, SSH, HTTPS).
    #[must_use]
    pub fn forge(url: &str, branch: &str) -> Option<Self> {
        Some(Self {
            repo: canonical_repo(url)?,
            branch: branch.to_owned(),
        })
    }

    /// A lane for a repository with no forge: the shared git directory, so
    /// every worktree of the checkout meets in one lane.
    #[must_use]
    pub fn local(common_dir: &Path, branch: &str) -> Self {
        Self {
            repo: format!("local:{}", common_dir.display()),
            branch: branch.to_owned(),
        }
    }

    /// Resolve a lane for a checkout: the PR/remote URL when it names a forge
    /// repository, else the checkout's shared git directory.
    pub async fn resolve(repo: &Path, url: Option<&str>, remote: &str, branch: &str) -> Self {
        if let Some(key) = url.and_then(|u| Self::forge(u, branch)) {
            return key;
        }
        if let Ok(out) = crate::git::git(repo, &["remote", "get-url", remote]).await
            && let Some(key) = Self::forge(out.trim(), branch)
        {
            return key;
        }
        let common = crate::repo_lock::common_dir(repo)
            .await
            .ok()
            .flatten()
            .or_else(|| std::fs::canonicalize(repo).ok())
            .unwrap_or_else(|| repo.to_path_buf());
        Self::local(&common, branch)
    }

    #[must_use]
    /// Human-readable lane identity.
    pub fn label(&self) -> String {
        format!("{}@{}", self.repo, self.branch)
    }

    fn dir(&self, home: &Path) -> PathBuf {
        let digest = Sha256::digest(self.label().as_bytes());
        let name: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
        home.join("landing-lanes").join(name)
    }
}

/// `host/owner/name`, lower-cased, out of any URL form of a forge repository.
/// A pull request URL, `.git` suffix, userinfo and port all fold away.
#[must_use]
pub fn canonical_repo(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = if let Some((_, rest)) = url.split_once("://") {
        rest
    } else if let Some((userhost, path)) = url.split_once(':')
        && !userhost.contains('/')
    {
        // scp-like `git@host:owner/name`
        let host = userhost.rsplit('@').next()?;
        return fold(host, path);
    } else {
        return None;
    };
    let (authority, path) = rest.split_once('/')?;
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?;
    fold(host, path)
}

fn fold(host: &str, path: &str) -> Option<String> {
    let mut parts = path.split('/').filter(|p| !p.is_empty());
    let owner = parts.next()?;
    let name = parts.next()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    if host.is_empty() || owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("{host}/{owner}/{name}").to_ascii_lowercase())
}

/// How an executor waits for its turn.
#[derive(Clone)]
pub struct Wait {
    /// Longest time the executor queues.
    pub limit: Duration,
    /// Interval between turn checks.
    pub poll: Duration,
    /// Reports that the executor was asked to stop waiting.
    pub cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl Wait {
    #[must_use]
    /// The standard wait used by landing paths.
    pub fn standard() -> Self {
        let policy = crate::repo_lock::WaitPolicy::current();
        Self {
            limit: DEFAULT_WAIT_LIMIT,
            poll: Duration::from_millis(500),
            cancelled: Arc::new(move || policy.cancelled()),
        }
    }

    #[must_use]
    /// A wait with a custom ceiling.
    pub fn bounded(limit: Duration) -> Self {
        Self {
            limit,
            ..Self::standard()
        }
    }
}

type HeldMap = BTreeMap<(PathBuf, String), Weak<Inner>>;
static HELD: LazyLock<Mutex<HeldMap>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn held() -> std::sync::MutexGuard<'static, HeldMap> {
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Serialize, Deserialize)]
struct Holder {
    owner: String,
    pid: u32,
    generation: u64,
}

struct Inner {
    dir: PathBuf,
    owner: String,
    generation: u64,
    waited: bool,
    lane: File,
    ticket_path: PathBuf,
    ticket: File,
}

impl Drop for Inner {
    fn drop(&mut self) {
        held().remove(&(self.dir.clone(), self.owner.clone()));
        let _ = std::fs::remove_file(self.dir.join("holder.json"));
        unlock(&self.lane);
        unlock(&self.ticket);
        let _ = std::fs::remove_file(&self.ticket_path);
    }
}

/// Exclusive right to land on one lane. Re-entrant for the same owner within
/// the process (clones share it); released when the last clone drops, and by
/// the OS if the process dies.
#[derive(Clone)]
pub struct LaneGrant {
    inner: Arc<Inner>,
}

impl LaneGrant {
    #[must_use]
    /// The grant's owner generation.
    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    /// Did the executor have to queue behind another before being granted?
    /// Callers revalidate what they judged before the wait when it did.
    #[must_use]
    pub fn waited(&self) -> bool {
        self.inner.waited
    }

    /// The owner that holds the lane.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.inner.owner
    }

    /// Fail unless this grant is still the lane's recorded owner generation.
    /// Every submission checks it first, so a stale handle cannot act.
    pub fn assert_current(&self) -> Result<()> {
        let bytes = std::fs::read(self.inner.dir.join("holder.json"))
            .context("landing lane ownership record is missing")?;
        let holder: Holder = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            holder.owner == self.inner.owner && holder.generation == self.inner.generation,
            "landing lane ownership moved to another generation"
        );
        Ok(())
    }

    /// Durably record an intended forge submission before making it.
    pub fn begin_receipt(&self, op: &str, pr: &str, head: &str, base: &str) -> Result<Receipt> {
        self.begin_receipt_at(op, pr, head, base, jiff::Timestamp::now().as_second())
    }

    pub(crate) fn begin_receipt_at(
        &self,
        op: &str,
        pr: &str,
        head: &str,
        base: &str,
        now: i64,
    ) -> Result<Receipt> {
        self.assert_current()?;
        let dir = self.inner.dir.join("receipts");
        std::fs::create_dir_all(&dir)?;
        anyhow::ensure!(
            pending_receipts(&self.inner.dir)?.is_empty(),
            "an earlier landing submission is unresolved"
        );
        let receipt = Receipt {
            op: op.to_owned(),
            owner: self.inner.owner.clone(),
            generation: self.inner.generation,
            pr: pr.to_owned(),
            head: head.to_owned(),
            base: base.to_owned(),
            state: ReceiptState::Started,
            checks: 0,
            started_at: Some(now),
        };
        receipt.write(&self.inner.dir)?;
        Ok(receipt)
    }

    /// The receipt left by an earlier submission of `op`, if any.
    pub fn receipt(&self, op: &str) -> Result<Option<Receipt>> {
        read_receipt(&self.inner.dir, op)
    }

    /// The outstanding submission, if any. Reconcile before mutating the PR.
    pub fn pending_receipt(&self) -> Result<Option<Receipt>> {
        Ok(pending_receipts(&self.inner.dir)?.into_iter().next())
    }

    /// Quarantine this lane after an uncertain submission can no longer be
    /// resolved by observation. The grant is the caller's last act on it.
    pub fn quarantine(&self, receipt: &Receipt, why: &str) -> Result<()> {
        let body = serde_json::json!({"op": receipt.op, "pr": receipt.pr, "head": receipt.head, "why": why});
        atomic_write(
            &self.inner.dir.join("quarantine.json"),
            &serde_json::to_vec(&body)?,
        )
    }

    /// Persist an observation. Accepted operations remain accepted; rapid
    /// polling and transient errors cannot prematurely expire the time limit.
    pub fn note_check(&self, receipt: &mut Receipt) -> Result<bool> {
        self.note_check_at(receipt, jiff::Timestamp::now().as_second())
    }

    pub(crate) fn note_check_at(&self, receipt: &mut Receipt, now: i64) -> Result<bool> {
        if receipt.state == ReceiptState::Started {
            receipt.state = ReceiptState::Uncertain;
        }
        receipt.checks = receipt.checks.saturating_add(1);
        let started = *receipt.started_at.get_or_insert(now);
        receipt.write(&self.inner.dir)?;
        if now.saturating_sub(started) >= RECEIPT_WAIT_LIMIT.as_secs() as i64 {
            self.quarantine(
                receipt,
                "the forge never confirmed or refused the submitted merge",
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    /// The outcome is known (merged or definitively refused): forget it.
    pub fn settle(&self, receipt: &Receipt) {
        let _ = std::fs::remove_file(receipt_path(&self.inner.dir, &receipt.op));
    }

    /// [`Self::settle`] by operation id.
    pub fn settle_op(&self, op: &str) {
        let _ = std::fs::remove_file(receipt_path(&self.inner.dir, op));
    }

    /// Mark the receipt with a new state.
    pub fn mark(&self, receipt: &mut Receipt, state: ReceiptState) -> Result<()> {
        receipt.state = state;
        receipt.write(&self.inner.dir)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Where an uncertain submission stands.
pub enum ReceiptState {
    /// Written before the call; a crash leaves it here and it reads as unknown.
    Started,
    /// The forge accepted the request; completion is still to be observed.
    Accepted,
    /// The call failed or its outcome could not be read.
    Uncertain,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// The durable record of one intended forge submission.
pub struct Receipt {
    /// Operation id; a retry of the same operation finds the same receipt.
    pub op: String,
    /// Owner that began the submission.
    pub owner: String,
    /// Lane generation that began it.
    pub generation: u64,
    /// Pull request URL.
    pub pr: String,
    /// Head commit the merge was pinned to.
    pub head: String,
    /// Base commit observed when the submission began.
    pub base: String,
    /// Current state.
    pub state: ReceiptState,
    /// Observations of an uncertain outcome so far.
    pub checks: u32,
    /// Durable observation epoch; old receipts start their clock on first observation.
    #[serde(default)]
    pub started_at: Option<i64>,
}

impl Receipt {
    fn write(&self, dir: &Path) -> Result<()> {
        atomic_write(&receipt_path(dir, &self.op), &serde_json::to_vec(self)?)
    }
}

fn receipt_path(dir: &Path, op: &str) -> PathBuf {
    let digest = Sha256::digest(op.as_bytes());
    let name: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    dir.join("receipts").join(format!("{name}.json"))
}

fn read_receipt(dir: &Path, op: &str) -> Result<Option<Receipt>> {
    match std::fs::read(receipt_path(dir, op)) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn pending_receipts(dir: &Path) -> Result<Vec<Receipt>> {
    let entries = match std::fs::read_dir(dir.join("receipts")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut receipts = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            receipts.push(serde_json::from_slice(&std::fs::read(path)?)?);
        }
    }
    Ok(receipts)
}

// The OS lane lock must remain held across observation and settlement.
async fn reconcile_predecessors<F, Fut>(
    grant: &LaneGrant,
    wait: &Wait,
    started: tokio::time::Instant,
    observe: &F,
) -> Result<()>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<crate::land::PrLifecycle>>,
{
    let quarantined = grant.inner.dir.join("quarantine.json").exists();
    for mut receipt in pending_receipts(&grant.inner.dir)? {
        if !quarantined && receipt.owner == grant.owner() {
            continue;
        }
        loop {
            if matches!(
                tokio::time::timeout(Duration::from_secs(60), observe(receipt.pr.clone())).await,
                Ok(Ok(
                    crate::land::PrLifecycle::Merged | crate::land::PrLifecycle::Closed
                ))
            ) {
                std::fs::remove_file(receipt_path(&grant.inner.dir, &receipt.op))?;
                break;
            }
            if quarantined || !grant.note_check(&mut receipt)? {
                return Err(ResourceBlocked(format!(
                    "landing lane quarantined after unconfirmed merge of {}; \
                     reconcile after the forge confirms a terminal outcome",
                    receipt.pr
                ))
                .into());
            }
            if (wait.cancelled)() || started.elapsed() >= wait.limit {
                return Err(ResourceBlocked("landing receipt observation deferred".into()).into());
            }
            tokio::time::sleep(RECEIPT_POLL.min(wait.limit.saturating_sub(started.elapsed())))
                .await;
        }
    }
    if quarantined {
        // A crash between settlement and marker deletion is also recoverable.
        anyhow::ensure!(
            pending_receipts(&grant.inner.dir)?.is_empty(),
            "unresolved quarantine receipt"
        );
        std::fs::remove_file(grant.inner.dir.join("quarantine.json"))?;
    }
    Ok(())
}

/// Explicitly recheck a quarantined lane without submitting any operation.
/// OPEN or unreadable PRs remain fenced; only terminal forge evidence clears it.
pub async fn reconcile_quarantine(home: &Path, url: &str, branch: &str) -> Result<()> {
    let key = LaneKey::forge(url, branch).context("invalid forge repository URL")?;
    if !quarantined(home, &key) {
        return Ok(());
    }
    let _grant = acquire(
        home,
        &key,
        &format!("operator-reconcile-{}", std::process::id()),
        &Wait::bounded(Duration::ZERO),
    )
    .await?;
    Ok(())
}

/// Is the lane quarantined?
#[must_use]
pub fn quarantined(home: &Path, key: &LaneKey) -> bool {
    key.dir(home).join("quarantine.json").exists()
}

/// A place in line. Dropping it (cancellation, error, crash) gives it up.
struct Ticket {
    seq: u64,
    path: PathBuf,
    file: Option<File>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            unlock(&file);
            drop(file);
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn open(path: &Path, create_new: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    if create_new {
        o.create_new(true);
    } else {
        o.create(true).truncate(false);
    }
    o.open(path)
}

fn guard(dir: &Path) -> Result<File> {
    let file = open(&dir.join("guard.lock"), false)?;
    crate::pr_head::lock_file(&file)?;
    Ok(file)
}

fn enqueue(dir: &Path) -> Result<Ticket> {
    let g = guard(dir)?;
    let seq_path = dir.join("seq");
    let seq = std::fs::read_to_string(&seq_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
        + 1;
    atomic_write(&seq_path, seq.to_string().as_bytes())?;
    let path = dir.join("tickets").join(format!("{seq:020}.t"));
    let file = open(&path, true)?;
    crate::pr_head::try_lock_file(&file)?;
    unlock(&g);
    Ok(Ticket {
        seq,
        path,
        file: Some(file),
    })
}

enum Take {
    Granted(File, u64),
    Waiting(usize),
}

/// Decide, atomically, whether `ticket` is first among live waiters and the
/// lane is free. Dead tickets met on the way are pruned.
fn try_take(dir: &Path, owner: &str, ticket: &Ticket) -> Result<Take> {
    let g = guard(dir)?;
    let mut ahead = 0usize;
    for entry in std::fs::read_dir(dir.join("tickets"))?.flatten() {
        let path = entry.path();
        let Some(seq) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        if seq >= ticket.seq {
            continue;
        }
        let Ok(probe) = open(&path, false) else {
            continue;
        };
        if crate::pr_head::try_lock_file(&probe).is_ok() {
            unlock(&probe);
            drop(probe);
            let _ = std::fs::remove_file(&path);
        } else {
            ahead += 1;
        }
    }
    if ahead > 0 {
        return Ok(Take::Waiting(ahead));
    }
    let lane = open(&dir.join("lane.lock"), false)?;
    if crate::pr_head::try_lock_file(&lane).is_err() {
        return Ok(Take::Waiting(0));
    }
    let gen_path = dir.join("generation");
    let generation = std::fs::read_to_string(&gen_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
        + 1;
    atomic_write(&gen_path, generation.to_string().as_bytes())?;
    let holder = Holder {
        owner: owner.to_owned(),
        pid: std::process::id(),
        generation,
    };
    atomic_write(&dir.join("holder.json"), &serde_json::to_vec(&holder)?)?;
    unlock(&g);
    Ok(Take::Granted(lane, generation))
}

/// Take the lane's turn. FIFO among live waiters; a waiter whose executor died
/// or gave up its place is skipped. Same-owner calls are re-entrant.
pub async fn acquire(home: &Path, key: &LaneKey, owner: &str, wait: &Wait) -> Result<LaneGrant> {
    acquire_with(home, key, owner, wait, |pr| async move {
        crate::land::lifecycle(home, &pr).await
    })
    .await
}

async fn acquire_with<F, Fut>(
    home: &Path,
    key: &LaneKey,
    owner: &str,
    wait: &Wait,
    observe: F,
) -> Result<LaneGrant>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<crate::land::PrLifecycle>>,
{
    let dir = key.dir(home);
    if let Some(inner) = held()
        .get(&(dir.clone(), owner.to_owned()))
        .and_then(Weak::upgrade)
    {
        return Ok(LaneGrant { inner });
    }
    std::fs::create_dir_all(dir.join("tickets"))?;
    let _ = std::fs::write(dir.join("key"), key.label());
    let mut ticket = enqueue(&dir)?;
    let started = tokio::time::Instant::now();
    let mut last_ahead = None;
    let mut queued = false;
    loop {
        match try_take(&dir, owner, &ticket)? {
            Take::Granted(lane, generation) => {
                let file = ticket.file.take().context("ticket already released")?;
                let inner = Arc::new(Inner {
                    dir: dir.clone(),
                    owner: owner.to_owned(),
                    generation,
                    waited: queued,
                    lane,
                    ticket_path: ticket.path.clone(),
                    ticket: file,
                });
                let grant = LaneGrant { inner };
                reconcile_predecessors(&grant, wait, started, &observe).await?;
                held().insert((dir, owner.to_owned()), Arc::downgrade(&grant.inner));
                return Ok(grant);
            }
            Take::Waiting(ahead) => {
                queued = true;
                if last_ahead != Some(ahead) {
                    tracing::info!(lane = %key.label(), ahead, owner, "waiting for the landing lane");
                    last_ahead = Some(ahead);
                }
                if (wait.cancelled)() {
                    return Err(ResourceBlocked(format!(
                        "landing lane {} wait cancelled; the place in line was given up",
                        key.label()
                    ))
                    .into());
                }
                if started.elapsed() >= wait.limit {
                    return Err(ResourceBlocked(format!(
                        "landing lane {} stayed busy for {}s",
                        key.label(),
                        wait.limit.as_secs()
                    ))
                    .into());
                }
                tokio::time::sleep(wait.poll).await;
            }
        }
    }
}

#[cfg(unix)]
fn unlock(file: &File) {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor belongs to a live File; flock keeps no pointers.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
}

#[cfg(windows)]
fn unlock(file: &File) {
    use std::os::windows::io::AsRawHandle as _;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn UnlockFile(
            file: *mut std::ffi::c_void,
            offset_low: u32,
            offset_high: u32,
            length_low: u32,
            length_high: u32,
        ) -> i32;
    }
    // SAFETY: a live file handle and the Win32 UnlockFile ABI; failure (never
    // locked) is harmless.
    unsafe { UnlockFile(file.as_raw_handle(), 0, 0, 1, 0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast() -> Wait {
        Wait {
            limit: Duration::from_secs(10),
            poll: Duration::from_millis(5),
            cancelled: Arc::new(|| false),
        }
    }

    fn key(url: &str, branch: &str) -> LaneKey {
        LaneKey::forge(url, branch).unwrap()
    }

    #[test]
    fn aliases_of_one_repository_share_a_lane_and_targets_do_not() {
        let forms = [
            "https://github.com/Owner/Repo.git",
            "git@github.com:owner/repo.git",
            "ssh://git@github.com:22/owner/repo",
            "https://github.com/owner/repo/pull/12",
        ];
        let home = Path::new("h");
        let first = key(forms[0], "main").dir(home);
        for f in forms {
            assert_eq!(key(f, "main").dir(home), first, "{f}");
        }
        assert_ne!(key(forms[0], "release").dir(home), first);
        assert_ne!(
            key("https://github.com/owner/other", "main").dir(home),
            first
        );
        assert!(LaneKey::forge("not a url", "main").is_none());
    }

    #[tokio::test]
    async fn grants_are_fifo_and_exclusive_and_other_lanes_proceed() {
        let home = tempfile::tempdir().unwrap();
        let k = key("https://github.com/o/r", "main");
        let other = key("https://github.com/o/r", "release");
        let first = acquire(home.path(), &k, "a", &fast()).await.unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for name in ["b", "c"] {
            let (h, k, order) = (home.path().to_path_buf(), k.clone(), order.clone());
            tasks.push(tokio::spawn(async move {
                let g = acquire(&h, &k, name, &fast()).await.unwrap();
                order.lock().unwrap().push(name);
                tokio::time::sleep(Duration::from_millis(20)).await;
                drop(g);
            }));
            // Enqueue strictly b before c.
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        // A different target is not blocked by the held lane.
        let independent = acquire(home.path(), &other, "x", &fast()).await.unwrap();
        drop(independent);
        assert!(order.lock().unwrap().is_empty());
        drop(first);
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), ["b", "c"]);
    }

    #[tokio::test]
    async fn same_owner_reenters_and_a_dead_waiter_never_blocks() {
        let home = tempfile::tempdir().unwrap();
        let k = key("https://github.com/o/r", "main");
        let g = acquire(home.path(), &k, "a", &fast()).await.unwrap();
        let again = acquire(home.path(), &k, "a", &fast()).await.unwrap();
        assert_eq!(g.generation(), again.generation());
        // A waiter that is cancelled gives its place up.
        let cancelled = Wait {
            cancelled: Arc::new(|| true),
            ..fast()
        };
        assert!(acquire(home.path(), &k, "gone", &cancelled).await.is_err());
        // A ticket whose holder crashed (no live lock) is pruned, not honoured.
        let dir = k.dir(home.path());
        std::fs::write(dir.join("tickets").join(format!("{:020}.t", 1)), b"").unwrap();
        drop(g);
        drop(again);
        let next = acquire(home.path(), &k, "b", &fast()).await.unwrap();
        assert!(next.generation() > 1);
        next.assert_current().unwrap();
    }

    #[tokio::test]
    async fn queue_wait_ends_as_a_refunded_resource_block() {
        let home = tempfile::tempdir().unwrap();
        let k = key("https://github.com/o/r", "main");
        let _held = acquire(home.path(), &k, "a", &fast()).await.unwrap();
        let short = Wait {
            limit: Duration::from_millis(30),
            ..fast()
        };
        let err = acquire(home.path(), &k, "b", &short).await.err().unwrap();
        assert!(err.is::<ResourceBlocked>());
        // The abandoned ticket does not linger in the ledger.
        let tickets = std::fs::read_dir(k.dir(home.path()).join("tickets")).unwrap();
        assert_eq!(tickets.count(), 1);
    }

    #[tokio::test]
    async fn uncertain_submission_is_bounded_then_quarantines_only_its_lane() {
        let home = tempfile::tempdir().unwrap();
        let k = key("https://github.com/o/r", "main");
        let other = key("https://github.com/o/r", "release");
        let g = acquire(home.path(), &k, "a", &fast()).await.unwrap();
        let mut r = g
            .begin_receipt_at("op-1", "pr", "head", "base", 1_000)
            .unwrap();
        assert_eq!(
            g.receipt("op-1").unwrap().unwrap().state,
            ReceiptState::Started
        );
        for _ in 0..10 {
            assert!(g.note_check_at(&mut r, 1_001).unwrap());
        }
        assert!(!quarantined(home.path(), &k));
        let deadline = 1_000 + RECEIPT_WAIT_LIMIT.as_secs() as i64;
        assert!(g.note_check_at(&mut r, deadline - 1).unwrap());
        assert!(!g.note_check_at(&mut r, deadline).unwrap());
        drop(g);
        assert!(quarantined(home.path(), &k));
        let err = acquire_with(home.path(), &k, "b", &fast(), |_| async {
            Ok(crate::land::PrLifecycle::Open)
        })
        .await
        .err()
        .unwrap();
        assert!(err.is::<ResourceBlocked>());
        drop(acquire(home.path(), &other, "b", &fast()).await.unwrap());
        let g = acquire_with(home.path(), &k, "b", &fast(), |_| async {
            Ok(crate::land::PrLifecycle::Merged)
        })
        .await
        .unwrap();
        assert!(!quarantined(home.path(), &k));
        assert!(g.receipt("op-1").unwrap().is_none());
    }

    #[tokio::test]
    async fn settled_receipts_leave_no_history() {
        let home = tempfile::tempdir().unwrap();
        let k = key("https://github.com/o/r", "main");
        let g = acquire(home.path(), &k, "a", &fast()).await.unwrap();
        let r = g.begin_receipt("op", "pr", "h", "b").unwrap();
        g.settle(&r);
        assert!(g.receipt("op").unwrap().is_none());
        assert_eq!(
            std::fs::read_dir(k.dir(home.path()).join("receipts"))
                .unwrap()
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn crash_writer() {
        let Some(home) = std::env::var_os("MAGI_LANE_CRASH_TEST_HOME") else {
            return;
        };
        let k = key("git@github.com:o/r.git", "main");
        let g = acquire(Path::new(&home), &k, "crashed", &fast())
            .await
            .unwrap();
        g.begin_receipt("op", "pr", "head", "base").unwrap();
        // No Drop: both the ticket and the journal survive an executor exit.
        std::process::exit(0);
    }

    #[tokio::test]
    async fn crashed_holder_fences_an_alias_until_submission_is_resolved() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "landing_lane::tests::crash_writer"])
            .env("MAGI_LANE_CRASH_TEST_HOME", home.path())
            .status()
            .unwrap();
        assert!(status.success());
        let k = key("https://github.com/o/r", "main");
        let other = key("https://github.com/o/r", "release");
        drop(
            acquire(home.path(), &other, "successor", &fast())
                .await
                .unwrap(),
        );
        let short = Wait::bounded(Duration::ZERO);
        for _ in 0..10 {
            let blocked = acquire_with(home.path(), &k, "successor", &short, |_| async {
                anyhow::bail!("temporary forge outage")
            })
            .await;
            assert!(blocked.err().unwrap().is::<ResourceBlocked>());
            assert!(!quarantined(home.path(), &k));
        }
        let g = acquire_with(home.path(), &k, "successor", &fast(), |_| async {
            Ok(crate::land::PrLifecycle::Closed)
        })
        .await
        .unwrap();
        assert!(g.pending_receipt().unwrap().is_none());
    }

    #[tokio::test]
    async fn successor_observes_and_settles_confirmed_predecessor() {
        let home = tempfile::tempdir().unwrap();
        let k = key("https://github.com/o/r", "main");
        let g = acquire(home.path(), &k, "first", &fast()).await.unwrap();
        g.begin_receipt("op", "pr", "head", "base").unwrap();
        assert!(g.begin_receipt("other", "pr", "head", "base").is_err());
        drop(g);
        let g = acquire_with(home.path(), &k, "second", &fast(), |pr| async move {
            assert_eq!(pr, "pr");
            Ok(crate::land::PrLifecycle::Merged)
        })
        .await
        .unwrap();
        assert!(g.pending_receipt().unwrap().is_none());
        g.begin_receipt("next", "pr2", "head", "base").unwrap();
    }
}
