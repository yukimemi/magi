//! Repair run hooks by their exact value, not the effective config or the age of a run.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use jiff::Timestamp;

use crate::{config::Config, git, repo_lock, run};

/// A pre-extension or racing legacy writer could have put this in shared config.
/// Callers already hold execution ownership of this run in this repository.
pub(crate) async fn clear_shared_run_hooks(repo: &Path, hooks_dir: &Path) -> Result<usize> {
    let Some(common) = repo_lock::common_dir(repo).await? else {
        return Ok(0);
    };
    git::repair_legacy_run_hooks(repo, &common.join("config"), hooks_dir).await
}

// Extracting an ID merely avoids opening every run for every config value. The
// entire path must match (in particular, this home), then the run's repository,
// worktree ownership and liveness are checked under its locks before any write.
fn hook_owner(runs: &Path, raw: &str) -> Option<String> {
    let id = raw.rsplit(std::path::is_separator).nth(1)?;
    if !run::is_run_id(id) {
        return None;
    }
    #[cfg(windows)]
    let id = &id.to_ascii_lowercase();
    let hooks = runs.join(id).join("hooks");
    (git::is_run_hooks_path(raw, &hooks)
        || runs
            .canonicalize()
            .is_ok_and(|p| git::is_run_hooks_path(raw, &p.join(id).join("hooks"))))
    .then(|| id.to_string())
}

fn configs(common: &Path) -> Result<Vec<PathBuf>> {
    let mut files = vec![common.join("config"), common.join("config.worktree")];
    let registry = common.join("worktrees");
    if registry.try_exists()? {
        ensure!(
            registry.canonicalize()? == registry,
            "redirected worktree registry"
        );
        for entry in std::fs::read_dir(registry)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() && entry.path().canonicalize()? == entry.path() {
                files.push(entry.path().join("config.worktree"));
            }
        }
    }
    Ok(files)
}

async fn repair_owner(
    home: &Path,
    repo: &Path,
    common: &Path,
    id: &str,
    extension_owner: Option<&Path>,
    now: Timestamp,
    approved: Option<&str>,
) -> Result<usize> {
    let dir = home.join("runs").join(id);
    let record = dir.join("run.json");
    ensure!(
        record.canonicalize()? == home.canonicalize()?.join("runs").join(id).join("run.json"),
        "unknown or redirected run record"
    );
    let _owner = crate::pr_head::owner_lock(home, id)?;
    let state = super::read_state(&home.join("runs"), id)?;
    ensure!(state.schema <= run::SCHEMA, "unknown run schema");
    ensure!(
        !home.join("daemon.json").try_exists()? || crate::daemon::read_status(home).is_some(),
        "unreadable daemon claims"
    );
    if !state.active.is_empty()
        || state.liveness_under(home, crate::daemon::is_working_on(home, id, now))
            != run::Liveness::Dead
    {
        ensure!(approved.is_none(), "run is not proven stopped");
        return Ok(0);
    }
    let _driver = crate::driver::maintenance(home, id)?;
    if !state.repo.join(".git").try_exists()?
        || repo_lock::common_dir(&state.repo).await?.as_deref() != Some(common)
    {
        ensure!(approved.is_none(), "run repository does not match");
        return Ok(0);
    }
    let _coordination = repo_lock::SeatLease::operation_with(
        repo,
        state.config.coordination.as_ref(),
        &repo_lock::WaitPolicy::immediate(),
    )
    .await?;
    let mut removed = 0;
    if state.config.blind.commit_msg_hook {
        let hooks = dir.join("hooks");
        let shared = common.join("config");
        removed += if approved.is_none() {
            git::repair_legacy_run_hooks(repo, &shared, &hooks).await?
        } else {
            git::clear_hooks_in_with_approval(repo, &shared, &hooks, approved).await?
        };
        let root = state.worktree_root();
        for worktree in crate::graph::run_hooks_worktrees(&state) {
            if !worktree.join(".git").try_exists()? {
                continue;
            }
            // Not the primary's config.worktree nor an unrelated checkout that
            // happens to contain the same string. Also reject a replaced tree
            // registered in a different repository.
            let result = async {
                crate::graph::check_candidate_hook_checkout(&root, &worktree, Some(common)).await?;
                let config = git::linked_hooks_config(&worktree).await?;
                if approved.is_none() {
                    git::repair_legacy_run_hooks(repo, &config, &hooks).await
                } else {
                    git::clear_hooks_in_with_approval(repo, &config, &hooks, approved).await
                }
            }
            .await;
            match result {
                Ok(n) => removed += n,
                Err(e) => {
                    if approved.is_some() {
                        return Err(e);
                    }
                    tracing::warn!(%id, path = %worktree.display(), "housekeep: repair candidate hooks: {e:#}")
                }
            }
        }
    }
    if let Some(owner) = extension_owner {
        git::release_worktree_config(repo, owner).await?;
    }
    Ok(removed)
}

