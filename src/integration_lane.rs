//! Fair, per-repository and per-target-branch coordination of the *final*
//! integration turn: the last base synchronization, the integrated
//! verification, the CI watch and the actual merge. Implementation, initial
//! review and ordinary tests never enter a lane.
//!
//! A lane is a directory under `<home>/lanes/<key>` holding:
//!
//! - `lane.lock`: an OS lock owned by the single run whose turn it is. The OS
//!   drops it with the process, so a dead executor can never block successors.
//! - `tickets/<seq>-<run>.json` + `.claim`: a monotonic FIFO ticket per waiting
//!   run. The claim file is locked for as long as an executor is actually
//!   waiting or running. A ticket whose claim is free and that is not marked
//!   `parked` belongs to an executor that is gone (an orphan): it is skipped
//!   and deleted, never waited for.
//!
//! A run that stops waiting (parking, a resource stop, the wait bound) marks its
//! ticket `parked` and keeps its sequence number, so a resume keeps its place
//! in the queue while a parked ticket never blocks the ones behind it. Parked
//! tickets expire after [`PARKED_TTL`], which bounds the stored history.
//!
//! Waiting is a [`ResourceBlocked`](crate::repo_lock::ResourceBlocked) outcome:
//! it is infrastructure scheduling, refunded by the daemon and never charged to
//! an attempt, a round or a time budget.
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::repo_lock::{ResourceBlocked, WaitPolicy};

const POLL: Duration = Duration::from_millis(50);
/// A parked ticket older than this is dropped from the ledger.
const PARKED_TTL_SECS: i64 = 7 * 24 * 3600;
/// Hard cap on parked tickets kept per lane; the oldest go first.
const MAX_PARKED: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ticket {
    run: String,
    seq: u64,
    #[serde(default)]
    parked: bool,
    /// Unix seconds of the last park.
    #[serde(default)]
    at: i64,
}

/// The directory of the lane for one canonical repository and target branch.
pub(crate) fn lane_dir(home: &Path, common_dir: &Path, remote: &str, branch: &str) -> PathBuf {
    let mut hash = Sha256::new();
    hash.update(common_dir.to_string_lossy().as_bytes());
    hash.update([0]);
    hash.update(remote.as_bytes());
    hash.update([0]);
    hash.update(branch.as_bytes());
    let digest = hash.finalize();
    let key: String = digest.iter().take(10).map(|b| format!("{b:02x}")).collect();
    home.join("lanes").join(key)
}

fn contended(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || (cfg!(windows) && error.raw_os_error() == Some(33))
}

fn open(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

fn unlock(file: &File) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        // SAFETY: the descriptor belongs to a live File; see `driver.rs`.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    }
    #[cfg(not(unix))]
    let _ = file;
}

/// `Ok(true)` taken, `Ok(false)` held elsewhere.
fn try_lock(file: &File) -> Result<bool> {
    match crate::pr_head::try_lock_file(file) {
        Ok(()) => Ok(true),
        Err(e) if contended(&e) => Ok(false),
        Err(e) => Err(e).context("lane lock"),
    }
}

fn stem(seq: u64, run: &str) -> String {
    let run: String = run
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{seq:020}-{run}")
}

fn now_secs() -> i64 {
    jiff::Timestamp::now().as_second()
}

fn tickets(dir: &Path) -> Result<Vec<(Ticket, String)>> {
    let mut out = Vec::new();
    let read = match std::fs::read_dir(dir.join("tickets")) {
        Ok(read) => read,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).context("read lane tickets"),
    };
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let Some(seq) = stem.split('-').next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let record = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|text| serde_json::from_str::<Ticket>(&text).ok())
            .unwrap_or(Ticket {
                run: String::new(),
                seq,
                parked: false,
                at: 0,
            });
        out.push((record, stem.to_owned()));
    }
    out.sort_by_key(|(t, _)| t.seq);
    Ok(out)
}

fn remove(dir: &Path, stem: &str) {
    let base = dir.join("tickets");
    std::fs::remove_file(base.join(format!("{stem}.json"))).ok();
    std::fs::remove_file(base.join(format!("{stem}.claim"))).ok();
}

