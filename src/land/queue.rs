//! Durable integration turn coordination.

use super::*;

/// A final integration turn spans synchronization, verification and merge
/// confirmation, rather than only the writes.
pub(crate) struct LandingTurn {
    _lease: crate::pr_head::OwnerLock,
    pub(super) ledger: PathBuf,
    pub(super) generation: u64,
}

impl LandingTurn {
    pub(super) fn record(
        lease: crate::pr_head::OwnerLock,
        ledger: PathBuf,
        tickets: &mut LandingTickets,
        owner: String,
    ) -> Result<Self> {
        let generation = tickets
            .holder
            .as_ref()
            .map_or(0, |holder| holder.generation)
            .checked_add(1)
            .context("landing generation overflow")?;
        tickets.holder = Some(LandingHolder {
            owner,
            generation,
            since: Timestamp::now().as_second(),
        });
        crate::fold_evidence::atomic_write(&ledger, &serde_json::to_vec(tickets)?)?;
        Ok(Self {
            _lease: lease,
            ledger,
            generation,
        })
    }

    pub(crate) fn ensure_current(&self) -> Result<()> {
        anyhow::ensure!(
            read_tickets(&self.ledger)?
                .holder
                .is_some_and(|holder| holder.generation == self.generation),
            "landing turn generation has changed"
        );
        Ok(())
    }

    pub(crate) async fn verify_target(&self, repo: &Path, url: &str) -> Result<()> {
        self.ensure_current()?;
        let out = gh(
            repo,
            &[
                "pr".into(),
                "view".into(),
                url.into(),
                "--json".into(),
                "url,baseRefName".into(),
            ],
        )
        .await?;
        anyhow::ensure!(out.ok, "cannot recheck merge target: {}", out.combined());
        let observed: serde_json::Value = serde_json::from_str(&out.stdout)?;
        self.check_target(url, &observed)
    }

    fn check_target(&self, url: &str, observed: &serde_json::Value) -> Result<()> {
        let target = observed["url"].as_str().context("missing PR URL")?;
        let base = observed["baseRefName"]
            .as_str()
            .context("missing target branch")?;
        let (repository, branch) = read_tickets(&self.ledger)?
            .lane
            .context("landing turn has no target lane")?;
        anyhow::ensure!(
            target
                .trim_end_matches('/')
                .eq_ignore_ascii_case(url.trim_end_matches('/'))
                && target
                    .rsplit_once("/pull/")
                    .is_some_and(|(repo, _)| repo.eq_ignore_ascii_case(&repository))
                && base == branch,
            "pull request target changed during landing admission"
        );
        Ok(())
    }