async fn repair_repo(home: &Path, repo: &Path, common: &Path, now: Timestamp) -> Result<usize> {
    let runs = home.join("runs");
    let mut owners = BTreeMap::new();
    for file in configs(common)? {
        match git::direct_hooks_values(repo, &file).await {
            Ok(values) => {
                for id in values
                    .split_terminator('\0')
                    .filter_map(|raw| hook_owner(&runs, raw))
                {
                    owners.entry(id).or_insert(None);
                }
            }
            Err(e) => {
                tracing::warn!(config = %file.display(), "housekeep: inspect hook settings: {e:#}")
            }
        }
    }
    // A driver can die after acquiring the extension but before it writes the
    // first hook. Keep the journal's original path as its release key.
    match git::worktree_config_owners(common) {
        Ok(entries) => {
            for owner in entries {
                if let Some(raw) = owner.join("hooks").to_str()
                    && let Some(id) = hook_owner(&runs, raw)
                {
                    owners.insert(id, Some(owner));
                }
            }
        }
        Err(e) => {
            tracing::warn!(repo = %repo.display(), "housekeep: read worktree config owners: {e:#}")
        }
    }
    let mut removed = 0;
    for (id, owner) in owners {
        match repair_owner(home, repo, common, &id, owner.as_deref(), now, None).await {
            Ok(n) => removed += n,
            Err(e) => {
                tracing::warn!(%id, repo = %repo.display(), "housekeep: repair run hooks: {e:#}")
            }
        }
    }
    Ok(removed)
}