fn write_ticket(dir: &Path, stem: &str, ticket: &Ticket) -> Result<()> {
    let path = dir.join("tickets").join(format!("{stem}.json"));
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(ticket)?)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))
}

/// A run's place in a lane. While `lock` is `None` the run is waiting;
/// once it holds the lane lock it has the turn. Dropping a waiting entry parks
/// its ticket; dropping a turn retires it.
pub(crate) struct Entry {
    dir: PathBuf,
    stem: String,
    ticket: Ticket,
    claim: Option<File>,
    lock: Option<File>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            unlock(&lock);
            drop(lock);
            if let Some(claim) = self.claim.take() {
                unlock(&claim);
            }
            remove(&self.dir, &self.stem);
        } else if let Some(claim) = self.claim.take() {
            self.ticket.parked = true;
            self.ticket.at = now_secs();
            write_ticket(&self.dir, &self.stem, &self.ticket).ok();
            unlock(&claim);
        }
    }
}

impl Entry {
    /// Sequence number of this run's ticket.
    #[cfg(test)]
    pub(crate) fn seq(&self) -> u64 {
        self.ticket.seq
    }

    /// Register (or re-register) `run`, keeping a parked ticket's number.
    async fn register(dir: &Path, run: &str) -> Result<Self> {
        std::fs::create_dir_all(dir.join("tickets"))
            .with_context(|| format!("create {}", dir.display()))?;
        let ledger = open(&dir.join("ledger.lock"))?;
        let mut waited = 0;
        while !try_lock(&ledger)? {
            waited += 1;
            if waited > 200 {
                return Err(ResourceBlocked("integration lane ledger busy".into()).into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let result = (|| {
            let all = tickets(dir)?;
            let existing = all.iter().find(|(t, _)| t.run == run).cloned();
            let (mut ticket, stem_name) = match existing {
                Some((t, s)) => (t, s),
                None => {
                    let seq = all.iter().map(|(t, _)| t.seq).max().unwrap_or(0) + 1;
                    (
                        Ticket {
                            run: run.to_owned(),
                            seq,
                            parked: false,
                            at: 0,
                        },
                        stem(seq, run),
                    )
                }
            };
            let claim = open(&dir.join("tickets").join(format!("{stem_name}.claim")))?;
            if !try_lock(&claim)? {
                return Err(ResourceBlocked(format!(
                    "run {run} already waits in its integration lane"
                ))
                .into());
            }
            ticket.parked = false;
            write_ticket(dir, &stem_name, &ticket)?;
            Ok(Self {
                dir: dir.to_owned(),
                stem: stem_name,
                ticket,
                claim: Some(claim),
                lock: None,
            })
        })();
        unlock(&ledger);
        result
    }

    /// Whether a live executor holds a smaller ticket. Orphans (no executor)
    /// and parked tickets are skipped; orphans and expired tickets are deleted.
    fn live_ahead(&self) -> Result<bool> {
        let all = tickets(&self.dir)?;
        let now = now_secs();
        let mut parked: Vec<&(Ticket, String)> = all
            .iter()
            .filter(|(t, _)| t.parked && t.run != self.ticket.run)
            .collect();
        parked.sort_by_key(|(t, _)| t.at);
        let excess = parked.len().saturating_sub(MAX_PARKED);
        let mut ahead = false;
        for (t, s) in &all {
            if t.run == self.ticket.run && s == &self.stem {
                continue;
            }
            let claim_path = self.dir.join("tickets").join(format!("{s}.claim"));
            let Ok(claim) = open(&claim_path) else {
                continue;
            };
            if !try_lock(&claim)? {
                if t.seq < self.ticket.seq {
                    ahead = true;
                }
                continue;
            }
            let expired = t.parked
                && (now - t.at > PARKED_TTL_SECS
                    || parked.iter().take(excess).any(|(_, name)| name == s));
            if !t.parked || expired {
                unlock(&claim);
                drop(claim);
                remove(&self.dir, s);
            } else {
                unlock(&claim);
            }
        }
        Ok(ahead)
    }

    /// Wait for the turn under `wait`. A bounded or cancelled wait ends in
    /// [`ResourceBlocked`] and parks the ticket.
    pub(crate) async fn enter(dir: &Path, run: &str, wait: &WaitPolicy) -> Result<Self> {
        let mut entry = Self::register(dir, run).await?;
        let lock_file = open(&dir.join("lane.lock"))?;
        let taken = wait
            .wait(async {
                loop {
                    if !entry.live_ahead()? && try_lock(&lock_file)? {
                        return Ok(());
                    }
                    tokio::time::sleep(POLL).await;
                }
            })
            .await
            .map_err(|e| {
                if e.is::<ResourceBlocked>() {
                    ResourceBlocked(format!("integration lane: {e}")).into()
                } else {
                    e
                }
            });
        taken?;
        entry.lock = Some(lock_file);
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick() -> WaitPolicy {
        WaitPolicy::new(Duration::from_millis(300), || false)
    }

    #[tokio::test]
    async fn turns_are_fifo_and_exclusive() {
        let home = tempfile::tempdir().unwrap();
        let dir = lane_dir(home.path(), Path::new("/r/.git"), "origin", "main");
        let first = Entry::enter(&dir, "a", &quick()).await.unwrap();
        // b registers behind a, c behind b; neither may pass a.
        let b = Entry::register(&dir, "b").await.unwrap();
        assert!(b.seq() > first.seq());
        drop(b);
        let err = Entry::enter(&dir, "c", &quick()).await.err().unwrap();
        assert!(err.is::<ResourceBlocked>(), "{err:#}");
        drop(first);
        let c = Entry::enter(&dir, "c", &quick()).await.unwrap();
        drop(c);
    }

    #[tokio::test]
    async fn lanes_are_independent_per_repository_and_branch() {
        let home = tempfile::tempdir().unwrap();
        let one = lane_dir(home.path(), Path::new("/r/.git"), "origin", "main");
        let two = lane_dir(home.path(), Path::new("/r/.git"), "origin", "dev");
        let three = lane_dir(home.path(), Path::new("/s/.git"), "origin", "main");
        assert!(one != two && one != three);
        let _a = Entry::enter(&one, "a", &quick()).await.unwrap();
        let _b = Entry::enter(&two, "b", &quick()).await.unwrap();
        let _c = Entry::enter(&three, "c", &quick()).await.unwrap();
    }

    #[tokio::test]
    async fn orphaned_ticket_does_not_block_successors() {
        let home = tempfile::tempdir().unwrap();
        let dir = lane_dir(home.path(), Path::new("/r/.git"), "origin", "main");
        // An executor that died while waiting: ticket present, claim free,
        // not parked.
        std::fs::create_dir_all(dir.join("tickets")).unwrap();
        let ghost = Ticket {
            run: "ghost".into(),
            seq: 1,
            parked: false,
            at: 0,
        };
        write_ticket(&dir, &stem(1, "ghost"), &ghost).unwrap();
        let turn = Entry::enter(&dir, "live", &quick()).await.unwrap();
        assert!(turn.seq() > 1);
        assert!(tickets(&dir).unwrap().iter().all(|(t, _)| t.run != "ghost"));
    }

    #[tokio::test]
    async fn parked_run_keeps_its_place_and_does_not_block() {
        let home = tempfile::tempdir().unwrap();
        let dir = lane_dir(home.path(), Path::new("/r/.git"), "origin", "main");
        let early = Entry::register(&dir, "early").await.unwrap();
        let seq = early.seq();
        drop(early); // parked
        let turn = Entry::enter(&dir, "late", &quick()).await.unwrap();
        assert!(turn.seq() > seq);
        drop(turn);
        let back = Entry::enter(&dir, "early", &quick()).await.unwrap();
        assert_eq!(back.seq(), seq);
    }

    #[tokio::test]
    async fn expired_parked_tickets_are_pruned() {
        let home = tempfile::tempdir().unwrap();
        let dir = lane_dir(home.path(), Path::new("/r/.git"), "origin", "main");
        std::fs::create_dir_all(dir.join("tickets")).unwrap();
        let old = Ticket {
            run: "old".into(),
            seq: 1,
            parked: true,
            at: now_secs() - PARKED_TTL_SECS - 10,
        };
        write_ticket(&dir, &stem(1, "old"), &old).unwrap();
        let turn = Entry::enter(&dir, "new", &quick()).await.unwrap();
        drop(turn);
        assert!(tickets(&dir).unwrap().is_empty());
    }
}
