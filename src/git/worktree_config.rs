use super::{config_bool, git, git_raw, lock_worktree_config, path_arg};
use anyhow::{Result, ensure};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Default, serde::Deserialize, serde::Serialize)]
struct Owners {
    runs: BTreeSet<PathBuf>,
    added_true: bool,
}

const JOURNAL: &str = "magi-worktree-config.json";

impl Owners {
    fn load(common: &Path) -> Result<Self> {
        match std::fs::read(common.join(JOURNAL)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, common: &Path) -> Result<()> {
        crate::fold_evidence::atomic_write(&common.join(JOURNAL), &serde_json::to_vec(self)?)
    }
}

pub(crate) fn worktree_config_owners(common: &Path) -> Result<Vec<PathBuf>> {
    Ok(Owners::load(common)?.runs.into_iter().collect())
}

/// Journal the run before enabling the extension. The common-dir lock also
/// serializes this transaction with other processes and Git format upgrades.
pub async fn acquire_worktree_config(repo: &Path, owner: &Path) -> Result<()> {
    let (_lock, common) = lock_worktree_config(repo).await?;
    let mut owners = Owners::load(&common)?;
    let enable = !config_bool(repo, true, "extensions.worktreeConfig").await?;
    owners.added_true |= enable;
    if owners.runs.insert(std::path::absolute(owner)?) || enable {
        owners.save(&common)?;
    }
    if enable {
        // Append rather than replacing an operator's explicit false.
        git(
            repo,
            &[
                "config",
                "--local",
                "--add",
                "extensions.worktreeConfig",
                "true",
            ],
        )
        .await?;
    }
    Ok(())
}

async fn configured(repo: &Path, config: &Path) -> Result<bool> {
    if !config.try_exists()? {
        return Ok(false);
    }
    Ok(!git(
        repo,
        &["config", "--file", &path_arg(config), "-z", "--list"],
    )
    .await?
    .is_empty())
}

async fn has_worktree_settings(repo: &Path, common: &Path) -> Result<bool> {
    if configured(repo, &common.join("config.worktree")).await? {
        return Ok(true);
    }
    match std::fs::read_dir(common.join("worktrees")) {
        Ok(dirs) => {
            for dir in dirs {
                if configured(repo, &dir?.path().join("config.worktree")).await? {
                    return Ok(true);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(false)
}

/// A retained checkout with settings of its own still needs the extension.
/// Keep the last owner on disk so maintenance can retry after it disappears.
pub async fn release_worktree_config(repo: &Path, owner: &Path) -> Result<()> {
    let (_lock, common) = lock_worktree_config(repo).await?;
    let mut owners = Owners::load(&common)?;
    if !owners.runs.remove(&std::path::absolute(owner)?) {
        return Ok(());
    }
    if !owners.runs.is_empty() {
        return owners.save(&common);
    }
    if owners.added_true {
        if has_worktree_settings(repo, &common).await? {
            return Ok(());
        }
        let out = git_raw(
            repo,
            &[
                "config",
                "--local",
                "--fixed-value",
                "--unset",
                "extensions.worktreeConfig",
                "true",
            ],
        )
        .await?;
        ensure!(
            out.ok() || out.code == Some(5),
            "restore worktreeConfig: {}",
            out.stderr
        );
    }
    std::fs::remove_file(common.join(JOURNAL))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worktree_config_restores_explicit_false_only_after_other_settings_go_away() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        git(repo, &["init", "-q"]).await.unwrap();
        git(repo, &["config", "extensions.worktreeConfig", "false"])
            .await
            .unwrap();
        acquire_worktree_config(repo, repo).await.unwrap();
        git(
            repo,
            &["config", "--worktree", "core.excludesFile", "custom.ignore"],
        )
        .await
        .unwrap();
        release_worktree_config(repo, repo).await.unwrap();
        assert_eq!(
            git(repo, &["config", "core.excludesFile"]).await.unwrap(),
            "custom.ignore"
        );
        git(
            repo,
            &["config", "--worktree", "--unset", "core.excludesFile"],
        )
        .await
        .unwrap();
        release_worktree_config(repo, repo).await.unwrap();
        assert_eq!(
            git(repo, &["config", "--get-all", "extensions.worktreeConfig"])
                .await
                .unwrap(),
            "false"
        );
    }
}