    async fn change_submission(
        &self,
        change: impl FnOnce(&mut Option<LandingSubmission>) -> Result<()>,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let _metadata = loop {
            if let Some(lock) = turn_file(&self.ledger.with_extension("ledger-lock"))? {
                break lock;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "landing ledger remained busy"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        self.ensure_current()?;
        let mut tickets = read_tickets(&self.ledger)?;
        change(&mut tickets.submission)?;
        crate::fold_evidence::atomic_write(&self.ledger, &serde_json::to_vec(&tickets)?)
    }

    /// Persist the potentially irreversible call before invoking the forge.
    pub(crate) async fn begin_submission(&self, url: &str, head: &str) -> Result<()> {
        self.change_submission(|pending| {
            anyhow::ensure!(pending.is_none(), "a merge submission is still unresolved");
            *pending = Some(LandingSubmission {
                url: url.to_owned(),
                head: head.to_owned(),
            });
            Ok(())
        })
        .await
    }

    pub(crate) async fn settle_submission(&self, url: &str, head: &str) -> Result<()> {
        self.change_submission(|pending| {
            anyhow::ensure!(
                pending.as_ref().is_some_and(|submission| {
                    submission.url.eq_ignore_ascii_case(url)
                        && submission.head.eq_ignore_ascii_case(head)
                }),
                "merge submission no longer matches the retained head"
            );
            *pending = None;
            Ok(())
        })
        .await
    }

    pub(super) async fn reconcile_submission(&self, repo: &Path) -> Result<()> {
        let Some(submission) = read_tickets(&self.ledger)?.submission else {
            return Ok(());
        };
        let out = gh(
            repo,
            &[
                "pr".into(),
                "view".into(),
                submission.url.clone(),
                "--json".into(),
                "url,state,headRefOid".into(),
            ],
        )
        .await?;
        anyhow::ensure!(out.ok, "cannot reconcile prior merge: {}", out.combined());
        let pr: serde_json::Value = serde_json::from_str(&out.stdout)?;
        anyhow::ensure!(
            pr["url"]
                .as_str()
                .is_some_and(|url| url.eq_ignore_ascii_case(&submission.url)),
            "prior merge observation names another PR"
        );
        match pr["state"].as_str() {
            Some("CLOSED") => {}
            Some("MERGED") => anyhow::ensure!(
                pr["headRefOid"]
                    .as_str()
                    .is_some_and(|head| head.eq_ignore_ascii_case(&submission.head)),
                "prior merge landed a different head; inspect {}",
                submission.url
            ),
            _ => bail!(
                "previous merge submission for {} at {} is unresolved; confirm its merge or close it before retrying this target",
                submission.url,
                submission.head
            ),
        }
        self.settle_submission(&submission.url, &submission.head)
            .await
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct LandingHolder {
    pub(super) owner: String,
    pub(super) generation: u64,
    since: i64,
}

#[derive(Serialize, Deserialize)]
pub(super) struct LandingSubmission {
    url: String,
    pub(super) head: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct AuxiliaryTicket {
    order: u64,
    eligible_until: i64,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct LandingTickets {
    pub(super) next: u64,
    pub(super) tickets: BTreeMap<String, u64>,
    #[serde(default)]
    pub(super) auxiliary: BTreeMap<String, AuxiliaryTicket>,
    #[serde(default)]
    pub(super) holder: Option<LandingHolder>,
    #[serde(default)]
    pub(super) submission: Option<LandingSubmission>,
    #[serde(default)]
    pub(super) lane: Option<(String, String)>,
}

pub(super) fn landing_turn_path(home: &Path, url: &str, base: &str) -> Result<PathBuf> {
    let repository = url
        .rsplit_once("/pull/")
        .context("cannot identify landing repository")?
        .0
        .to_ascii_lowercase();
    let key = format!("{repository}\0{base}");
    use sha2::{Digest, Sha256};
    let encoded: String = Sha256::digest(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(home.join("landing-turns").join(encoded))
}

pub(super) fn turn_file(path: &Path) -> Result<Option<crate::pr_head::OwnerLock>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match crate::pr_head::OwnerLock::acquire(file) {
        Ok(lock) => Ok(Some(lock)),
        Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock
                || cfg!(windows) && error.raw_os_error() == Some(33) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("acquiring integration turn"),
    }
}

pub(super) fn read_tickets(path: &Path) -> Result<LandingTickets> {
    match std::fs::read(path) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LandingTickets::default()),
        Err(error) => Err(error.into()),
    }
}

fn ineligible_reason(home: &Path, id: &str, now: i64) -> Option<&'static str> {
    let Ok(run) = RunState::load_under(id, home) else {
        return Some("run missing or unreadable");
    };
    if run.status != RunStatus::Landing {
        return Some("run is not landing");
    }
    let approval = run.parked
        && run.land_turn_approval.as_ref().is_some_and(|(id, until)| {
            let store = ask::Questions::at(home.join("questions"));
            store.get_for_effects(id).is_ok_and(|q| {
                q.run == run.id
                    && ((q.status.open() && now < *until)
                        || q.resolution()
                            .as_deref()
                            .is_some_and(|answer| approval(Some(answer)) == Approval::Merge))
            })
        });
    if let Some(task) = run.origin.as_ref().and_then(|origin| origin.task.as_ref()) {
        let Ok(task) = crate::queue::Queue::at(home.join("queue")).get(task) else {
            return Some("task missing or unreadable");
        };
        if task.execution_runs().last() != Some(&run.id) {
            return Some("run no longer owns task");
        }
        if task.operator_held() {
            return Some("operator hold");
        }
        if !(task.status.runnable()
            || task.status == crate::queue::TaskStatus::Running
            || approval && task.status == crate::queue::TaskStatus::Blocked)
        {
            return Some("task blocked or not runnable");
        }
        return (!(run.land_turn_waiting || approval))
            .then_some("not waiting for turn or approval grace expired");
    }
    if !run.land_turn_waiting || run.parked {
        return Some("not waiting for turn or parked");
    }
    (run.liveness_under(home, false) != crate::run::Liveness::Live)
        .then_some("driver not confirmed live")
}

pub(super) fn earlier_eligible<'a>(
    home: &Path,
    tickets: &'a LandingTickets,
    order: u64,
    now: i64,
) -> Option<(u64, &'a str)> {
    let runs = tickets
        .tickets
        .iter()
        .filter(|(id, ticket)| **ticket < order && ineligible_reason(home, id, now).is_none())
        .map(|(id, ticket)| (*ticket, id.as_str()));
    let auxiliary = tickets
        .auxiliary
        .iter()
        .filter(|(_, ticket)| ticket.order < order && now < ticket.eligible_until)
        .map(|(url, ticket)| (ticket.order, url.as_str()));
    runs.chain(auxiliary).min_by_key(|(order, _)| *order)
}

pub(super) fn oldest_eligible(home: &Path, tickets: &LandingTickets, id: &str) -> bool {
    tickets.tickets.get(id).is_some_and(|order| {
        earlier_eligible(home, tickets, *order, Timestamp::now().as_second()).is_none()
    })
}

pub(super) fn register_auxiliary_ticket(
    tickets: &mut LandingTickets,
    target: &str,
    eligible_until: i64,
) -> Result<u64> {
    if let Some(ticket) = tickets.auxiliary.get_mut(target) {
        ticket.eligible_until = eligible_until;
        return Ok(ticket.order);
    }
    tickets.next = tickets
        .next
        .checked_add(1)
        .context("landing ticket overflow")?;
    tickets.auxiliary.insert(
        target.to_owned(),
        AuxiliaryTicket {
            order: tickets.next,
            eligible_until,
        },
    );
    Ok(tickets.next)
}

/// Admission only reads the durable ordering; the worker acquires the lock
/// again before it can synchronize or merge.
pub(crate) fn landing_turn_ready(home: &Path, state: &RunState) -> Result<bool> {
    let pr = state.pr.as_ref().context("landing turn wait has no PR")?;
    let path = landing_turn_path(home, &pr.url, &state.base_branch)?;
    let tickets = read_tickets(&path.with_extension("json"))?;
    Ok(oldest_eligible(home, &tickets, &state.id)
        && (!path.exists() || turn_file(&path)?.is_some()))
}

/// Direct release and chat merges participate in the same order. A finite
/// retry window prevents an un-retried control from reserving the turn forever.
pub(crate) async fn auxiliary_landing_turn(
    home: &Path,
    repo: &Path,
    url: &str,
    retry_grace: Duration,
) -> Result<LandingTurn> {
    let out = gh(
        repo,
        &[
            "pr".into(),
            "view".into(),
            url.into(),
            "--json".into(),
            "url,baseRefName".into(),
        ],
    )
    .await?;
    anyhow::ensure!(out.ok, "cannot identify merge target: {}", out.combined());
    let observed: serde_json::Value = serde_json::from_str(&out.stdout)?;
    let target = observed["url"].as_str().context("missing PR URL")?;
    anyhow::ensure!(
        target
            .trim_end_matches('/')
            .eq_ignore_ascii_case(url.trim_end_matches('/')),
        "forge returned a different merge target"
    );
    let base = observed["baseRefName"]
        .as_str()
        .filter(|base| !base.is_empty())
        .context("missing PR target branch")?;
    let path = landing_turn_path(home, target, base)?;
    std::fs::create_dir_all(path.parent().context("landing lock directory")?)?;
    let metadata = turn_file(&path.with_extension("ledger-lock"))?
        .context("landing queue is busy; retry later")?;
    let ledger = path.with_extension("json");
    let mut tickets = read_tickets(&ledger)?;
    tickets.lane = Some((
        target
            .rsplit_once("/pull/")
            .context("missing repository")?
            .0
            .to_ascii_lowercase(),
        base.to_owned(),
    ));
    let now = Timestamp::now().as_second();
    let target_key = target.trim_end_matches('/').to_ascii_lowercase();
    let order = register_auxiliary_ticket(
        &mut tickets,
        &target_key,
        now.saturating_add(i64::try_from(retry_grace.as_secs()).unwrap_or(i64::MAX)),
    )?;
    crate::fold_evidence::atomic_write(&ledger, &serde_json::to_vec(&tickets)?)?;
    if let Some((older, owner)) = earlier_eligible(home, &tickets, order, now) {
        bail!("integration ticket {order} is waiting for ticket {older} ({owner})");
    }
    let lease = turn_file(&path)?.context("landing integration turn is busy; retry later")?;
    tickets
        .auxiliary
        .get_mut(&target_key)
        .context("missing auxiliary ticket")?
        .eligible_until = 0;
    let turn = LandingTurn::record(lease, ledger, &mut tickets, target.to_owned())?;
    drop(metadata);
    turn.reconcile_submission(repo).await?;
    reconcile_legacy_arms(home, repo, target, base).await?;
    Ok(turn)
}

/// Only recorded release bumps are ours to disarm. Register the replacement
/// watcher before taking back the old forge-side reservation; a crash between
/// the two is reconciled by the next turn.
pub(super) async fn reconcile_legacy_arms(
    home: &Path,
    repo: &Path,
    url: &str,
    base: &str,
) -> Result<()> {
    let key = landing_turn_path(home, url, base)?;
    let markers = match std::fs::read_dir(home.join("bump")) {
        Ok(markers) => Some(markers),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    for marker in markers.into_iter().flatten() {
        let path = marker?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(marker) = crate::bump::read_marker(&path) else {
            continue;
        };
        if landing_turn_path(home, &marker.pr_url, base).ok().as_ref() != Some(&key) {
            continue;
        }
        if !release_arm_present(repo, &marker.pr_url, base).await? {
            continue;
        }
        anyhow::ensure!(
            crate::release_watch::register_actions(home, repo, &marker.pr_url),
            "cannot register replacement release landing watcher"
        );
        let out = gh(
            repo,
            &[
                "pr".into(),
                "merge".into(),
                marker.pr_url.clone(),
                "--disable-auto".into(),
            ],
        )
        .await?;
        anyhow::ensure!(
            !release_arm_present(repo, &marker.pr_url, base).await?,
            "cannot disarm recorded release merge: {}",
            out.combined()
        );
    }
    // Another run owns its own old auto-merge arm. Do not change its state
    // or guess that a stopped worker means its forge reservation is gone.
    for id in crate::run::list_ids_in(&home.join("runs")) {
        let Ok(run) = RunState::load_under(&id, home) else {
            continue;
        };
        let Some(pr) = run.pr.as_ref().filter(|_| run.land_armed_head.is_some()) else {
            continue;
        };
        if landing_turn_path(home, &pr.url, base).ok().as_ref() == Some(&key)
            && release_arm_present(repo, &pr.url, base).await?
        {
            bail!(
                "legacy run {id} has an armed merge for {}; resume that run or confirm disarm before retrying this target",
                pr.url
            );
        }
    }
    Ok(())
}

async fn release_arm_present(repo: &Path, url: &str, base: &str) -> Result<bool> {
    let out = gh(
        repo,
        &[
            "pr".into(),
            "view".into(),
            url.into(),
            "--json".into(),
            "url,state,baseRefName,autoMergeRequest".into(),
        ],
    )
    .await?;
    anyhow::ensure!(out.ok, "cannot reconcile release merge: {}", out.combined());
    let pr: serde_json::Value = serde_json::from_str(&out.stdout)?;
    anyhow::ensure!(
        pr["url"]
            .as_str()
            .is_some_and(|observed| observed.eq_ignore_ascii_case(url)),
        "release merge observation names another PR"
    );
    match pr["state"].as_str() {
        Some("MERGED" | "CLOSED") => Ok(false),
        Some("OPEN") => {
            let target = pr["baseRefName"]
                .as_str()
                .context("missing release target")?;
            Ok(target == base
                && !pr
                    .get("autoMergeRequest")
                    .context("missing release auto-merge observation")?
                    .is_null())
        }
        _ => bail!("unknown release merge lifecycle"),
    }
}

pub(super) async fn landing_turn<F: Forge>(
    state: &mut RunState,
    url: &str,
    forge: &F,
) -> Result<Option<LandingTurn>> {
    let home = crate::run::home();
    let path = landing_turn_path(&home, url, &state.base_branch)?;
    std::fs::create_dir_all(path.parent().context("landing lock directory")?)?;
    let ledger = path.with_extension("json");
    let managed = state
        .origin
        .as_ref()
        .is_some_and(|origin| origin.task.is_some());
    loop {
        if let Some(metadata) = turn_file(&path.with_extension("ledger-lock"))? {
            let mut tickets = read_tickets(&ledger)?;
            tickets.lane = Some((
                url.rsplit_once("/pull/")
                    .context("missing repository")?
                    .0
                    .to_ascii_lowercase(),
                state.base_branch.clone(),
            ));
            if !tickets.tickets.contains_key(&state.id) {
                tickets.next = tickets
                    .next
                    .checked_add(1)
                    .context("landing ticket overflow")?;
                tickets.tickets.insert(state.id.clone(), tickets.next);
                crate::fold_evidence::atomic_write(&ledger, &serde_json::to_vec(&tickets)?)?;
            }
            state.land_turn_waiting = true;
            state.save()?;
            if oldest_eligible(&home, &tickets, &state.id)
                && let Some(turn) = turn_file(&path)?
            {
                let turn =
                    LandingTurn::record(turn, ledger.clone(), &mut tickets, state.id.clone())?;
                state.land_turn_waiting = false;
                state.event(
                    "land",
                    format!(
                        "acquired integration ticket {} on {}",
                        tickets.tickets[&state.id], state.base_branch
                    ),
                );
                state.save()?;
                drop(metadata);
                forge.prepare_turn(state, url, &turn).await?;
                return Ok(Some(turn));
            }
            if managed {
                let blocker = earlier_eligible(
                    &home,
                    &tickets,
                    tickets.tickets[&state.id],
                    Timestamp::now().as_second(),
                )
                .map(|(order, owner)| format!("eligible ticket {order} ({owner})"))
                .or_else(|| {
                    tickets.holder.as_ref().map(|holder| {
                        format!(
                            "holder {} (generation {}, {}s)",
                            holder.owner,
                            holder.generation,
                            Timestamp::now()
                                .as_second()
                                .saturating_sub(holder.since)
                                .max(0)
                        )
                    })
                })
                .unwrap_or_else(|| "another worker holds the turn".into());
                let reason = format!(
                    "waiting for integration ticket {} on {}: {blocker}",
                    tickets.tickets[&state.id], state.base_branch
                );
                state.end_pass_parked(crate::run::ParkCause::Interrupt {
                    reason: reason.clone(),
                });
                state.parked = true;
                state.event("land", reason);
                state.save()?;
                return Ok(None);
            }
            drop(metadata);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Display the durable queue without altering its ordering or reservations.
pub fn show_landing_queue(home: &Path) -> Result<String> {
    let now = Timestamp::now().as_second();
    let entries = match std::fs::read_dir(home.join("landing-turns")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok("No landing lanes.\n".into());
        }
        Err(error) => return Err(error.into()),
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
    paths.sort();
    let mut out = String::new();
    for ledger in paths {
        let tickets = read_tickets(&ledger).with_context(|| {
            format!("landing lane {} held: unreadable ledger", ledger.display())
        })?;
        let label = tickets
            .lane
            .as_ref()
            .map(|(repo, base)| format!("{repo} -> {base}"))
            .unwrap_or_else(|| ledger.display().to_string());
        let path = ledger.with_extension("");
        let busy = path.exists() && turn_file(&path)?.is_none();
        writeln!(out, "{label}")?;
        match (&tickets.holder, busy) {
            (Some(holder), true) => writeln!(
                out,
                "  holder {} ({}s, generation {})",
                holder.owner,
                now.saturating_sub(holder.since).max(0),
                holder.generation
            )?,
            (None, true) => writeln!(out, "  holder unknown (locked)")?,
            (_, false) => writeln!(out, "  holder none")?,
        }
        if let Some(submission) = &tickets.submission {
            writeln!(
                out,
                "  unresolved submission: {} at {}",
                submission.url, submission.head
            )?;
        }
        let mut waiting = tickets
            .tickets
            .iter()
            .map(|(id, order)| (*order, id.as_str(), ineligible_reason(home, id, now)))
            .chain(tickets.auxiliary.iter().map(|(url, ticket)| {
                (
                    ticket.order,
                    url.as_str(),
                    (now >= ticket.eligible_until).then_some("retry window expired"),
                )
            }))
            .collect::<Vec<_>>();
        waiting.sort_by_key(|(order, _, _)| *order);
        for (order, owner, reason) in waiting {
            if busy
                && tickets
                    .holder
                    .as_ref()
                    .is_some_and(|holder| holder.owner.eq_ignore_ascii_case(owner))
            {
                continue;
            }
            writeln!(
                out,
                "  ticket {order}: {owner} — {}",
                reason.unwrap_or("eligible")
            )?;
        }
    }
    if out.is_empty() {
        out.push_str("No landing lanes.\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auxiliary_turn_rejects_retargeted_pr() {
        let home = tempfile::tempdir().unwrap();
        let url = "https://github.com/team/project/pull/1";
        let path = home.path().join("turn");
        let mut tickets = LandingTickets {
            lane: Some(("https://github.com/team/project".into(), "main".into())),
            ..Default::default()
        };
        let turn = LandingTurn::record(
            turn_file(&path).unwrap().unwrap(),
            path.with_extension("json"),
            &mut tickets,
            url.into(),
        )
        .unwrap();
        assert!(
            turn.check_target(url, &serde_json::json!({"url": url, "baseRefName": "main"}))
                .is_ok()
        );
        assert!(
            turn.check_target(
                url,
                &serde_json::json!({"url": url, "baseRefName": "other"})
            )
            .is_err()
        );
    }

    #[test]
    fn integration_turn_corrupt_ledger_blocks_admission() {
        let home = tempfile::tempdir().unwrap();
        let path = landing_turn_path(
            home.path(),
            "https://github.com/team/project/pull/1",
            "main",
        )
        .unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let ledger = path.with_extension("json");
        std::fs::write(&ledger, b"{broken").unwrap();
        assert!(read_tickets(&ledger).is_err());
        assert!(
            show_landing_queue(home.path())
                .unwrap_err()
                .to_string()
                .contains("held: unreadable ledger")
        );
        assert_eq!(std::fs::read(&ledger).unwrap(), b"{broken");
    }
}