pub(super) async fn repair(cfg: &Config, home: &Path, current: &Path, now: Timestamp) -> usize {
    let Ok(home) = std::path::absolute(home) else {
        return 0;
    };
    if !home.join("runs").is_dir() {
        return 0;
    }
    let mut seen = BTreeSet::new();
    let mut removed = 0;
    for repo in crate::repos::known(&home, current, cfg) {
        let result = async {
            if let Some(common) = repo_lock::common_dir(&repo).await?
                && seen.insert(common.clone())
            {
                removed += repair_repo(&home, &repo, &common, now).await?;
            }
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = result {
            tracing::warn!(repo = %repo.display(), "housekeep: inspect repository hooks: {e:#}");
        }
    }
    removed
}

/// One-shot operator authorization for an exact legacy hook value.
/// The same run ownership, liveness and checkout checks as housekeeping apply.
pub async fn repair_legacy_hooks(home: &Path, id: &str, value: &str) -> Result<usize> {
    ensure!(run::is_run_id(id), "an exact run id is required");
    let home = std::path::absolute(home)?;
    let hooks = home.join("runs").join(id).join("hooks");
    ensure!(
        git::is_run_hooks_path(value, &hooks),
        "value does not name this run's hooks"
    );
    let state = super::read_state(&home.join("runs"), id)?;
    ensure!(
        state.config.blind.commit_msg_hook,
        "run did not enable candidate hooks"
    );
    let common = repo_lock::common_dir(&state.repo)
        .await?
        .ok_or_else(|| anyhow::anyhow!("run repository unavailable"))?;
    repair_owner(
        &home,
        &state.repo,
        &common,
        id,
        None,
        Timestamp::now(),
        Some(value),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clean::tests::{due_run_with_winner_worktree, init_repo};
    use crate::run::{RunState, RunStatus};

    async fn add_value(repo: &Path, config: &Path, key: &str, value: &str) {
        git::git(
            repo,
            &[
                "config",
                "--file",
                &git::path_arg(config),
                "--add",
                key,
                value,
            ],
        )
        .await
        .unwrap();
    }

    fn exited(home: &Path, id: &str) {
        let mut state = RunState::load_under(id, home).unwrap();
        state.driver_exited = true;
        state.save_under(home).unwrap();
    }

    #[tokio::test]
    async fn repairs_only_proven_dead_owners_across_repositories_without_auto_fold() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let root = home.join("checkouts");
        let repos = [home.join("current"), root.join("host/org/project")];
        let ids = ["20261101-123456-dead", "20261102-123456-abcd"];
        let runs = home.join("runs");
        let bay = home.join("wt");
        let mut configs = Vec::new();
        let mut cfg = Config::default();
        cfg.disk.auto_fold = false;
        cfg.disk.cache_limit_bytes = 0;
        cfg.repos.roots = vec![root];
        for (repo, id) in repos.iter().zip(ids) {
            std::fs::create_dir_all(repo).unwrap();
            init_repo(repo);
            let (_, checkout) =
                due_run_with_winner_worktree(&runs, &bay, repo, id, RunStatus::Blocked).await;
            exited(&home, id);
            let hooks = runs.join(id).join("hooks");
            std::fs::create_dir_all(&hooks).unwrap();
            #[cfg(windows)]
            let raw = hooks
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .replace('\\', "/")
                .to_ascii_uppercase();
            #[cfg(not(windows))]
            let raw = git::path_arg(&hooks);
            let shared = repo.join(".git/config");
            let linked = git::linked_hooks_config(&checkout).await.unwrap();
            // A mix of direct values, including one from a different home
            // and an embedded newline (not two separate config values).
            let foreign = format!(
                "{}\nunchanged",
                git::path_arg(&home.join("other/runs").join(id).join("hooks"))
            );
            // Only the linked setting has a write receipt; the shared value
            // initially lacks the hook content needed to prove ownership.
            git::enable_worktree_config(repo).await.unwrap();
            git::set_worktree_hooks_path(&checkout, &hooks)
                .await
                .unwrap();
            add_value(repo, &shared, "core.hooksPath", &foreign).await;
            add_value(repo, &shared, "core.hooksPath", &raw).await;
            add_value(repo, &linked, "core.hooksPath", &foreign).await;
            configs.push((shared, linked, foreign, raw));
            if id == ids[1] {
                std::fs::write(hooks.join("commit-msg"), crate::blind::commit_msg_hook(&[]))
                    .unwrap();
            }
        }
        // This run exists and is dead, but the value is in the wrong repo.
        add_value(&repos[0], &configs[0].0, "core.hooksPath", &configs[1].3).await;
        add_value(&repos[0], &configs[0].0, "core.hooksPath", "operator-hooks").await;
        // An operator's included hook must not be edited, even if its value
        // happens to name this exact run.
        let included = repos[0].join("included.config");
        add_value(&repos[0], &included, "core.hooksPath", &configs[0].3).await;
        add_value(
            &repos[0],
            &configs[0].0,
            "include.path",
            &git::path_arg(&included),
        )
        .await;
        let primary = repos[0].join(".git/config.worktree");
        add_value(&repos[0], &primary, "core.hooksPath", &configs[0].3).await;
        // A retained execution lease wins even over the old driver's exit
        // marker. No guessed inactivity while a resume owns this generation.
        let held = crate::driver::maintenance(&home, ids[1]).unwrap();
        let pass = super::super::housekeep(&cfg, &home, &bay, &repos[0], Timestamp::now()).await;
        assert_eq!(pass.stale_hooks_repaired, 1);
        let values = |repo: usize, linked: bool| {
            let file = if linked {
                &configs[repo].1
            } else {
                &configs[repo].0
            };
            git::direct_hooks_values(&repos[repo], file)
        };
        assert_eq!(
            values(0, false).await.unwrap(),
            format!(
                "{}\0{}\0{}\0operator-hooks\0",
                configs[0].2, configs[0].3, configs[1].3
            )
        );
        assert_eq!(
            values(0, true).await.unwrap(),
            format!("{}\0", configs[0].2)
        );
        assert_eq!(
            git::direct_hooks_values(&repos[0], &included)
                .await
                .unwrap(),
            format!("{}\0", configs[0].3)
        );
        assert_eq!(
            git::direct_hooks_values(&repos[0], &primary).await.unwrap(),
            format!("{}\0", configs[0].3)
        );
        assert!(
            values(1, true)
                .await
                .unwrap()
                .contains(&git::path_arg(&runs.join(ids[1]).join("hooks")))
        );
        std::fs::write(
            runs.join(ids[0]).join("hooks/commit-msg"),
            crate::blind::commit_msg_hook(&[]),
        )
        .unwrap();

        // Without a usable process/lease identity, even an old blocked
        // record proves neither ownership is idle nor that its hook is stale.
        let mut unknown = RunState::load_under(ids[1], &home).unwrap();
        unknown.driver_exited = false;
        unknown.driver_claimed = None;
        unknown.driver_pid = None;
        unknown.save_under(&home).unwrap();
        drop(held);
        let pass = super::super::housekeep(&cfg, &home, &bay, &repos[0], Timestamp::now()).await;
        assert_eq!(pass.stale_hooks_repaired, 1);
        assert_eq!(
            values(0, false).await.unwrap(),
            format!("{}\0{}\0operator-hooks\0", configs[0].2, configs[1].3)
        );
        assert_eq!(
            git::direct_hooks_values(&repos[0], &included)
                .await
                .unwrap(),
            format!("{}\0", configs[0].3)
        );
        assert_eq!(
            git::direct_hooks_values(&repos[0], &primary).await.unwrap(),
            format!("{}\0", configs[0].3)
        );
        exited(&home, ids[1]);
        assert_eq!(repair(&cfg, &home, &repos[0], Timestamp::now()).await, 2);
        assert_eq!(
            values(1, false).await.unwrap(),
            format!("{}\0", configs[1].2)
        );
        assert_eq!(repair(&cfg, &home, &repos[0], Timestamp::now()).await, 0);
    }

    #[tokio::test]
    async fn maintenance_removes_provable_own_leftover_and_keeps_user_values() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let repo = home.join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let id = "20261101-123456-dead";
        let runs = home.join("runs");
        let (_, checkout) =
            due_run_with_winner_worktree(&runs, &home.join("wt"), &repo, id, RunStatus::Blocked)
                .await;
        exited(&home, id);
        let hooks = runs.join(id).join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("commit-msg");
        std::fs::write(&hook, crate::blind::commit_msg_hook(&[])).unwrap();
        #[cfg(windows)]
        let raw = hooks
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/")
            .to_ascii_uppercase();
        #[cfg(not(windows))]
        let raw = git::path_arg(&hooks);
        let shared = repo.join(".git/config");
        add_value(&repo, &shared, "core.hooksPath", "operator-hooks").await;
        add_value(&repo, &shared, "core.hooksPath", &raw).await;
        let linked = git::linked_hooks_config(&checkout).await.unwrap();
        add_value(&repo, &linked, "core.hooksPath", "operator-hooks").await;
        add_value(&repo, &linked, "core.hooksPath", &raw).await;
        let cfg = Config::default();
        let original = format!("operator-hooks\0{raw}\0");

        let held = crate::driver::maintenance(&home, id).unwrap();
        assert_eq!(repair(&cfg, &home, &repo, Timestamp::now()).await, 0);
        assert_eq!(
            git::direct_hooks_values(&repo, &shared).await.unwrap(),
            original
        );
        assert_eq!(
            git::direct_hooks_values(&repo, &linked).await.unwrap(),
            original
        );
        drop(held);

        std::fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
        assert_eq!(repair(&cfg, &home, &repo, Timestamp::now()).await, 0);
        assert_eq!(
            git::direct_hooks_values(&repo, &shared).await.unwrap(),
            original
        );
        assert_eq!(
            git::direct_hooks_values(&repo, &linked).await.unwrap(),
            original
        );
        std::fs::write(&hook, crate::blind::commit_msg_hook(&[])).unwrap();

        assert_eq!(repair(&cfg, &home, &repo, Timestamp::now()).await, 2);
        assert_eq!(
            git::direct_hooks_values(&repo, &shared).await.unwrap(),
            "operator-hooks\0"
        );
        assert_eq!(
            git::direct_hooks_values(&repo, &linked).await.unwrap(),
            "operator-hooks\0"
        );
        assert_eq!(repair(&cfg, &home, &repo, Timestamp::now()).await, 0);
        assert_eq!(
            git::direct_hooks_values(&repo, &shared).await.unwrap(),
            "operator-hooks\0"
        );
    }

    #[tokio::test]
    async fn approved_legacy_hooks_are_removed_before_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let repo = home.join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let id = "20261101-123456-dead";
        let runs = home.join("runs");
        let (_, checkout) =
            due_run_with_winner_worktree(&runs, &home.join("wt"), &repo, id, RunStatus::Blocked)
                .await;
        exited(&home, id);
        let hooks = runs.join(id).join("hooks");
        git::enable_worktree_config(&repo).await.unwrap();
        #[cfg(windows)]
        let raw = hooks.to_str().unwrap().replace('\\', "/");
        #[cfg(not(windows))]
        let raw = git::path_arg(&hooks);
        let shared = repo.join(".git/config");
        let linked = git::linked_hooks_config(&checkout).await.unwrap();
        add_value(&repo, &shared, "core.hooksPath", "operator-hooks").await;
        for file in [&shared, &linked] {
            add_value(&repo, file, "core.hooksPath", &raw).await;
        }
        let held = crate::driver::maintenance(&home, id).unwrap();
        assert!(repair_legacy_hooks(&home, id, &raw).await.is_err());
        drop(held);
        assert!(
            repair_legacy_hooks(&home, id, "operator-hooks")
                .await
                .is_err()
        );
        assert_eq!(repair_legacy_hooks(&home, id, &raw).await.unwrap(), 2);
        assert_eq!(
            git::direct_hooks_values(&repo, &shared).await.unwrap(),
            "operator-hooks\0"
        );
        assert!(
            git::direct_hooks_values(&repo, &linked)
                .await
                .unwrap()
                .is_empty()
        );
        git::set_worktree_hooks_path(&checkout, &hooks)
            .await
            .unwrap();
        assert_eq!(
            git::direct_hooks_values(&repo, &linked).await.unwrap(),
            format!("{}\0", git::path_arg(&hooks))
        );
    }

    #[tokio::test]
    async fn interrupted_acquire_is_released_even_if_no_hook_was_installed() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let repo = home.join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let cfg = Config::default();
        let mut state = RunState::new(
            repo.clone(),
            "main".into(),
            String::new(),
            String::new(),
            cfg.clone(),
        );
        state.driver_exited = true;
        state.save_under(&home).unwrap();
        let owner = home.join("runs").join(&state.id);
        git::acquire_worktree_config(&repo, &owner).await.unwrap();
        let common = repo.join(".git");
        std::fs::write(home.join("daemon.json"), b"{").unwrap();
        repair(&cfg, &home, &repo, Timestamp::now()).await;
        assert_eq!(git::worktree_config_owners(&common).unwrap(), [owner]);
        std::fs::remove_file(home.join("daemon.json")).unwrap();
        repair(&cfg, &home, &repo, Timestamp::now()).await;
        assert!(git::worktree_config_owners(&common).unwrap().is_empty());
        assert_eq!(
            git::git_raw(
                &repo,
                &["config", "--local", "--get", "extensions.worktreeConfig"]
            )
            .await
            .unwrap()
            .code,
            Some(1)
        );
    }

    #[test]
    fn inventory_includes_queue_and_scan_repos_without_a_run_and_deduplicates_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let roots = home.join("roots");
        let scan = roots.join("host/org/project");
        let queue = home.join("queue-only");
        let run = home.join("run-only");
        let current = home.join("current");
        for path in [&scan, &queue, &run, &current] {
            std::fs::create_dir_all(path.join(".git")).unwrap();
        }
        let store = crate::queue::Queue::at(home.join("queue"));
        for repo in [&queue, &scan] {
            let mut task = crate::queue::Task::new(
                "task".into(),
                "test".into(),
                repo.clone(),
                crate::queue::Source::Human,
            );
            store.put(&mut task).unwrap();
        }
        let record = home.join("runs/20261101-123456-dead");
        std::fs::create_dir_all(&record).unwrap();
        std::fs::write(
            record.join("run.json"),
            serde_json::json!({"repo": run}).to_string(),
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.repos.roots = vec![roots];
        let mut paths = crate::repos::known(&home, &current, &cfg);
        paths.sort();
        let mut expected = vec![scan, queue, run, current];
        expected.sort();
        assert_eq!(paths, expected);
    }
}
