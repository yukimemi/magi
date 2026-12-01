//! Git plumbing.
//!
//! magi drives the `git` CLI rather than linking a library: every operation it
//! needs is a one-liner, and shelling out keeps the behaviour identical to what
//! the operator sees when they inspect a run by hand.
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::proc::Quiet as _;
use anyhow::{Context as _, Result, bail, ensure};
use tokio::process::Command;

/// Output of a completed `git` invocation.
#[derive(Debug)]
pub struct GitOut {
    /// Exit status code, if the process was not killed by a signal.
    pub code: Option<i32>,
    /// Captured stdout, trailing newline trimmed.
    pub stdout: String,
    /// Captured stderr, trailing newline trimmed.
    pub stderr: String,
}

impl GitOut {
    /// Did the command succeed?
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// Run `git` in `cwd` with `args`, returning the captured output regardless of
/// exit status.
pub async fn git_raw(cwd: &Path, args: &[&str]) -> Result<GitOut> {
    git_raw_command(cwd, args, false).await
}

pub(crate) async fn git_raw_command(
    cwd: &Path,
    args: &[&str],
    kill_on_drop: bool,
) -> Result<GitOut> {
    if args.starts_with(&["worktree", "add"]) {
        return worktree_add_raw(cwd, args, kill_on_drop).await;
    }
    let _config_lock = if args == ["config", "extensions.worktreeConfig", "true"]
        || args == ["config", "--unset", "extensions.worktreeConfig"]
    {
        Some(lock_worktree_config(cwd).await?)
    } else {
        None
    };
    git_raw_unlocked(cwd, args, kill_on_drop).await
}

async fn config_bool(repo: &Path, local: bool, key: &str) -> Result<bool> {
    let scope = if local { "--local" } else { "--includes" };
    let out = git_raw_unlocked(repo, &["config", scope, "--bool", "--get", key], false).await?;
    match (out.code, out.stdout.as_str()) {
        (Some(0), "true") => Ok(true),
        (Some(0), "false") => Ok(false),
        (Some(1), "") if out.stderr.is_empty() => Ok(false),
        _ => bail!("read Git config {key}: {}", out.stderr),
    }
}

async fn worktree_add_raw(cwd: &Path, args: &[&str], kill_on_drop: bool) -> Result<GitOut> {
    let lock = lock_worktree_config(cwd).await?;
    let relative = match args
        .iter()
        .rev()
        .find(|arg| matches!(**arg, "--relative-paths" | "--no-relative-paths"))
    {
        Some(arg) => *arg == "--relative-paths",
        None => config_bool(cwd, false, "worktree.useRelativePaths").await?,
    };
    if relative && !config_bool(cwd, true, "extensions.relativeWorktrees").await? {
        // Older Git ignores worktree.useRelativePaths. Only a Git that
        // implements relative worktrees can migrate the common config.
        let help = git_raw_unlocked(cwd, &["worktree", "add", "-h"], false).await?;
        if help.stdout.contains("relative-paths") || help.stderr.contains("relative-paths") {
            // Git upgrades the repository format and sets the extension
            // before writing the linking files, checking out any files, or
            // running hooks. Once that monotonic extension is visible,
            // subsequent adds won't write shared config. Let Git perform
            // its own migration (including repository-format validation).
            let add = git_raw_unlocked(cwd, args, kill_on_drop);
            tokio::pin!(add);
            loop {
                tokio::select! {
                    result = &mut add => return result,
                    migrated = async {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        config_bool(cwd, true, "extensions.relativeWorktrees").await
                    } => {
                        if matches!(migrated, Ok(true)) {
                            drop(lock);
                            return add.await;
                        }
                    }
                }
            }
        }
    }
    drop(lock);
    git_raw_unlocked(cwd, args, kill_on_drop).await
}

async fn lock_worktree_config(repo: &Path) -> Result<(std::fs::File, PathBuf)> {
    let common = git_raw_unlocked(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        false,
    )
    .await?;
    ensure!(
        common.ok(),
        "resolve shared Git directory: {}",
        common.stderr
    );
    let common = std::fs::canonicalize(&common.stdout)?;
    let path = common.join("magi-worktree-config.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match crate::pr_head::try_lock_file(&file) {
            Ok(()) => return Ok((file, common)),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock || e.raw_os_error() == Some(33) =>
            {
                ensure!(
                    tokio::time::Instant::now() < deadline,
                    "waiting for shared Git config lock: {}",
                    path.display()
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e).context("acquire shared Git config lock"),
        }
    }
}

async fn git_raw_unlocked(cwd: &Path, args: &[&str], kill_on_drop: bool) -> Result<GitOut> {
    #[cfg(test)]
    crate::web::request_cost::git();
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .quiet()
        // A hook that opens an editor or a credential prompt would hang a
        // headless run forever.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .stdin(Stdio::null())
        .kill_on_drop(kill_on_drop)
        .output()
        .await
        .with_context(|| format!("spawn git {}", args.join(" ")))?;
    Ok(GitOut {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).trim_end().to_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_owned(),
    })
}

/// Native filesystem paths stay canonical internally; Git for Windows needs
/// conventional drive/UNC spelling for path arguments instead of `\\?\`.
pub(crate) fn path_arg(path: &Path) -> String {
    #[cfg(windows)]
    let unicode = path.to_str().is_some();
    let path = path.to_string_lossy();
    #[cfg(windows)]
    {
        if unicode {
            windows_cli_path(&path)
        } else {
            path.into_owned()
        }
    }
    #[cfg(not(windows))]
    {
        path.into_owned()
    }
}

#[cfg(any(windows, test))]
fn windows_cli_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    if path.starts_with("//?/")
        && path[4..].split('/').any(|part| {
            let name = part.split('.').next().unwrap_or("").to_ascii_uppercase();
            part.ends_with(['.', ' '])
                || matches!(
                    name.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                || (name.len() == 4
                    && (name.starts_with("COM") || name.starts_with("LPT"))
                    && matches!(name.as_bytes()[3], b'1'..=b'9'))
        })
    {
        // These names need the native namespace; stripping it can select a
        // different file. Leave them unsupported by Git rather than alias them.
        return path;
    }
    if let Some(unc) = path.strip_prefix("//?/UNC/") {
        return format!("//{unc}");
    }
    if let Some(drive) = path.strip_prefix("//?/")
        && drive.as_bytes().get(1) == Some(&b':')
        && drive.as_bytes().get(2) == Some(&b'/')
        && drive.as_bytes()[0].is_ascii_alphabetic()
    {
        return drive.to_owned();
    }
    path
}

/// Accept Git's platform spelling only when it names a canonical filesystem
/// path. Symlink aliases and redirects still fail this comparison.
pub(crate) fn canonical_output_path(value: &str) -> Result<PathBuf> {
    let path = PathBuf::from(value);
    let canonical = path.canonicalize()?;
    #[cfg(windows)]
    let same_path = windows_cli_path(path.to_str().context("non UTF-8 Git path")?)
        == windows_cli_path(canonical.to_str().context("non UTF-8 canonical Git path")?);
    #[cfg(not(windows))]
    let same_path = path == canonical;
    ensure!(same_path, "noncanonical Git path: {}", path.display());
    Ok(canonical)
}

/// Fetch `origin`'s branches into `refs/remotes/origin/*` in `cwd`, bounded by
/// `timeout`.
///
/// The destination is fixed on the command line and the remote is addressed by
/// its URL rather than its name. A plain `git fetch origin` follows the
/// configured `remote.origin.fetch`, which can map onto local branches
/// (`+refs/heads/main:refs/heads/main`) or a single branch, and even a fetch
/// with an explicit refspec updates remote-tracking refs from that config
/// when the remote is named. By URL, nothing but the refspec given here is
/// written: no local branch, HEAD, index or working tree. A child still
/// running at the deadline is killed on drop.
pub async fn fetch_origin(cwd: &Path, timeout: std::time::Duration) -> Result<()> {
    let url = git(cwd, &["remote", "get-url", "origin"]).await?;
    #[cfg(test)]
    crate::web::request_cost::git();
    let fut = Command::new("git")
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--",
            url.as_str(),
            "+refs/heads/*:refs/remotes/origin/*",
        ])
        .current_dir(cwd)
        .quiet()
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| anyhow::anyhow!("git fetch timed out after {}s", timeout.as_secs()))?
        .context("spawn git fetch")?;
    if !out.status.success() {
        bail!(
            "git fetch failed ({}): {}",
            crate::notices::exit_status(out.status.code()),
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    Ok(())
}

/// Run `git`, failing on a non-zero exit status.
pub async fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = git_raw(cwd, args).await?;
    if !out.ok() {
        bail!(
            "git {} failed in {} ({}): {}",
            args.join(" "),
            cwd.display(),
            crate::notices::exit_status(out.code),
            if out.stderr.is_empty() {
                out.stdout.as_str()
            } else {
                out.stderr.as_str()
            }
        );
    }
    Ok(out.stdout)
}

/// Absolute path to the top level of the working tree containing `path`.
pub async fn toplevel(path: &Path) -> Result<PathBuf> {
    let out = Command::from(toplevel_command(path))
        .kill_on_drop(true)
        .output()
        .await;
    toplevel_output(path, out)
}

/// Canonical checkout root for synchronous record validation.
pub(crate) fn toplevel_blocking(path: &Path) -> Result<PathBuf> {
    toplevel_output(path, toplevel_command(path).output())?
        .canonicalize()
        .with_context(|| format!("canonicalize Git checkout root of {}", path.display()))
}

fn toplevel_command(path: &Path) -> std::process::Command {
    #[cfg(test)]
    crate::web::request_cost::git();
    let mut command = std::process::Command::new("git");
    command
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(path)
        .quiet()
        .stdin(Stdio::null());
    // Checkout identity comes from cwd, never the invoking Git process.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_PREFIX",
    ] {
        command.env_remove(key);
    }
    command
}

fn toplevel_output(path: &Path, out: std::io::Result<std::process::Output>) -> Result<PathBuf> {
    let out = out.with_context(|| format!("read Git checkout root of {}", path.display()))?;
    ensure!(
        out.status.success(),
        "cannot read Git checkout root of {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr).trim_end()
    );
    Ok(PathBuf::from(
        std::str::from_utf8(&out.stdout)?.trim_end_matches(['\r', '\n']),
    ))
}

/// Compare checkout roots, not common Git dirs. Paths already equal (including
/// canonical aliases) need no Git lookup, preserving non-Git conversation scopes.
pub(crate) fn same_checkout(left: &Path, right: &Path) -> Result<bool> {
    if left == right {
        return Ok(true);
    }
    let canonical = |path: &Path| {
        path.canonicalize()
            .with_context(|| format!("resolve repository {}", path.display()))
    };
    let left = canonical(left)?;
    let right = canonical(right)?;
    Ok(left == right || toplevel_blocking(&left)? == toplevel_blocking(&right)?)
}

/// Resolve a revision to a full object id.
pub async fn rev_parse(repo: &Path, rev: &str) -> Result<String> {
    git(repo, &["rev-parse", rev]).await
}

/// Currently checked-out branch, or `None` when detached.
pub async fn current_branch(repo: &Path) -> Result<Option<String>> {
    let out = git_raw(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await?;
    Ok(if out.ok() && !out.stdout.is_empty() {
        Some(out.stdout)
    } else {
        None
    })
}

/// The branch a `refs/remotes/<remote>/HEAD` symref names, e.g.
/// `refs/remotes/origin/main` -> `main`. Pure, and shared with
/// `Config::discover` so the branch magi reads its config from and the branch
/// a run starts from can never come from two different readings.
pub fn remote_head_branch(remote: &str, symref: &str) -> Option<String> {
    symref
        .trim()
        .strip_prefix(&format!("refs/remotes/{remote}/"))
        .filter(|b| !b.is_empty() && *b != "HEAD")
        .map(str::to_owned)
}

/// Record `refs/remotes/<remote>/HEAD` -> `<remote>/<base>` when it is absent,
/// so a later read of the remote's default (`Config::discover`) agrees with
/// the branch just resolved even when git did not create the symref on fetch
/// (`followRemoteHEAD=never`, old git). Moves only `refs/remotes`; an existing
/// symref is left alone. Best effort.
pub async fn ensure_remote_head(repo: &Path, remote: &str, base: &str) {
    let head = format!("refs/remotes/{remote}/HEAD");
    if git_raw(repo, &["symbolic-ref", "--quiet", &head])
        .await
        .is_ok_and(|o| o.ok())
    {
        return;
    }
    let target = format!("refs/remotes/{remote}/{base}");
    let _ = git_raw(repo, &["symbolic-ref", &head, &target]).await;
}

/// The branch in `git ls-remote --symref <remote> HEAD` output
/// (`ref: refs/heads/main\tHEAD`).
fn symref_branch(out: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.strip_prefix("ref: refs/heads/"))
        .and_then(|l| l.split_whitespace().next())
        .map(str::to_owned)
}

/// Which branch of `remote` is the base: `explicit` (`[merge] base`) wins,
/// else the remote's default branch as recorded in `refs/remotes/<remote>/HEAD`.
/// When that ref is missing (a checkout that was never cloned from it), ask the
/// remote once with `git remote set-head <remote> -a`, which moves only
/// `refs/remotes`. Never the checked-out branch: a detached or stale primary
/// checkout must not decide what a run branches off.
pub async fn merge_base_branch(
    repo: &Path,
    remote: &str,
    explicit: Option<&str>,
) -> Result<String> {
    if let Some(b) = explicit.map(str::trim).filter(|b| !b.is_empty()) {
        return Ok(b.to_owned());
    }
    let head = format!("refs/remotes/{remote}/HEAD");
    let read = || async {
        let out = git_raw(repo, &["symbolic-ref", "--quiet", &head])
            .await
            .ok()?;
        if out.ok() {
            remote_head_branch(remote, &out.stdout)
        } else {
            None
        }
    };
    if let Some(b) = read().await {
        return Ok(b);
    }
    let set = git_raw(repo, &["remote", "set-head", remote, "-a"]).await;
    if let Some(b) = read().await {
        return Ok(b);
    }
    // `set-head -a` insists the tracking ref already exists, which it does not
    // for a remote that was never fetched (or a single-branch clone of another
    // branch). Ask the remote for its HEAD symref instead: that only names the
    // branch, and the fetch that follows (`resolve_base`) creates the ref.
    if let Ok(o) = git_raw(repo, &["ls-remote", "--symref", remote, "HEAD"]).await
        && o.ok()
        && let Some(b) = symref_branch(&o.stdout)
    {
        return Ok(b);
    }
    let why = match set {
        Ok(o) if !o.ok() => o.stderr.lines().next().unwrap_or("").trim().to_owned(),
        Ok(_) => "the remote reported no default branch".to_owned(),
        Err(e) => e.to_string(),
    };
    bail!(
        "cannot tell which branch of `{remote}` is the base ({why}): set [merge] base \
         (and remote) in magi.toml, or run `git remote set-head {remote} -a`. magi does \
         not fall back to the checked-out branch, which may be detached or stale"
    )
}

/// Is the working tree free of tracked modifications and untracked files?
pub async fn is_clean(repo: &Path) -> Result<bool> {
    Ok(git(repo, &["status", "--porcelain"]).await?.is_empty())
}

/// `git status --porcelain`, for reporting what is dirty.
pub async fn status_porcelain(repo: &Path) -> Result<String> {
    git(repo, &["status", "--porcelain"]).await
}

/// Create a worktree at `path` with a fresh branch `branch` starting at `base`.
pub async fn worktree_add_branch(repo: &Path, path: &Path, branch: &str, base: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let path_s = path_arg(path);
    git(repo, &["worktree", "add", "-b", branch, &path_s, base])
        .await
        .map(|_| ())
}

/// Check out an existing branch, optionally retaining the caller's force policy.
pub(crate) async fn worktree_add_existing(
    repo: &Path,
    path: &Path,
    branch: &str,
    force: bool,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let path_s = path_arg(path);
    if force {
        git(repo, &["worktree", "add", "--force", &path_s, branch]).await
    } else {
        git(repo, &["worktree", "add", &path_s, branch]).await
    }
    .map(|_| ())
}

/// Create a worktree at `path` with a detached HEAD at `rev`.
pub async fn worktree_add_detached(repo: &Path, path: &Path, rev: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let path_s = path_arg(path);
    git(repo, &["worktree", "add", "--detach", &path_s, rev])
        .await
        .map(|_| ())
}

/// Move an existing detached worktree to `rev`, discarding local state.
pub async fn reset_detached(worktree: &Path, rev: &str) -> Result<()> {
    reset_detached_keep_ignored(worktree, rev).await?;
    clean_all(worktree).await
}

/// [`reset_detached`] without its final `clean -fdx`, so a caller can run
/// project cleanup between the reset and the clean.
pub async fn reset_detached_keep_ignored(worktree: &Path, rev: &str) -> Result<()> {
    git(worktree, &["checkout", "--detach", rev]).await?;
    git(worktree, &["reset", "--hard", rev]).await.map(|_| ())
}

/// Where `branch` is checked out, if some worktree holds it.
///
/// Read from `git worktree list --porcelain` rather than out of an error
/// message, which varies with git's version and locale.
pub async fn worktree_holding(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let listing = git(repo, &["worktree", "list", "--porcelain"]).await?;
    Ok(parse_worktree_holder(&listing, branch))
}

fn parse_worktree_holder(listing: &str, branch: &str) -> Option<PathBuf> {
    let want = format!("refs/heads/{branch}");
    let mut path: Option<PathBuf> = None;
    for line in listing.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(p));
        } else if line.strip_prefix("branch ") == Some(want.as_str()) {
            return path;
        }
    }
    None
}

/// Force removal of a disposable worktree, including build output or conflicts.
/// Candidate work must use [`worktree_remove_clean`] instead.
/// Returns `Ok(false)` on refusal; callers must retain their ownership record.
pub async fn worktree_remove(repo: &Path, path: &Path) -> Result<bool> {
    let path_s = path_arg(path);
    let out = git_raw(repo, &["worktree", "remove", "--force", &path_s]).await?;
    if out.ok() {
        return Ok(true);
    }
    // Do not prune metadata for an existing tree after any refusal.
    if !path.exists() {
        git_raw(repo, &["worktree", "prune"]).await?;
    }
    Ok(false)
}

/// Remove a worktree only if git finds it clean: no `--force`, so a change
/// made after the caller last looked is refused rather than thrown away.
/// Ignored files (`target/`) do not count as changes and go with it.
pub async fn worktree_remove_clean(repo: &Path, path: &Path) -> Result<bool> {
    let path_s = path_arg(path);
    Ok(git_raw(repo, &["worktree", "remove", &path_s]).await?.ok())
}

/// Unregister a linked worktree whose directory is about to be deleted by
/// hand, so the path can be `worktree add`-ed again.
///
/// A linked worktree's `.git` is a file whose `gitdir:` line names the
/// bookkeeping entry inside its repository's admin directory; pruning from
/// there removes the registration without touching the directory. No-op when
/// `dir` is not a registered worktree (`.git` missing or not a `gitdir:`
/// link): nothing was registered, nothing survives removal.
pub async fn remove_worktree_from_linked(dir: &Path) {
    let Ok(link) = std::fs::read_to_string(dir.join(".git")) else {
        return;
    };
    let Some(admin) = link.strip_prefix("gitdir:").map(str::trim) else {
        return;
    };
    // `<repo>/.git/worktrees/<name>`, so the repository's git dir is two
    // levels up from here.
    let admin = Path::new(admin);
    let Some(common) = admin.parent().and_then(Path::parent) else {
        return;
    };
    let common_s = common.to_string_lossy();
    let _ = git_raw(dir, &["--git-dir", &common_s, "worktree", "prune"]).await;
}

/// Drop registrations for worktrees whose directory is already gone.
///
/// `git worktree remove` already does this for the path it just removed, but
/// a directory deleted by hand - [`crate::clean::fold_orphaned_worktrees`], or
/// an operator's own `rm -rf` - leaves the registration behind, and a
/// registered path refuses a fresh `worktree add` until something prunes it.
/// The operator's own machine had 31 such registrations sitting in one
/// repository, all of them for directories that no longer existed.
pub async fn worktree_prune(repo: &Path) -> Result<()> {
    git(repo, &["worktree", "prune"]).await.map(|_| ())
}

/// Delete a branch, ignoring "not found".
pub async fn branch_delete(repo: &Path, branch: &str) -> Result<bool> {
    Ok(git_raw(repo, &["branch", "-D", branch]).await?.ok())
}

/// Does `branch` exist?
pub async fn branch_exists(repo: &Path, branch: &str) -> Result<bool> {
    let refname = format!("refs/heads/{branch}");
    Ok(
        git_raw(repo, &["show-ref", "--verify", "--quiet", &refname])
            .await?
            .ok(),
    )
}

/// Does `remote` have `branch`? `Err` when that cannot be told (unreachable
/// remote), which callers must not read as "no".
pub async fn remote_has_branch(repo: &Path, remote: &str, branch: &str) -> Result<bool> {
    let refname = format!("refs/heads/{branch}");
    let out = git_raw(repo, &["ls-remote", "--exit-code", remote, &refname]).await?;
    match out.code {
        Some(0) => Ok(true),
        Some(2) => Ok(false),
        code => bail!(
            "git ls-remote {remote} failed ({}): {}",
            crate::notices::exit_status(code),
            out.stderr
        ),
    }
}

/// Patch of `head` against the merge base with `base`.
pub async fn diff(worktree: &Path, base: &str, head: &str) -> Result<String> {
    let range = format!("{base}...{head}");
    git(
        worktree,
        &["diff", "--no-color", "--no-ext-diff", "-M", &range],
    )
    .await
}

/// `--stat` summary of `base...head`.
pub async fn diff_stat(worktree: &Path, base: &str, head: &str) -> Result<String> {
    let range = format!("{base}...{head}");
    git(worktree, &["diff", "--no-color", "--stat", &range]).await
}

/// Total changed lines (added + removed) between two revisions, from
/// `--numstat`. `None` when git could not say, or a binary file changed
/// (numstat prints `-` for it). This measurement does not determine acceptance.
pub async fn changed_lines(worktree: &Path, base: &str, head: &str) -> Option<usize> {
    let out = git_raw(worktree, &["diff", "--numstat", base, head])
        .await
        .ok()?;
    if !out.ok() {
        return None;
    }
    let mut total = 0usize;
    for line in out.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let mut cols = line.split('\t');
        let added: usize = cols.next()?.parse().ok()?;
        let removed: usize = cols.next()?.parse().ok()?;
        total = total.saturating_add(added).saturating_add(removed);
    }
    Some(total)
}

/// Put the worktree back on `rev`: tracked files reset, untracked files
/// removed. Ignored paths (a `[worktree] setup`'s products are hidden through
/// the per-worktree excludes) are left alone.
pub async fn restore_to(worktree: &Path, rev: &str) -> Result<()> {
    git(worktree, &["reset", "--hard", "-q", rev]).await?;
    // `-ff`: a single `-f` skips untracked nested git repositories, which is
    // what a submodule or clone added by a rejected change leaves behind.
    git(worktree, &["clean", "-ffdq"]).await?;
    // The parent's reset leaves an initialised submodule's own tree alone
    // (`submodule.recurse` defaults to false): put each back on the commit the
    // parent records (`--checkout` overrides a configured
    // `submodule.<name>.update` such as `none`), and drop what is untracked inside. No-ops without
    // submodules; an error is an unconfirmed restore.
    git(
        worktree,
        &[
            "submodule",
            "--quiet",
            "update",
            "--recursive",
            "--force",
            "--checkout",
        ],
    )
    .await?;
    git(
        worktree,
        &[
            "submodule",
            "--quiet",
            "foreach",
            "--recursive",
            "git clean -ffdq",
        ],
    )
    .await?;
    Ok(())
}

/// Number of files touched by `base...head`.
pub async fn changed_files(worktree: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let range = format!("{base}...{head}");
    let out = git(worktree, &["diff", "--name-only", &range]).await?;
    Ok(out.lines().map(str::to_owned).collect())
}

/// Subject and body of every commit in `base..head`, oldest first. Fields are
/// split on control characters git never prints in a message, so an empty
/// subject or a body full of separators cannot shift a record.
pub async fn commit_log(worktree: &Path, base: &str, head: &str) -> Result<Vec<(String, String)>> {
    let range = format!("{base}..{head}");
    let out = git(
        worktree,
        &[
            "log",
            "--reverse",
            "--no-color",
            "--format=%s%x1f%b%x00",
            &range,
        ],
    )
    .await?;
    Ok(out
        .split('\0')
        .filter_map(|rec| {
            let rec = rec.trim_start_matches('\n');
            if rec.trim().is_empty() {
                return None;
            }
            let (subject, body) = rec.split_once('\x1f').unwrap_or((rec, ""));
            Some((subject.trim().to_owned(), body.trim().to_owned()))
        })
        .collect())
}

/// One-line log of `base..head`, oldest first.
pub async fn log_oneline(worktree: &Path, base: &str, head: &str) -> Result<String> {
    let range = format!("{base}..{head}");
    git(
        worktree,
        &["log", "--reverse", "--format=%s%n%b%n--", &range],
    )
    .await
}

/// Subjects of the commits in `base..head`, oldest first. NUL-terminated so an
/// empty subject keeps its place instead of shifting the later ones forward.
pub async fn subjects(worktree: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let range = format!("{base}..{head}");
    let out = git(worktree, &["log", "--reverse", "--format=%s%x00", &range]).await?;
    let mut parts: Vec<String> = out.split('\0').map(|s| s.trim().to_owned()).collect();
    // Whatever follows the last terminator is just the trailing newline.
    parts.pop();
    Ok(parts)
}

/// How many commits `head` is ahead of `base`.
pub async fn commits_ahead(worktree: &Path, base: &str, head: &str) -> Result<usize> {
    let range = format!("{base}..{head}");
    let out = git(worktree, &["rev-list", "--count", &range]).await?;
    Ok(out.trim().parse().unwrap_or(0))
}

/// Neutral git author/committer name used for magi-owned mechanical and rescue commits.
pub const NEUTRAL_IDENTITY_NAME: &str = "magi candidate";

/// Neutral git author/committer email used for magi-owned mechanical and rescue commits.
pub const NEUTRAL_IDENTITY_EMAIL: &str = "magi@localhost";

/// Commit header and message metadata read directly from a git commit object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitProvenance {
    /// Full 40-hex commit SHA (`%H`).
    pub commit: String,
    /// Parent commit SHAs in order (`%P`).
    pub parents: Vec<String>,
    /// Raw author name (`%an`, ignoring `.mailmap`).
    pub author_name: String,
    /// Raw author email (`%ae`, ignoring `.mailmap`).
    pub author_email: String,
    /// Raw committer name (`%cn`, ignoring `.mailmap`).
    pub committer_name: String,
    /// Raw committer email (`%ce`, ignoring `.mailmap`).
    pub committer_email: String,
    /// Full commit message (`%B`), with at most one trailing line ending removed.
    pub message: String,
}

/// Inspect exact parent, identity, and message metadata for commit `rev`.
pub async fn commit_provenance(repo: &Path, rev: &str) -> Result<CommitProvenance> {
    let spec = format!("{rev}^{{commit}}");
    let out = git_raw(
        repo,
        &[
            "-c",
            "log.showSignature=false",
            "show",
            "-s",
            "--format=%H%x00%P%x00%an%x00%ae%x00%cn%x00%ce%x00%B%x00end",
            &spec,
            "--",
        ],
    )
    .await?;
    ensure!(
        out.ok(),
        "git show commit provenance for {rev} failed: {}",
        out.stderr
    );
    let parts: Vec<&str> = out.stdout.split('\0').collect();
    ensure!(
        parts.len() == 8 && parts[7] == "end",
        "unexpected git commit provenance output for {rev}"
    );
    let parents = parts[1].split_whitespace().map(str::to_owned).collect();
    let message = parts[6]
        .strip_suffix("\r\n")
        .or_else(|| parts[6].strip_suffix('\n'))
        .unwrap_or(parts[6])
        .to_owned();
    Ok(CommitProvenance {
        commit: parts[0].to_owned(),
        parents,
        author_name: parts[2].to_owned(),
        author_email: parts[3].to_owned(),
        committer_name: parts[4].to_owned(),
        committer_email: parts[5].to_owned(),
        message,
    })
}

/// Stage everything and commit under a neutral identity.
///
/// Used to rescue an agent that edited files but never committed: without this
/// its candidate would silently be empty. The neutral identity is part of the
/// blindness contract — a real `user.name` in a candidate's history would name
/// the operator, and an agent-configured one would name the vendor.
pub async fn commit_all(worktree: &Path, message: &str) -> Result<bool> {
    if git(worktree, &["status", "--porcelain"]).await?.is_empty() {
        return Ok(false);
    }
    git(worktree, &["add", "-A"]).await?;
    // What `[worktree] setup` produced is not the agent's work.
    if !crate::worktree_setup::withheld_paths(worktree)
        .await
        .is_empty()
    {
        crate::worktree_setup::unstage_products(worktree).await?;
        if git_raw(worktree, &["diff", "--cached", "--quiet"])
            .await?
            .ok()
        {
            return Ok(false);
        }
    }
    let user_name = format!("user.name={NEUTRAL_IDENTITY_NAME}");
    let user_email = format!("user.email={NEUTRAL_IDENTITY_EMAIL}");
    let out = git_raw(
        worktree,
        &[
            "-c",
            &user_name,
            "-c",
            &user_email,
            "commit",
            "--no-verify",
            "-m",
            message,
        ],
    )
    .await?;
    if !out.ok() {
        bail!("rescue commit failed: {}", out.stderr);
    }
    Ok(true)
}

/// A freshly created lockfile that belongs to a package manager the directory
/// does not use, and was therefore left out of a rescue commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stray {
    /// Repo-relative path, forward slashes.
    pub path: String,
    /// The package manager the file belongs to (`pnpm`, `cargo`, ...).
    pub manager: String,
    /// What made it foreign: the tracked lockfile (or `Cargo.toml`'s absence)
    /// that says which manager the directory really uses.
    pub kept_by: String,
}

/// What [`rescue_commit`] did.
#[derive(Debug, Default)]
pub struct Rescue {
    /// Whether a commit was made.
    pub committed: bool,
    /// Files left untracked in the worktree instead of being committed.
    pub withheld: Vec<Stray>,
}

/// `(ecosystem, manager)` for a lockfile's file name.
fn lock_kind(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "package-lock.json" | "npm-shrinkwrap.json" => ("node", "npm"),
        "yarn.lock" => ("node", "yarn"),
        "pnpm-lock.yaml" => ("node", "pnpm"),
        "bun.lock" | "bun.lockb" => ("node", "bun"),
        "poetry.lock" => ("python", "poetry"),
        "uv.lock" => ("python", "uv"),
        "Pipfile.lock" => ("python", "pipenv"),
        "pdm.lock" => ("python", "pdm"),
        "Cargo.lock" => ("rust", "cargo"),
        _ => return None,
    })
}

fn split_dir(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Which of the newly created `untracked` files are lockfiles of a manager the
/// repo does not use in that directory.
///
/// Foreign means: a lockfile of the same ecosystem but another manager is
/// already tracked *in the same directory* (no recursion — a workspace root and
/// a sub-package may legitimately differ), or, for `Cargo.lock`, there is no
/// `Cargo.toml` beside it. A first lockfile in a directory with none is normal.
pub fn stray_lockfiles(untracked: &[String], tracked: &[String]) -> Vec<Stray> {
    let mut out = Vec::new();
    for path in untracked {
        let (dir, name) = split_dir(path);
        let Some((eco, manager)) = lock_kind(name) else {
            continue;
        };
        let beside = |other: &String| split_dir(other).0 == dir;
        let kept_by = if manager == "cargo" {
            let has_manifest = tracked
                .iter()
                .chain(untracked)
                .any(|p| beside(p) && split_dir(p).1 == "Cargo.toml");
            if has_manifest {
                continue;
            }
            "no Cargo.toml in the directory".to_owned()
        } else {
            let Some(other) = tracked.iter().find(|p| {
                beside(p)
                    && lock_kind(split_dir(p).1).is_some_and(|(e, m)| e == eco && m != manager)
            }) else {
                continue;
            };
            other.clone()
        };
        out.push(Stray {
            path: path.clone(),
            manager: manager.to_owned(),
            kept_by,
        });
    }
    out
}

async fn nul_list(worktree: &Path, args: &[&str]) -> Result<Vec<String>> {
    let out = git(worktree, args).await?;
    Ok(out
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Index-independent recovery evidence. Never treats a snapshot as a commit.
/// Preserve staged and working tree changes separately, plus untracked bytes.
/// Failure leaves the original tree untouched and is reported by the caller.
pub async fn snapshot_uncommitted(worktree: &Path, destination: &Path) -> Result<()> {
    if destination.exists() {
        if destination.join("complete").exists() {
            return Ok(());
        }
        bail!("earlier recovery snapshot is incomplete; retain original worktree");
    }
    std::fs::create_dir_all(destination)?;
    for (name, args) in [
        ("status.txt", vec!["status", "--porcelain=v1"]),
        ("staged.patch", vec!["diff", "--binary", "--cached"]),
        ("unstaged.patch", vec!["diff", "--binary"]),
    ] {
        // GitOut trims stdout for display. Recovery patches need exact bytes,
        // including trailing whitespace and no-final-newline markers.
        let out = Command::new("git")
            .args(&args)
            .current_dir(worktree)
            .quiet()
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            bail!(
                "recovery snapshot failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::fs::write(destination.join(name), out.stdout)?;
    }
    let paths = nul_list(
        worktree,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )
    .await?;
    for name in paths {
        let relative = Path::new(&name);
        if relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            bail!("unsafe recovery path");
        }
        let source = worktree.join(relative);
        let target = destination.join("untracked").join(relative);
        std::fs::create_dir_all(target.parent().context("untracked recovery parent")?)?;
        if std::fs::symlink_metadata(&source)?.file_type().is_symlink() {
            // Do not follow a link outside the checkout or silently flatten it.
            bail!("untracked symlink requires manual recovery: {name}");
        }
        std::fs::copy(source, target)?;
    }
    std::fs::write(destination.join("complete"), "snapshot captured\n")?;
    Ok(())
}

/// [`commit_all`] for an agent's leftover work, minus stray foreign lockfiles.
///
/// The withheld files stay untracked in the worktree (nothing is deleted) and
/// are returned so the caller can record them: silently dropping them could
/// lose a file the task really asked for.
pub async fn rescue_commit(worktree: &Path, message: &str) -> Result<Rescue> {
    if git(worktree, &["status", "--porcelain"]).await?.is_empty() {
        return Ok(Rescue::default());
    }
    let untracked = nul_list(
        worktree,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )
    .await?;
    let tracked = nul_list(worktree, &["ls-files", "-z"]).await?;
    let withheld = stray_lockfiles(&untracked, &tracked);

    git(worktree, &["add", "-A"]).await?;
    if !withheld.is_empty() {
        let mut args = vec!["reset", "-q", "--"];
        args.extend(withheld.iter().map(|s| s.path.as_str()));
        git(worktree, &args).await?;
    }
    crate::worktree_setup::unstage_products(worktree).await?;
    if git_raw(worktree, &["diff", "--cached", "--quiet"])
        .await?
        .ok()
    {
        return Ok(Rescue {
            committed: false,
            withheld,
        });
    }
    let out = git_raw(
        worktree,
        &[
            "-c",
            "user.name=magi candidate",
            "-c",
            "user.email=magi@localhost",
            "commit",
            "--no-verify",
            "-m",
            message,
        ],
    )
    .await?;
    if !out.ok() {
        bail!("rescue commit failed: {}", out.stderr);
    }
    Ok(Rescue {
        committed: true,
        withheld,
    })
}

/// Enable `extensions.worktreeConfig` if it is not already on.
///
/// Returns `true` when magi turned it on, so the caller can turn it back off
/// during cleanup and leave the repo exactly as it found it.
pub async fn enable_worktree_config(repo: &Path) -> Result<bool> {
    let out = git_raw(repo, &["config", "--get", "extensions.worktreeConfig"]).await?;
    if out.ok() && out.stdout.trim() == "true" {
        return Ok(false);
    }
    git(repo, &["config", "extensions.worktreeConfig", "true"]).await?;
    Ok(true)
}

/// Undo [`enable_worktree_config`].
pub async fn disable_worktree_config(repo: &Path) -> Result<()> {
    git_raw(repo, &["config", "--unset", "extensions.worktreeConfig"]).await?;
    Ok(())
}

mod worktree_config;
pub(crate) use worktree_config::worktree_config_owners;
pub use worktree_config::{acquire_worktree_config, release_worktree_config};

const HOOKS_PATH: &str = "core.hooksPath";

/// Missing records are possible only for pre-journal runs. Such runs can
/// still have legacy writes in *other* files (including the shared config).
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct HookWrites {
    legacy: bool,
    // None remembers a released legacy file, so a repeat cleanup cannot
    // reclaim a value the operator installed after the first cleanup.
    files: std::collections::BTreeMap<PathBuf, Option<String>>,
}

impl HookWrites {
    fn path(hooks: &Path) -> Result<PathBuf> {
        Ok(hooks
            .parent()
            .context("missing run directory")?
            .join("hook-writes.json"))
    }

    fn load(hooks: &Path) -> Result<Option<Self>> {
        let path = Self::path(hooks)?;
        match path.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file(), "not a regular hook ownership record");
                Ok(Some(serde_json::from_slice(&std::fs::read(path)?)?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, hooks: &Path) -> Result<()> {
        crate::fold_evidence::atomic_write(&Self::path(hooks)?, &serde_json::to_vec(self)?)
    }

    fn new(legacy: bool) -> Self {
        Self {
            legacy,
            files: Default::default(),
        }
    }

    fn release(&mut self, file: &Path, hooks: &Path) -> Result<()> {
        if self.legacy {
            self.files.insert(file.to_owned(), None);
        } else {
            self.files.remove(file);
        }
        self.save(hooks)
    }
}

/// Mark a newly reserved run before any checkout can inherit an operator
/// value. For these runs an absent receipt always means "not ours".
pub(crate) fn begin_worktree_hooks(hooks: &Path) -> Result<()> {
    if HookWrites::load(hooks)?.is_none() {
        HookWrites::new(false).save(hooks)?;
    }
    Ok(())
}

/// Old Windows writers used native separators and/or retained the verbatim
/// prefix. Compare the whole run directory, never a suffix or an expanded alias.
pub(crate) fn is_run_hooks_path(value: &str, hooks: &Path) -> bool {
    let Some(expected) = hooks.to_str().filter(|_| hooks.is_absolute()) else {
        return false;
    };
    #[cfg(windows)]
    {
        windows_cli_path(value).eq_ignore_ascii_case(&windows_cli_path(expected))
    }
    #[cfg(not(windows))]
    {
        value == expected
    }
}

/// `git config --file` follows symlinks, including when updating the file.
fn hooks_config_exists(file: &Path) -> Result<bool> {
    file.to_str().context("non UTF-8 Git config path")?;
    match file.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_file() && file.canonicalize()? == file,
                "refusing redirected Git config: {}",
                file.display()
            );
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let parent = file.parent().context("missing Git config directory")?;
            ensure!(
                parent.canonicalize()? == parent,
                "refusing redirected Git config directory: {}",
                parent.display()
            );
            Ok(false)
        }
        Err(e) => Err(e).context("inspect Git config"),
    }
}

/// NUL-terminated values physically in `file`, never from included configs.
pub(crate) async fn direct_hooks_values(repo: &Path, file: &Path) -> Result<String> {
    if !hooks_config_exists(file)? {
        return Ok(String::new());
    }
    let out = git_raw(
        repo,
        &[
            "config",
            "--file",
            &path_arg(file),
            "--no-includes",
            "--null",
            "--get-all",
            HOOKS_PATH,
        ],
    )
    .await?;
    match out.code {
        Some(0) if out.stdout.ends_with('\0') => Ok(out.stdout),
        Some(1) if out.stdout.is_empty() && out.stderr.is_empty() => Ok(String::new()),
        _ => bail!("read {HOOKS_PATH} from {}: {}", file.display(), out.stderr),
    }
}

/// Git compares the literal observed value under its own config lock; a value
/// replaced by the operator between inspection and removal stays untouched.
async fn unset_hooks_value(repo: &Path, file: &Path, value: &str, all: bool) -> Result<bool> {
    if !hooks_config_exists(file)? {
        return Ok(false);
    }
    let out = git_raw(
        repo,
        &[
            "config",
            "--file",
            &path_arg(file),
            "--no-includes",
            "--fixed-value",
            if all { "--unset-all" } else { "--unset" },
            HOOKS_PATH,
            value,
        ],
    )
    .await?;
    match out.code {
        Some(0) => Ok(true),
        Some(5) if out.stderr.is_empty() => Ok(false),
        _ => bail!("unset {HOOKS_PATH} in {}: {}", file.display(), out.stderr),
    }
}

pub(crate) async fn linked_hooks_config(worktree: &Path) -> Result<PathBuf> {
    let dot_git = worktree.join(".git");
    ensure!(
        dot_git.symlink_metadata()?.is_file()
            && dot_git.canonicalize()? == worktree.canonicalize()?.join(".git"),
        "not a linked checkout: {}",
        worktree.display()
    );
    Ok(rebase_scratch_admin(worktree, worktree)
        .await
        .context("verify linked checkout for hooks")?
        .join("config.worktree"))
}

async fn verify_hooks_path(worktree: &Path, file: &Path, dir: &str) -> Result<()> {
    let values = direct_hooks_values(worktree, file).await?;
    ensure!(
        values.strip_suffix('\0') == Some(dir),
        "{HOOKS_PATH} changed during installation"
    );
    let effective = git(
        worktree,
        &[
            "config",
            "--null",
            "--show-scope",
            "--show-origin",
            "--get",
            HOOKS_PATH,
        ],
    )
    .await?;
    let mut fields = effective.split_terminator('\0');
    ensure!(
        fields.next() == Some("worktree")
            && fields
                .next()
                .and_then(|s| s.strip_prefix("file:"))
                .is_some_and(|s| worktree.join(s).canonicalize().is_ok_and(|p| p == file))
            && fields.next() == Some(dir)
            && fields.next().is_none(),
        "{HOOKS_PATH} did not take effect from {}",
        file.display()
    );
    Ok(())
}

/// Install only in the verified linked checkout's own config. Never use
/// `config --worktree` to write: without the extension that can mean `--local`.
pub async fn set_worktree_hooks_path(worktree: &Path, hooks_dir: &Path) -> Result<()> {
    let file = linked_hooks_config(worktree).await?;
    let _lock = lock_worktree_config(worktree).await?;
    ensure!(
        config_bool(worktree, true, "extensions.worktreeConfig").await?,
        "installing worktree hooks requires extensions.worktreeConfig"
    );
    let hooks = std::path::absolute(hooks_dir)?;
    hooks.to_str().context("non UTF-8 hooks directory")?;
    let dir = path_arg(&hooks);
    #[cfg(windows)]
    ensure!(
        !dir.starts_with("//?/") && !dir.starts_with("//./"),
        "hooks directory requires an unsupported Windows device path"
    );
    let values = direct_hooks_values(worktree, &file).await?;
    let mut journal = HookWrites::load(&hooks)?.unwrap_or_else(|| HookWrites::new(true));
    if values.strip_suffix('\0') == Some(dir.as_str()) {
        // May already be the operator's exact value. Never manufacture a
        // receipt (or roll it back on failed verification) when we didn't write.
        return verify_hooks_path(worktree, &file, &dir).await;
    }
    ensure!(
        values.is_empty(),
        "refusing to overwrite {HOOKS_PATH} in {}",
        file.display()
    );
    // Persist intent before Git can mutate the file. Only the value with this
    // exact spelling can be removed; equivalent operator spellings are foreign.
    journal.files.insert(file.clone(), Some(dir.clone()));
    journal.save(&hooks)?;
    git(
        worktree,
        &[
            "config",
            "--file",
            &path_arg(&file),
            "--add",
            HOOKS_PATH,
            &dir,
        ],
    )
    .await?;
    if let Err(e) = verify_hooks_path(worktree, &file, &dir).await {
        unset_hooks_value(worktree, &file, &dir, false)
            .await
            .with_context(|| format!("rolling back failed hook installation: {e:#}"))?;
        journal.release(&file, &hooks)?;
        return Err(e);
    }
    Ok(())
}

/// Remove only this run's literal value(s), even after the extension is off.
pub async fn clear_worktree_hooks_path(worktree: &Path, hooks_dir: &Path) -> Result<()> {
    let file = linked_hooks_config(worktree).await?;
    clear_hooks_in(worktree, &file, hooks_dir).await.map(|_| ())
}

/// Count distinct literal values removed from a verified config file.
pub(crate) async fn clear_hooks_in(repo: &Path, file: &Path, hooks_dir: &Path) -> Result<usize> {
    clear_hooks_in_with_approval(repo, file, hooks_dir, None).await
}

pub(crate) async fn clear_hooks_in_with_approval(
    repo: &Path,
    file: &Path,
    hooks_dir: &Path,
    approved: Option<&str>,
) -> Result<usize> {
    clear_hooks_in_impl(repo, file, hooks_dir, approved, false).await
}

/// Caller holds run ownership and has verified that this config belongs to it.
/// On resume, call before replacing the historical hook file.
pub(crate) async fn repair_legacy_run_hooks(
    repo: &Path,
    file: &Path,
    hooks_dir: &Path,
) -> Result<usize> {
    clear_hooks_in_impl(repo, file, hooks_dir, None, true).await
}

async fn clear_hooks_in_impl(
    repo: &Path,
    file: &Path,
    hooks_dir: &Path,
    approved: Option<&str>,
    prove_legacy: bool,
) -> Result<usize> {
    let _lock = lock_worktree_config(repo).await?;
    let hooks = std::path::absolute(hooks_dir)?;
    let mut journal = HookWrites::load(&hooks)?.unwrap_or_else(|| HookWrites::new(true));
    if let Some(written) = journal.files.get(file) {
        let Some(value) = written else { return Ok(0) };
        ensure!(
            is_run_hooks_path(value, &hooks),
            "invalid hook ownership record"
        );
        let removed = unset_hooks_value(repo, file, value, false).await?;
        journal.release(file, &hooks)?;
        return Ok(usize::from(removed));
    }
    if !journal.legacy {
        return Ok(0);
    }
    if let Some(value) = approved {
        ensure!(
            is_run_hooks_path(value, &hooks),
            "approval does not name this run's hooks"
        );
        let removed = unset_hooks_value(repo, file, value, true).await?;
        if removed {
            journal.release(file, &hooks)?;
        }
        return Ok(usize::from(removed));
    }
    let values = direct_hooks_values(repo, file).await?;
    if prove_legacy && legacy_commit_msg(&hooks) {
        let canonical = hooks.canonicalize()?;
        let mut removed = 0;
        for value in values
            .split_terminator('\0')
            .collect::<std::collections::BTreeSet<_>>()
        {
            if is_run_hooks_path(value, &hooks) || is_run_hooks_path(value, &canonical) {
                match unset_hooks_value(repo, file, value, true).await {
                    Ok(true) => removed += 1,
                    Ok(false) => {}
                    Err(e) => tracing::warn!(config = %file.display(), "repair legacy hook: {e:#}"),
                }
            }
        }
        // Do not tombstone a partially repaired file: retry outstanding values.
        if removed > 0
            && !direct_hooks_values(repo, file)
                .await?
                .split_terminator('\0')
                .any(|v| is_run_hooks_path(v, &hooks) || is_run_hooks_path(v, &canonical))
        {
            journal.release(file, &hooks)?;
        }
        return Ok(removed);
    }
    if values
        .split_terminator('\0')
        .any(|v| is_run_hooks_path(v, &hooks))
    {
        tracing::warn!(config = %file.display(), "unrecorded legacy {HOOKS_PATH}; verify ownership and use magi repair-hooks with the exact value");
    }
    Ok(0)
}

fn legacy_commit_msg(hooks: &Path) -> bool {
    use std::io::Read as _;
    let path = hooks.join("commit-msg");
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return false;
    }
    // Reject redirected hooks directories as well as redirected hook files.
    if hooks
        .parent()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| p.join("hooks"))
        != hooks.canonicalize().ok()
    {
        return false;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(1024 * 1024 + 1).read_to_string(&mut text))
        .is_ok_and(|n| n <= 1024 * 1024 && crate::blind::is_commit_msg_hook(&text))
}

/// Exclude a path from a worktree's status without touching `.gitignore`.
pub async fn local_exclude(worktree: &Path, pattern: &str) -> Result<()> {
    let git_dir = git(worktree, &["rev-parse", "--git-path", "info/exclude"]).await?;
    let path = worktree.join(git_dir);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let mut body = tokio::fs::read_to_string(&path).await.unwrap_or_default();
    if body.lines().any(|l| l.trim() == pattern) {
        return Ok(());
    }
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(pattern);
    body.push('\n');
    tokio::fs::write(&path, body)
        .await
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// `git merge --no-ff` of `branch` into the currently checked-out branch.
///
/// One of three ways to land a branch driven by [`crate::config::MergeStyle`]
/// — see [`merge_squash`] and [`merge_ff_only`] for the other two, and that
/// enum's own doc for why the choice between them lives in configuration.
pub async fn merge_no_ff(repo: &Path, branch: &str, message: &str) -> Result<GitOut> {
    git_raw(
        repo,
        &["merge", "--no-ff", "--no-edit", "-m", message, branch],
    )
    .await
}

/// `git merge --squash` of `branch`, followed by a commit under `message`.
///
/// Two `git` calls because `--squash` only stages the result — unlike
/// [`merge_no_ff`] there is no merge commit for `--no-edit` to write, and
/// skipping the second call is exactly the trap `land`'s module doc warns
/// about: a squash that inherits `branch`'s own single-commit subject
/// (`magi: candidate A (uncommitted work)`) instead of `message`. Returns the
/// `--squash` step's own output, unrun `commit` included, when staging itself
/// fails (a conflict), so a caller sees what actually went wrong rather than
/// a `git commit` complaint about nothing being staged.
pub async fn merge_squash(repo: &Path, branch: &str, message: &str) -> Result<GitOut> {
    let staged = git_raw(repo, &["merge", "--squash", branch]).await?;
    if !staged.ok() {
        return Ok(staged);
    }
    git_raw(repo, &["commit", "-m", message]).await
}

/// Fast-forward `branch` into the currently checked-out branch, refusing to
/// create a merge commit.
///
/// Only ever fast-forwards because the winner was already rebased onto the
/// tracked base tip before this runs (`Runner::sync_to_base`); at that point
/// `--ff-only` is indistinguishable from GitHub's "rebase and merge" button.
/// If the base moved again in the meantime this fails rather than falling
/// back to a real rebase, the same way `merge_no_ff` fails rather than
/// resolving a conflict — landing is not the place to improvise.
pub async fn merge_ff_only(repo: &Path, branch: &str) -> Result<GitOut> {
    git_raw(repo, &["merge", "--ff-only", branch]).await
}

/// Push a branch to `remote`.
pub async fn push(repo: &Path, remote: &str, branch: &str) -> Result<GitOut> {
    git_raw(repo, &["push", "-u", remote, branch]).await
}

/// Push a local branch to a separate public head with an explicit lease.
/// An empty expected SHA requires the remote branch to be absent.
pub async fn push_as(
    repo: &Path,
    remote: &str,
    local: &str,
    head: &str,
    expected: &str,
) -> Result<GitOut> {
    let lease = format!("--force-with-lease=refs/heads/{head}:{expected}");
    let refspec = format!("refs/heads/{local}:refs/heads/{head}");
    git_raw(repo, &["push", &lease, remote, &refspec]).await
}

/// Read a remote head without moving a tracking ref. Unreadable is an error.
pub async fn remote_head(repo: &Path, remote: &str, branch: &str) -> Result<Option<String>> {
    let reference = format!("refs/heads/{branch}");
    let out = git(repo, &["ls-remote", "--refs", remote, &reference]).await?;
    Ok(out.split_whitespace().next().map(str::to_owned))
}

/// Force-push a branch that has been rewritten, refusing to clobber work
/// pushed since this side last looked.
///
/// `--force-with-lease` rather than `--force`: a rebase replaces the branch's
/// commits, so a plain push is rejected, but a blind force would also throw
/// away anything a person pushed to the same branch meanwhile. The lease
/// turns that case into a failure instead of a loss.
pub async fn push_rewritten(repo: &Path, remote: &str, branch: &str) -> Result<GitOut> {
    git_raw(repo, &["push", "--force-with-lease", remote, branch]).await
}

/// Force-push `branch` only if `remote` still has it at `expected`.
///
/// The lease is pinned to a sha the caller read itself, not to whatever the
/// remote-tracking ref says at push time: a `fetch` in between moves the
/// tracking ref, and a bare lease would then be measured against the very
/// commit it was meant to protect a person's push from. A remote that has
/// moved on refuses the push, so a concurrent push fails the step instead of
/// being lost.
pub async fn push_pinned(
    repo: &Path,
    remote: &str,
    branch: &str,
    expected: &str,
) -> Result<GitOut> {
    let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    git_raw(repo, &["push", &lease, remote, &refspec]).await
}

/// `git cherry <upstream> <head>`, split into the commits of `head` that have
/// no patch-id twin in `upstream` (`+`) and those that do (`-`).
pub async fn cherry(repo: &Path, upstream: &str, head: &str) -> Result<(Vec<String>, Vec<String>)> {
    let out = git(repo, &["cherry", upstream, head]).await?;
    let (mut unmatched, mut matched) = (Vec::new(), Vec::new());
    for line in out.lines() {
        if let Some(sha) = line.strip_prefix("+ ") {
            unmatched.push(sha.trim().to_owned());
        } else if let Some(sha) = line.strip_prefix("- ") {
            matched.push(sha.trim().to_owned());
        }
    }
    Ok((unmatched, matched))
}

/// Git's pick order and the HEAD observed by the exec following each pick.
#[derive(Debug)]
pub struct RebaseRecord {
    /// Full original commit ids in Git's replay order.
    pub picks: Vec<String>,
    /// Full HEAD ids observed immediately after those picks.
    pub heads: Vec<String>,
}

pub(crate) const REBASE_EXEC: &str =
    "git rev-parse HEAD >> \"$(git rev-parse --git-path magi-rebase-heads)\"";

const REBASE_PICKS_PENDING: &str = "magi-rebase-picks-pending";

async fn rebase_file(scratch: &Path, name: &str) -> Result<PathBuf> {
    let path = git(scratch, &["rev-parse", "--git-path", name]).await?;
    let path = Path::new(path.trim());
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        scratch.join(path)
    })
}

/// Read-only admission checks shared by inspection and the preparation probe.
pub(crate) async fn check_rebase_preparation(
    state: &crate::run::RunState,
    head: &str,
    dir: &Path,
) -> Result<()> {
    let winner = state.winner().context("missing retained winner")?;
    let common = crate::repo_lock::common_dir(&state.repo).await?;
    ensure!(
        common.is_some() && common == crate::repo_lock::common_dir(&winner.worktree).await?,
        "retained worktree repository changed"
    );
    ensure!(
        !dir.join("base-sync").try_exists()?,
        "retained scratch exists; inspect it before recovery"
    );
    let scratch = path_arg(&dir.join("base-sync"));
    let listing = git(&state.repo, &["worktree", "list", "--porcelain", "-z"]).await?;
    ensure!(
        !listing
            .split('\0')
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|path| {
                if cfg!(windows) {
                    path.eq_ignore_ascii_case(&scratch)
                } else {
                    path == scratch
                }
            }),
        "retained scratch Git registration exists; inspect it before recovery"
    );
    for name in [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "sequencer",
        "index.lock",
    ] {
        ensure!(
            !rebase_file(&winner.worktree, name).await?.try_exists()?,
            "retained Git operation: {name}"
        );
    }
    ensure!(
        is_clean(&winner.worktree).await?,
        "retained worktree changed"
    );
    ensure!(
        current_branch(&winner.worktree).await?.as_deref() == Some(winner.branch.as_str()),
        "retained worktree branch changed"
    );
    ensure!(
        rev_parse(&winner.worktree, "HEAD").await? == head
            && rev_parse(&state.repo, &format!("refs/heads/{}", winner.branch)).await? == head,
        "retained HEAD changed"
    );
    Ok(())
}

/// Exercise the current preparation path without replaying a commit or moving
/// the retained branch. A failed cleanup is a failed proof.
pub(crate) async fn probe_rebase_preparation(
    state: &crate::run::RunState,
    head: &str,
    dir: &Path,
    wait: &crate::repo_lock::WaitPolicy,
) -> Result<()> {
    let _lease = crate::repo_lock::SeatLease::operation_with(
        &state.repo,
        state.config.coordination.as_ref(),
        wait,
    )
    .await?;
    check_rebase_preparation(state, head, dir).await?;
    let scratch = dir.join(format!(
        "base-sync-probe-{}-{:016x}",
        std::process::id(),
        crate::rng::entropy()
    ));
    ensure!(
        !scratch.try_exists()?,
        "previous preparation probe requires inspection"
    );
    worktree_add_detached(&state.repo, &scratch, head).await?;
    let result = initialize_rebase_record(&scratch).await;
    let removed = worktree_remove_clean(&state.repo, &scratch).await?;
    result?;
    ensure!(
        removed && !scratch.try_exists()?,
        "preparation probe cleanup failed"
    );
    Ok(())
}

async fn full_commit(scratch: &Path, sha: &str) -> Result<String> {
    anyhow::ensure!(
        !sha.is_empty() && sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid rebase commit id: {sha}"
    );
    rev_parse(scratch, &format!("{sha}^{{commit}}")).await
}

enum Instruction<'a> {
    Pick(&'a str),
    Record,
}

fn instructions<'a>(
    text: &'a str,
    exec: &'a str,
) -> impl DoubleEndedIterator<Item = Result<Instruction<'a>>> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(move |line| match line.split_once(' ') {
            Some(("pick" | "p", args)) => Ok(Instruction::Pick(
                args.split_whitespace()
                    .next()
                    .context("pick without commit")?,
            )),
            Some(("exec" | "x", command)) if command == exec => Ok(Instruction::Record),
            _ => bail!("unexpected rebase instruction: {line}"),
        })
}

/// Only a pick at the end of `done` can own a textual conflict. REBASE_HEAD
/// alone can still name the previous pick after a subsequent exec stopped.
pub(crate) async fn stopped_pick(scratch: &Path) -> Result<Option<String>> {
    stopped_pick_with_exec(scratch, REBASE_EXEC).await
}

async fn stopped_pick_with_exec(scratch: &Path, exec: &str) -> Result<Option<String>> {
    let done = std::fs::read_to_string(rebase_file(scratch, "rebase-merge/done").await?)?;
    let mut steps = instructions(&done, exec);
    let Some(Instruction::Pick(id)) = steps.next_back().transpose()? else {
        return Ok(None);
    };
    let pick = full_commit(scratch, id).await?;
    ensure!(
        rev_parse(scratch, "REBASE_HEAD^{commit}").await? == pick,
        "REBASE_HEAD does not match the stopped pick"
    );
    let saved = std::fs::read_to_string(rebase_file(scratch, "magi-rebase-picks").await?)?;
    let mut picks = saved.lines();
    for step in steps {
        if let Instruction::Pick(id) = step? {
            ensure!(
                picks.next().is_some_and(|sha| sha.starts_with(id)),
                "completed picks do not match the saved replay"
            );
        }
    }
    ensure!(
        picks.next() == Some(pick.as_str()),
        "stopped pick does not match its position in the saved replay"
    );
    Ok(Some(pick))
}

/// Save Git's exact picks before a fixer can change its todo list. Resolve
/// abbreviations while the sequencer still exists; ambiguity is an error.
async fn save_rebase_picks(scratch: &Path, exec: &str) -> Result<()> {
    let mut picks = Vec::new();
    for name in ["rebase-merge/done", "rebase-merge/git-rebase-todo"] {
        let text = std::fs::read_to_string(rebase_file(scratch, name).await?)?;
        for step in instructions(&text, exec) {
            if let Instruction::Pick(id) = step? {
                picks.push(full_commit(scratch, id).await?);
            }
        }
    }
    let path = rebase_file(scratch, "magi-rebase-picks").await?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, picks.join("\n") + "\n")?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Only a launcher-marked, not-yet-admitted replay may capture its pick
/// ledger. Once a fixer can run, a missing ledger must never be rebuilt.
pub(crate) async fn finish_rebase_pick_capture(scratch: &Path, exec: &str) -> Result<()> {
    let pending = rebase_file(scratch, REBASE_PICKS_PENDING).await?;
    match pending.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file(), "invalid pick capture marker"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("inspect pick capture marker"),
    }
    let ledger = pending.with_file_name("magi-rebase-picks");
    match ledger.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file(), "invalid pick ledger"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            save_rebase_picks(scratch, exec).await?;
        }
        Err(e) => return Err(e).context("inspect pick ledger"),
    }
    std::fs::remove_file(pending).context("finish pick capture")
}

/// Under the caller's repository lease, prove that the next `--continue`
/// retries our unrecorded exec, then spend the retry *before* running Git.
/// Only a separate owner resumption can authorize another attempt.
pub(crate) async fn claim_recording_retry(
    repo: &Path,
    scratch: &Path,
    branch: &str,
    original: &str,
    onto_sha: &str,
    owner_retry: Option<u64>,
    exec: &str,
) -> Result<()> {
    let admin = rebase_scratch_admin(repo, scratch).await?;
    let seq = admin.join("rebase-merge");
    let read = |path: PathBuf| -> Result<String> {
        ensure!(
            path.symlink_metadata()?.is_file(),
            "not a regular file: {}",
            path.display()
        );
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
    };
    let branch_ref = format!("refs/heads/{branch}");
    ensure!(
        seq.symlink_metadata()?.is_dir()
            && seq
                .join("reschedule-failed-exec")
                .symlink_metadata()?
                .is_file()
            && read(seq.join("head-name"))?.trim_end() == branch_ref
            && read(seq.join("orig-head"))?.trim_end() == original
            && read(seq.join("onto"))?.trim_end() == onto_sha
            && rev_parse(repo, &branch_ref).await? == original
            && git_raw(scratch, &["symbolic-ref", "-q", "HEAD"])
                .await?
                .code
                == Some(1),
        "scratch rebase does not match the reserved operation"
    );
    let automatic = admin.join("magi-rebase-recording-retry");
    let (marker, previously_retried) = match owner_retry {
        Some(generation) => match automatic.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file(), "invalid automatic retry marker");
                (
                    admin.join(format!("magi-rebase-recording-retry-{generation}")),
                    true,
                )
            }
            // The first stop may have failed validation before any claim.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (automatic, false),
            Err(e) => return Err(e).context("inspect automatic retry marker"),
        },
        None => (automatic, false),
    };
    ensure!(!marker.try_exists()?, "recording retry already spent");
    ensure!(
        git(scratch, &["status", "--porcelain", "--untracked-files=all"])
            .await?
            .is_empty(),
        "scratch has uncommitted changes"
    );

    let saved = read(admin.join("magi-rebase-picks"))?;
    ensure!(saved.ends_with('\n'), "incomplete saved pick ledger");
    let mut picks = saved.lines();
    let mut done_picks = 0;
    for (file, done) in [("done", true), ("git-rebase-todo", false)] {
        let text = read(seq.join(file))?;
        let mut steps = instructions(&text, exec).peekable();
        // Git appends the failed exec to `done` AND puts it back first in the
        // todo. A previous retry adds another identical exec in `done`.
        if !done {
            ensure!(
                matches!(steps.next().transpose()?, Some(Instruction::Record)),
                "the recording exec was not rescheduled"
            );
        }
        while let Some(step) = steps.next() {
            let Instruction::Pick(sha) = step? else {
                bail!("expected a pick in {file}");
            };
            let pick = full_commit(scratch, sha).await?;
            ensure!(
                picks.next() == Some(pick.as_str())
                    && is_ancestor(repo, &pick, original).await
                    && matches!(steps.next().transpose()?, Some(Instruction::Record)),
                "{file} does not match the saved pick/exec sequence"
            );
            done_picks += usize::from(done);
            if done && previously_retried {
                while steps
                    .next_if(|step| matches!(step, Ok(Instruction::Record)))
                    .is_some()
                {}
            }
        }
    }
    ensure!(
        picks.next().is_none() && done_picks > 0,
        "incomplete pick sequence"
    );

    let heads = read(admin.join("magi-rebase-heads"))?;
    ensure!(
        (heads.is_empty() || heads.ends_with('\n')) && heads.lines().count() == done_picks - 1,
        "cannot prove the failed exec has not already recorded a HEAD"
    );
    let head = rev_parse(scratch, "HEAD^{commit}").await?;
    let mut previous = onto_sha;
    for sha in heads.lines().chain(std::iter::once(head.as_str())) {
        ensure!(
            sha.len() == head.len() && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "partial or invalid recorded HEAD"
        );
        if sha != previous {
            ensure!(
                git(scratch, &["rev-list", "--parents", "-1", sha]).await?
                    == format!("{sha} {previous}"),
                "recorded HEADs and scratch HEAD are not a replay onto the reserved target"
            );
        }
        previous = sha;
    }
    std::fs::File::create_new(marker)
        .context("cannot claim recording retry (already spent or scratch unwritable)")?
        .sync_all()?;
    Ok(())
}

/// Resolve the linked scratch Git directory and verify its backlink.
pub(crate) async fn rebase_scratch_admin(repo: &Path, scratch: &Path) -> Result<PathBuf> {
    let common = crate::repo_lock::common_dir(repo)
        .await?
        .context("not a repository")?;
    let admin = std::fs::canonicalize(git(scratch, &["rev-parse", "--absolute-git-dir"]).await?)?;
    let backlink = std::fs::read_to_string(admin.join("gitdir"))?;
    ensure!(
        admin.parent() == Some(common.join("worktrees").as_path())
            && admin.join(backlink.trim_end()).canonicalize()?
                == scratch.join(".git").canonicalize()?,
        "not a scratch worktree of the reserved repository"
    );
    Ok(admin)
}

/// Read a completed rebase's durable record, rejecting missing or corrupt data.
pub async fn rebase_record(scratch: &Path) -> Result<RebaseRecord> {
    let mut lists = Vec::new();
    for name in ["magi-rebase-picks", "magi-rebase-heads"] {
        let text = std::fs::read_to_string(rebase_file(scratch, name).await?)
            .with_context(|| format!("read {name}"))?;
        let mut commits = Vec::new();
        for sha in text.lines() {
            let full = full_commit(scratch, sha).await?;
            anyhow::ensure!(full == sha, "non-full commit id in {name}");
            commits.push(full);
        }
        lists.push(commits);
    }
    let heads = lists.pop().unwrap();
    let picks = lists.pop().unwrap();
    anyhow::ensure!(
        !picks.is_empty() && picks.len() == heads.len(),
        "rebase pick/HEAD count mismatch"
    );
    Ok(RebaseRecord { picks, heads })
}

/// Strip only the diagnostics emitted by our recording exec.
pub fn rebase_said(text: &str) -> String {
    text.trim()
        .split(['\r', '\n'])
        .filter(|line| !line.trim_start().starts_with("Executing:"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// How [`rebase_start`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebaseStart {
    /// It applied; the branch points at the rebased commits and the throwaway
    /// worktree is gone.
    Applied,
    /// It stopped on a conflict and the throwaway worktree was **kept**
    /// mid-rebase, for someone to resolve. Carries what git said.
    Conflicted(String),
    /// The sequencer stopped without a verified textual conflict. The scratch
    /// and Git output are retained for infrastructure recovery.
    Sequencer(String),
    /// It failed without leaving a rebase in progress; the worktree is gone
    /// and the branch is untouched. Carries what git said.
    Failed(String),
}

/// Start rebasing `branch` onto `onto` inside a throwaway worktree, and leave
/// a conflict standing.
///
/// A worktree of its own for two reasons. The repository magi runs in may be
/// jj-colocated, where git `HEAD` is detached and a rebase in the primary
/// tree would move it under the operator; and a rebase that hits a conflict
/// leaves state behind, which is far easier to discard with the whole
/// directory than to unpick in a tree somebody is using.
///
/// Unlike [`rebase_branch_in_temp`] this does not abort on a conflict: the
/// caller decides whether to hand the conflicted tree to a fixer or to call
/// [`rebase_abort`]. Any leftover at `scratch` from an earlier attempt is
/// removed first, so callers re-entering a rebase already in progress must
/// check [`rebase_in_progress`] before calling this.
pub async fn rebase_start(
    repo: &Path,
    scratch: &Path,
    branch: &str,
    onto: &str,
) -> Result<RebaseStart> {
    rebase_prepare(repo, scratch, branch).await?;
    rebase_execute(repo, scratch, onto, REBASE_EXEC).await
}

/// Preparation failed before any commits were replayed.
#[derive(Debug)]
pub struct RebasePreparationError(pub String);

impl std::fmt::Display for RebasePreparationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RebasePreparationError {}

async fn initialize_rebase_record(scratch: &Path) -> Result<()> {
    std::fs::write(rebase_file(scratch, "magi-rebase-heads").await?, "")?;
    Ok(())
}

/// Create the scratch checkout without starting the sequencer.
/// An interrupted sequencer belongs to its existing operation and is kept.
pub(crate) async fn rebase_prepare(repo: &Path, scratch: &Path, branch: &str) -> Result<()> {
    if checked_rebase_in_progress(scratch).await? {
        return Ok(());
    }
    let result = async {
        worktree_remove(repo, scratch).await.ok();
        let path = path_arg(scratch);
        let args = ["worktree", "add", "--force", &path, branch];
        let out = git_raw(repo, &args).await?;
        ensure!(
            out.ok(),
            "git {} (exit {:?}): {}",
            args.join(" "),
            out.code,
            if out.stderr.trim().is_empty() {
                &out.stdout
            } else {
                &out.stderr
            }
        );
        initialize_rebase_record(scratch).await
    }
    .await;
    result.map_err(|e| {
        RebasePreparationError(format!(
            "prepare rebase scratch {}: {e:#}",
            scratch.display()
        ))
        .into()
    })
}

/// Start the sequencer only after the caller has persisted its reservation.
pub(crate) async fn rebase_execute(
    repo: &Path,
    scratch: &Path,
    onto: &str,
    exec: &str,
) -> Result<RebaseStart> {
    std::fs::File::create_new(rebase_file(scratch, REBASE_PICKS_PENDING).await?)?.sync_all()?;
    let out = git_raw(
        scratch,
        &[
            "rebase",
            "--empty=drop",
            "--reschedule-failed-exec",
            "--exec",
            exec,
            onto,
        ],
    )
    .await?;
    if out.ok() {
        worktree_remove(repo, scratch).await.ok();
        return Ok(RebaseStart::Applied);
    }
    let why = rebase_said(&format!("{}\n{}", out.stderr, out.stdout));
    if checked_rebase_in_progress(scratch)
        .await
        .with_context(|| format!("{why}\ncannot read scratch rebase state"))?
    {
        finish_rebase_pick_capture(scratch, exec)
            .await
            .with_context(|| format!("{why}\ncannot record rebase picks"))?;
        return Ok(match unmerged_paths(scratch).await {
            Ok(paths) if paths.is_empty() => RebaseStart::Sequencer(why),
            Err(e) => RebaseStart::Sequencer(format!("{why}\ncannot read unmerged paths: {e:#}")),
            Ok(_) => match stopped_pick_with_exec(scratch, exec).await {
                Ok(Some(_)) => RebaseStart::Conflicted(why),
                Ok(None) => RebaseStart::Sequencer(why),
                Err(e) => {
                    RebaseStart::Sequencer(format!("{why}\ncannot identify stopped pick: {e:#}"))
                }
            },
        });
    }
    worktree_remove(repo, scratch).await.ok();
    Ok(RebaseStart::Failed(why))
}

/// Is a rebase (merge or apply backend) in progress in `worktree`?
pub async fn rebase_in_progress(worktree: &Path) -> bool {
    checked_rebase_in_progress(worktree).await.unwrap_or(false)
}

/// A missing scratch is idle; an unreadable scratch is not safe to replace.
pub(crate) async fn checked_rebase_in_progress(worktree: &Path) -> Result<bool> {
    match worktree.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        result => ensure!(
            result?.is_dir(),
            "not a worktree directory: {}",
            worktree.display()
        ),
    }
    // Do not let Git search a parent checkout if the scratch backlink is gone.
    let backlink = worktree.join(".git");
    backlink
        .symlink_metadata()
        .with_context(|| format!("inspect scratch Git backlink {}", backlink.display()))?;
    for name in ["rebase-merge", "rebase-apply"] {
        let path = rebase_file(worktree, name).await?;
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => return Ok(true),
            Ok(_) => bail!("not a sequencer directory: {}", path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("inspect {}", path.display())),
        }
    }
    Ok(false)
}

/// Paths git reports as unmerged in `worktree`.
pub async fn unmerged_paths(worktree: &Path) -> Result<Vec<String>> {
    let out = git(worktree, &["diff", "--name-only", "--diff-filter=U", "-z"]).await?;
    Ok(out
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Abandon a rebase left standing by [`rebase_start`] and drop its worktree.
/// The branch is exactly where it was before the rebase began.
pub async fn rebase_abort(repo: &Path, scratch: &Path) {
    git_raw(scratch, &["rebase", "--abort"]).await.ok();
    worktree_remove(repo, scratch).await.ok();
}

/// Rebase a branch onto `onto`, inside a throwaway worktree.
///
/// `Ok(None)` means it applied and the branch now points at the rebased
/// commits. `Ok(Some(why))` means it did not: the branch is untouched, and
/// the string is what git said - a person has to decide. Nothing half-rebased
/// is left behind; see [`rebase_start`] for the variant that keeps a conflict
/// standing.
pub async fn rebase_branch_in_temp(
    repo: &Path,
    scratch: &Path,
    branch: &str,
    onto: &str,
) -> Result<Option<String>> {
    match rebase_start(repo, scratch, branch, onto).await? {
        RebaseStart::Applied => Ok(None),
        RebaseStart::Failed(why) => Ok(Some(why)),
        RebaseStart::Conflicted(why) | RebaseStart::Sequencer(why) => {
            rebase_abort(repo, scratch).await;
            Ok(Some(why))
        }
    }
}

/// Bring an *attached* worktree's index and files in line with wherever its
/// branch now points.
///
/// [`rebase_branch_in_temp`] moves a branch from a throwaway worktree on
/// purpose - the whole point is never touching the tree someone else has
/// checked out. But a worktree that already had that branch checked out
/// shares the same ref: its `HEAD` resolves to the new commit the moment the
/// rebase lands elsewhere, while its index and working directory keep
/// whatever the old commit put there until something says otherwise. Left
/// alone, the next `git status` there reads as the whole rebase turning up
/// as an unstaged diff, and the next commit would be staged against stale
/// content.
pub async fn sync_to_head(worktree: &Path) -> Result<()> {
    reset_hard_head(worktree).await?;
    clean_all(worktree).await
}

/// The first half of [`sync_to_head`]: tracked files back on `HEAD`.
pub async fn reset_hard_head(worktree: &Path) -> Result<()> {
    git(worktree, &["reset", "--hard", "HEAD"])
        .await
        .map(|_| ())
}

/// Remove untracked and ignored files after any project cleanup has finished.
pub async fn clean_all(worktree: &Path) -> Result<()> {
    git(worktree, &["clean", "-fdx"]).await.map(|_| ())
}

/// Fetch one branch from `remote`, updating its remote-tracking ref.
///
/// The refspec is spelled out rather than left to `git fetch <remote>
/// <branch>`, which writes `FETCH_HEAD` and updates
/// `refs/remotes/<remote>/<branch>` only as a side effect of the remote's
/// configured refspec. Naming the destination makes the thing this function
/// exists for - a tracking ref that moved - the operation rather than a
/// consequence of configuration magi does not own.
///
/// Honest note: a CI failure was first read as proof that some git versions do
/// not update the tracking ref here. That was wrong - the fetch had nothing to
/// update because the test had pushed to the wrong branch - so this is
/// determinism, not a fix for a demonstrated portability bug.
///
/// Refs, not the working copy: nothing is checked out and no local branch
/// moves, so this is safe to run while the operator has uncommitted work.
/// Returned as a [`GitOut`] rather than an error so the caller can decide - a
/// machine with no network must still be able to start a run.
pub async fn fetch(repo: &Path, remote: &str, branch: &str) -> Result<GitOut> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    git_raw(repo, &["fetch", "--quiet", remote, &refspec]).await
}

/// The best common ancestor of `a` and `b`, or an error when there is none.
pub async fn merge_base(repo: &Path, a: &str, b: &str) -> Result<String> {
    Ok(git(repo, &["merge-base", a, b]).await?.trim().to_owned())
}

/// Is `ancestor` an ancestor of (or equal to) `of`?
pub async fn is_ancestor(repo: &Path, ancestor: &str, of: &str) -> bool {
    git_raw(repo, &["merge-base", "--is-ancestor", ancestor, of])
        .await
        .is_ok_and(|o| o.ok())
}

/// [`is_ancestor`] that keeps "no" apart from "could not tell": `merge-base
/// --is-ancestor` exits 0 for yes, 1 for no and anything else for an error
/// (an unknown object, a shallow clone), and reading an error as "no" would
/// report a merged change as unmerged.
pub async fn ancestry(repo: &Path, ancestor: &str, of: &str) -> Result<bool> {
    let out = git_raw(repo, &["merge-base", "--is-ancestor", ancestor, of]).await?;
    match out.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git merge-base --is-ancestor {ancestor} {of} failed ({}): {}",
            crate::notices::exit_status(out.code),
            out.stderr
        ),
    }
}

/// The commit `rev` names, or `None` when it names no commit here.
pub async fn commit_of(repo: &Path, rev: &str) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    let out = git_raw(repo, &["rev-parse", "--verify", "--quiet", &spec])
        .await
        .ok()?;
    (out.ok() && !out.stdout.is_empty()).then_some(out.stdout)
}

/// Local and remote-tracking branches that contain `commit`.
pub async fn branches_containing(repo: &Path, commit: &str) -> Result<Vec<String>> {
    let out = git(
        repo,
        &[
            "branch",
            "-a",
            "--contains",
            commit,
            "--format=%(refname:short)",
        ],
    )
    .await?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.ends_with("/HEAD") && !l.contains("HEAD detached"))
        .map(str::to_owned)
        .collect())
}

/// Cherry-pick `commit` onto the worktree's HEAD under a neutral committer.
/// On a conflict the pick is aborted, so the worktree is left as it was, and
/// git's own words come back as the error.
pub async fn cherry_pick(worktree: &Path, commit: &str) -> Result<()> {
    let out = git_raw(
        worktree,
        &[
            "-c",
            "user.name=magi candidate",
            "-c",
            "user.email=magi@localhost",
            "cherry-pick",
            "-x",
            commit,
        ],
    )
    .await?;
    if out.ok() {
        return Ok(());
    }
    let _ = git_raw(worktree, &["cherry-pick", "--abort"]).await;
    bail!(
        "cherry-pick of {commit} failed: {}",
        if out.stderr.is_empty() {
            out.stdout
        } else {
            out.stderr
        }
    )
}

/// The tree object id of `rev`.
pub async fn tree_of(repo: &Path, rev: &str) -> Result<String> {
    git(repo, &["rev-parse", &format!("{rev}^{{tree}}")]).await
}

/// Does this ref resolve?
pub async fn rev_exists(repo: &Path, rev: &str) -> bool {
    git_raw(repo, &["rev-parse", "--verify", "--quiet", rev])
        .await
        .is_ok_and(|o| o.ok())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn checkout_discovery_ignores_inherited_git_target() {
        const FIXTURE: &str = "MAGI_TEST_CHECKOUT_DISCOVERY_ROOT";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let root = std::path::PathBuf::from(root);
            let first = root.join("first");
            let second = root.join("second");
            let plain = root.join("plain");
            assert_eq!(
                super::toplevel(&second)
                    .await
                    .unwrap()
                    .canonicalize()
                    .unwrap(),
                second.canonicalize().unwrap()
            );
            assert!(super::toplevel(&plain).await.is_err());
            assert!(!super::same_checkout(&first, &second).unwrap());
            assert!(super::same_checkout(&first, &plain).is_err());
            assert!(super::same_checkout(&first, &first.join("src")).unwrap());
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        for name in ["first", "second"] {
            let checkout = root.join(name);
            std::fs::create_dir_all(checkout.join("src")).unwrap();
            super::git(&checkout, &["init", "-q"]).await.unwrap();
        }
        std::fs::create_dir(root.join("plain")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "git::tests::checkout_discovery_ignores_inherited_git_target",
            ])
            .env(FIXTURE, root)
            .env("GIT_DIR", root.join("first/.git"))
            .env("GIT_WORK_TREE", root.join("first"))
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.worktree")
            .env("GIT_CONFIG_VALUE_0", root.join("first"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
    }

    #[test]
    fn git_cli_path_spelling_handles_windows_canonical_prefixes() {
        for (native, expected) in [
            (r"\\?\C:\temp\work tree", "C:/temp/work tree"),
            (
                r"\\?\UNC\server\share\work tree",
                "//server/share/work tree",
            ),
            (r"C:\temp\work tree", "C:/temp/work tree"),
            ("C:/temp/work tree", "C:/temp/work tree"),
        ] {
            assert_eq!(super::windows_cli_path(native), expected);
        }
    }

    #[test]
    fn git_cli_path_spelling_does_not_alias_extended_only_names() {
        for path in [
            r"\\?\C:\temp.\copy",
            r"\\?\C:\temp \copy",
            r"\\?\C:\NUL.txt\copy",
            r"\\?\C:\COM1\copy",
        ] {
            assert!(super::windows_cli_path(path).starts_with("//?/"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_cli_path_spelling_preserves_native_paths_on_unix() {
        assert_eq!(
            super::path_arg(std::path::Path::new(r"/tmp/back\slash")),
            r"/tmp/back\slash"
        );
    }

    #[test]
    fn git_cli_canonical_output_accepts_platform_spelling_and_rejects_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        let printed = super::path_arg(&canonical);
        assert_eq!(super::canonical_output_path(&printed).unwrap(), canonical);
        // Joining onto a Windows verbatim path normalizes parent components.
        // Preserve the spelling so the boundary, rather than PathBuf, rejects it.
        let noncanonical = format!("{printed}/child/..");
        std::fs::create_dir(canonical.join("child")).unwrap();
        assert!(super::canonical_output_path(&noncanonical).is_err());
        #[cfg(unix)]
        {
            let alias = canonical.join("alias");
            std::os::unix::fs::symlink(canonical.join("child"), &alias).unwrap();
            assert!(super::canonical_output_path(alias.to_str().unwrap()).is_err());
        }
    }

    use super::*;

    #[tokio::test]
    async fn recording_exec_transient_failure() {
        recording_exec_fixture(false).await;
    }

    #[tokio::test]
    async fn recording_exec_persistent_failure() {
        recording_exec_fixture(true).await;
    }

    fn shell_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[tokio::test]
    async fn rebase_pick_ledger_publish_failure_can_resume() {
        use crate::rebase::{Rebased, SEQUENCER_INFRASTRUCTURE, rebase_prepared_with_exec};
        use crate::run::RunState;

        crate::run::pin_test_home();
        let (_temp, repo) = scratch().await;
        let base = rev_parse(&repo, "main").await.unwrap();
        sh(&repo, &["checkout", "-qb", "topic"]);
        track(&repo, "topic", "topic").await;
        let original = rev_parse(&repo, "topic").await.unwrap();
        sh(&repo, &["checkout", "-q", "main"]);
        track(&repo, "upstream", "upstream").await;
        let mut state = RunState::new(
            repo.clone(),
            "main".into(),
            base,
            "sync".into(),
            crate::config::Config::default(),
        );
        let work = repo.parent().unwrap().join("scratch");
        rebase_prepare(&repo, &work, "topic").await.unwrap();
        let obstacle = rebase_file(&work, "magi-rebase-picks.tmp").await.unwrap();
        std::fs::create_dir(&obstacle).unwrap();
        let exec = format!(
            r#"if test -d "$(git rev-parse --git-path magi-rebase-picks.tmp)"; then echo 'fixture ledger failure' >&2; exit 1; fi; {REBASE_EXEC}"#
        );
        let error = rebase_prepared_with_exec(&mut state, &work, "topic", "main", &exec)
            .await
            .unwrap_err();
        assert!(error.is::<crate::repo_lock::ResourceBlocked>());
        let mut state = RunState::load(&state.id).unwrap();
        let block = state.resource_block.as_ref().unwrap();
        assert_eq!(block.kind, SEQUENCER_INFRASTRUCTURE);
        assert!(block.detail.contains("fixture ledger failure"), "{block:?}");
        assert!(
            block.detail.contains("cannot record rebase picks"),
            "{block:?}"
        );
        assert!(rebase_in_progress(&work).await);
        assert_eq!(rev_parse(&repo, "topic").await.unwrap(), original);
        std::fs::remove_dir(obstacle).unwrap();

        assert_eq!(
            rebase_prepared_with_exec(&mut state, &work, "topic", "main", &exec)
                .await
                .unwrap(),
            Rebased::Applied
        );
        assert!(state.rebase_fixes.is_empty());
        assert!(is_ancestor(&repo, "main", "topic").await);
    }

    async fn recording_exec_fixture(persistent: bool) {
        use crate::queue::{Queue, Source, Task};
        use crate::rebase::{Rebased, SEQUENCER_INFRASTRUCTURE, rebase_prepared_with_exec};
        use crate::run::{Origin, RunState};

        crate::run::pin_test_home();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let exec = format!(
            r#"root=$(git config --local magi.test-root) && if test ! -f "$root/attempts" || test -f "$root/fault"; then echo failed >> "$root/attempts"; echo 'fixture recording exec failed' >&2; exit 1; fi; echo recorded >> "$root/attempts" && {REBASE_EXEC}"#
        );
        let (_temp, repo) = scratch().await;
        sh(&repo, &["config", "magi.test-root", &path_arg(root)]);
        let base = rev_parse(&repo, "main").await.unwrap();
        sh(&repo, &["checkout", "-qb", "topic"]);
        track(&repo, "one", "one").await;
        track(&repo, "two", "two").await;
        let picks = git(&repo, &["rev-list", "--reverse", "main..topic"])
            .await
            .unwrap();
        sh(&repo, &["checkout", "-q", "main"]);
        track(&repo, "upstream", "upstream").await;
        let hooks = root.join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        shell_script(
            &hooks.join("post-rewrite"),
            r#"#!/bin/sh
test "$1" = rebase || exit 0
root=$(git config --local magi.test-root) || exit 1
for name in picks heads; do
    cp "$(git rev-parse --git-path magi-rebase-$name)" "$root/$name" || exit 1
done
"#,
        );
        sh(&repo, &["config", "core.hooksPath", &path_arg(&hooks)]);
        let mut state = RunState::new(
            repo.clone(),
            "main".into(),
            base,
            "sync".into(),
            crate::config::Config::default(),
        );
        let queue = Queue::open();
        let mut task = Task::new("sync".into(), "sync".into(), repo.clone(), Source::Human);
        state.origin = Some(Origin::queue(&task.id));
        state.task_instruction = Some(task.instruction.clone());
        task.start(state.id.clone());
        queue.put(&mut task).unwrap();
        let work = root.join("scratch");
        rebase_prepare(&repo, &work, "topic").await.unwrap();
        let attempts = || std::fs::read_to_string(root.join("attempts")).unwrap();
        if persistent {
            std::fs::write(root.join("fault"), "").unwrap();
            // Neither the failed retry nor a restart can spend another slot.
            for _ in 0..2 {
                let error = rebase_prepared_with_exec(&mut state, &work, "topic", "main", &exec)
                    .await
                    .unwrap_err();
                assert!(error.is::<crate::repo_lock::ResourceBlocked>(), "{error:#}");
                state = RunState::load(&state.id).unwrap();
                let block = state.resource_block.as_ref().unwrap();
                assert_eq!(block.kind, SEQUENCER_INFRASTRUCTURE);
                assert!(
                    block.detail.contains("fixture recording exec failed"),
                    "{block:?}"
                );
                assert!(state.rebase_fixes.is_empty());
                assert_eq!(attempts().lines().collect::<Vec<_>>(), ["failed", "failed"]);
                assert!(rebase_in_progress(&work).await);
            }
            // A complete append reported as failed, a torn append, or an
            // edited todo cannot be repaired by retrying an exec.
            let heads_file = rebase_file(&work, "magi-rebase-heads").await.unwrap();
            let todo_file = rebase_file(&work, "rebase-merge/git-rebase-todo")
                .await
                .unwrap();
            let original = rev_parse(&repo, "topic").await.unwrap();
            let target = rev_parse(&repo, "main").await.unwrap();
            let claim =
                || claim_recording_retry(&repo, &work, "topic", &original, &target, Some(1), &exec);
            let head = rev_parse(&work, "HEAD").await.unwrap();
            for invalid in [format!("{head}\n"), head[..12].to_string()] {
                std::fs::write(&heads_file, invalid).unwrap();
                assert!(claim().await.is_err());
            }
            std::fs::write(&heads_file, "").unwrap();
            let todo = std::fs::read_to_string(&todo_file).unwrap();
            std::fs::write(&todo_file, format!("exec true\n{todo}")).unwrap();
            assert!(claim().await.is_err());
            std::fs::write(todo_file, todo).unwrap();
            std::fs::remove_file(root.join("fault")).unwrap();
            task.release_operator("resume", None);
            queue.put(&mut task).unwrap();
        }
        let result = rebase_prepared_with_exec(&mut state, &work, "topic", "main", &exec)
            .await
            .unwrap();
        assert_eq!(result, Rebased::Applied);
        assert!(state.rebase_fixes.is_empty());
        assert_eq!(attempts().lines().count(), if persistent { 4 } else { 3 });
        let heads = git(&repo, &["rev-list", "--reverse", "main..topic"])
            .await
            .unwrap();
        assert_eq!(heads.lines().count(), 2);
        assert_eq!(
            std::fs::read_to_string(root.join("picks")).unwrap().trim(),
            picks
        );
        assert_eq!(
            std::fs::read_to_string(root.join("heads")).unwrap().trim(),
            heads
        );
    }

    #[test]
    fn worktree_holder_is_read_from_the_porcelain_listing() {
        let listing = "worktree /repo\nHEAD aaa\nbranch refs/heads/main\n\n\
                       worktree /wt/cand-A\nHEAD bbb\nbranch refs/heads/magi/f82f/A\n\n\
                       worktree /wt/detached\nHEAD ccc\ndetached\n";
        assert_eq!(
            parse_worktree_holder(listing, "magi/f82f/A"),
            Some(PathBuf::from("/wt/cand-A"))
        );
        assert_eq!(parse_worktree_holder(listing, "magi/f82f"), None);
        assert_eq!(parse_worktree_holder(listing, "other"), None);
    }

    async fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        git(&repo, &["init", "-b", "main"]).await.unwrap();
        git(&repo, &["config", "user.name", "test"]).await.unwrap();
        git(&repo, &["config", "user.email", "test@example.com"])
            .await
            .unwrap();
        tokio::fs::write(repo.join("a.txt"), "one\n").await.unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "init"]).await.unwrap();
        (dir, repo)
    }

    #[tokio::test]
    async fn restore_to_removes_nested_repositories_inside_submodules() {
        let (_parent_dir, repo) = scratch().await;
        let (_source_dir, source) = scratch().await;
        sh(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &source.to_string_lossy(),
                "sub",
            ],
        );
        sh(&repo, &["commit", "-am", "add submodule"]);
        let pre = rev_parse(&repo, "HEAD").await.unwrap();
        let sub = repo.join("sub");
        sh(&sub, &["init", "nested"]);
        tokio::fs::write(sub.join("nested/rejected.txt"), "rejected\n")
            .await
            .unwrap();

        restore_to(&repo, &pre).await.unwrap();

        assert!(!sub.join("nested").exists());
        assert_eq!(rev_parse(&repo, "HEAD").await.unwrap(), pre);
        assert_eq!(
            rev_parse(&sub, "HEAD").await.unwrap(),
            rev_parse(&source, "HEAD").await.unwrap()
        );
        assert!(
            git(&repo, &["status", "--porcelain"])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_branch_rebases_onto_a_moved_base_and_says_when_it_cannot() {
        let (_g, repo) = scratch().await;

        // A side branch touching a different file: rebases cleanly.
        git(&repo, &["checkout", "-b", "side"]).await.unwrap();
        tokio::fs::write(repo.join("b.txt"), "side\n")
            .await
            .unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "side work"]).await.unwrap();

        // main moves under it, which is what a repository merging other
        // pull requests does to a competition that took two hours.
        git(&repo, &["checkout", "main"]).await.unwrap();
        tokio::fs::write(repo.join("c.txt"), "main\n")
            .await
            .unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "main moved"]).await.unwrap();

        let scratch_tree = repo.parent().unwrap().join("rebase-scratch");
        let clean = rebase_branch_in_temp(&repo, &scratch_tree, "side", "main")
            .await
            .unwrap();
        assert!(clean.is_none(), "a disjoint change rebases: {clean:?}");
        assert_eq!(
            commits_ahead(&repo, "main", "side").await.unwrap(),
            1,
            "one commit, replayed onto the new base"
        );
        assert!(
            !scratch_tree.exists(),
            "the throwaway worktree is not left behind"
        );

        // A real conflict: both sides edit the same line.
        git(&repo, &["checkout", "-b", "clash"]).await.unwrap();
        tokio::fs::write(repo.join("a.txt"), "clash\n")
            .await
            .unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "clash"]).await.unwrap();
        git(&repo, &["checkout", "main"]).await.unwrap();
        tokio::fs::write(repo.join("a.txt"), "main edit\n")
            .await
            .unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "main edit"]).await.unwrap();

        let before = rev_parse(&repo, "clash").await.unwrap();
        let why = rebase_branch_in_temp(&repo, &scratch_tree, "clash", "main")
            .await
            .unwrap()
            .expect("a same-line clash cannot be rebased silently");
        assert!(
            why.to_lowercase().contains("conflict"),
            "the reason is what git said, which is what a person needs: {why}"
        );
        assert_eq!(
            rev_parse(&repo, "clash").await.unwrap(),
            before,
            "a failed rebase leaves the branch exactly where it was"
        );
        assert!(!scratch_tree.exists(), "and cleans up after itself");
    }

    #[tokio::test]
    async fn merge_squash_folds_the_branch_into_one_commit_under_the_given_message() {
        let (_g, repo) = scratch().await;
        git(&repo, &["checkout", "-b", "side"]).await.unwrap();
        for name in ["b.txt", "c.txt"] {
            tokio::fs::write(repo.join(name), "side\n").await.unwrap();
            git(&repo, &["add", "-A"]).await.unwrap();
            git(
                &repo,
                &["commit", "-m", "magi: candidate A (uncommitted work)"],
            )
            .await
            .unwrap();
        }
        git(&repo, &["checkout", "main"]).await.unwrap();
        let before = rev_parse(&repo, "main").await.unwrap();

        let out = merge_squash(&repo, "side", "an explicit subject")
            .await
            .unwrap();
        assert!(out.ok(), "{}", out.stderr);
        assert_eq!(
            commits_ahead(&repo, &before, "main").await.unwrap(),
            1,
            "squash adds exactly one commit onto the tip, not one per candidate commit"
        );
        let subject = git(&repo, &["log", "-1", "--format=%s"]).await.unwrap();
        assert_eq!(
            subject, "an explicit subject",
            "the candidate's own placeholder subject must not survive: {subject}"
        );
    }

    #[tokio::test]
    async fn merge_ff_only_fast_forwards_a_branch_already_rebased_onto_the_tip() {
        let (_g, repo) = scratch().await;
        git(&repo, &["checkout", "-b", "side"]).await.unwrap();
        tokio::fs::write(repo.join("b.txt"), "side\n")
            .await
            .unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "side work"]).await.unwrap();
        git(&repo, &["checkout", "main"]).await.unwrap();

        let before = rev_parse(&repo, "side").await.unwrap();
        let out = merge_ff_only(&repo, "side").await.unwrap();
        assert!(out.ok(), "{}", out.stderr);
        assert_eq!(
            rev_parse(&repo, "main").await.unwrap(),
            before,
            "a fast-forward moves the base tip to the branch, no merge commit"
        );
    }

    #[tokio::test]
    async fn merge_ff_only_refuses_to_write_a_merge_commit() {
        let (_g, repo) = scratch().await;
        git(&repo, &["checkout", "-b", "side"]).await.unwrap();
        tokio::fs::write(repo.join("b.txt"), "side\n")
            .await
            .unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "side work"]).await.unwrap();

        // main diverges, so a fast-forward is no longer possible.
        git(&repo, &["checkout", "main"]).await.unwrap();
        tokio::fs::write(repo.join("c.txt"), "main\n")
            .await
            .unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "main moved"]).await.unwrap();

        let before = rev_parse(&repo, "main").await.unwrap();
        let out = merge_ff_only(&repo, "side").await.unwrap();
        assert!(!out.ok(), "a divergent branch cannot fast-forward");
        assert_eq!(
            rev_parse(&repo, "main").await.unwrap(),
            before,
            "a refused fast-forward must not touch main"
        );
    }

    #[tokio::test]
    async fn a_sibling_worktree_stays_stale_after_a_rebase_until_synced() {
        let (guard, repo) = scratch().await;

        // An attached worktree of an existing branch - the shape a winner's
        // worktree keeps in `graph::Runner`, not the detached checkouts used
        // for judges and reviewers.
        git(&repo, &["branch", "side"]).await.unwrap();
        let side_wt = guard.path().join("side-wt");
        git(
            &repo,
            &["worktree", "add", &side_wt.to_string_lossy(), "side"],
        )
        .await
        .unwrap();
        tokio::fs::write(side_wt.join("b.txt"), "candidate\n")
            .await
            .unwrap();
        git(&side_wt, &["add", "-A"]).await.unwrap();
        git(&side_wt, &["commit", "-m", "side work"]).await.unwrap();

        // main moves under it.
        git(&repo, &["checkout", "main"]).await.unwrap();
        tokio::fs::write(repo.join("c.txt"), "main\n")
            .await
            .unwrap();
        git(&repo, &["add", "-A"]).await.unwrap();
        git(&repo, &["commit", "-m", "main moved"]).await.unwrap();

        // Rebase from a throwaway worktree, never from `side_wt` itself.
        let scratch_tree = guard.path().join("rebase-scratch");
        let clean = rebase_branch_in_temp(&repo, &scratch_tree, "side", "main")
            .await
            .unwrap();
        assert!(clean.is_none());

        // `HEAD` in the sibling worktree already resolves to the rebased
        // commit - the ref is shared - but nothing has told its index or its
        // files, which still hold the pre-rebase checkout.
        assert_eq!(
            rev_parse(&side_wt, "HEAD").await.unwrap(),
            rev_parse(&repo, "side").await.unwrap(),
            "HEAD follows the moved ref"
        );
        assert!(
            !side_wt.join("c.txt").exists(),
            "stale until synced: main's new file has not reached this worktree's disk"
        );

        sync_to_head(&side_wt).await.unwrap();
        assert!(side_wt.join("c.txt").is_file(), "synced now");
        assert!(
            side_wt.join("b.txt").is_file(),
            "the worktree's own committed work survives the sync"
        );
        assert!(is_clean(&side_wt).await.unwrap());
    }

    #[tokio::test]
    async fn clean_repo_reports_clean_then_dirty() {
        let (_g, repo) = scratch().await;
        assert!(is_clean(&repo).await.unwrap());
        tokio::fs::write(repo.join("a.txt"), "two\n").await.unwrap();
        assert!(!is_clean(&repo).await.unwrap());
    }

    async fn track(repo: &Path, name: &str, body: &str) {
        let p = repo.join(name);
        if let Some(d) = p.parent() {
            tokio::fs::create_dir_all(d).await.unwrap();
        }
        tokio::fs::write(&p, body).await.unwrap();
        git(repo, &["add", name]).await.unwrap();
        git(
            repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@localhost",
                "commit",
                "-q",
                "-m",
                "seed",
            ],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rescue_withholds_a_foreign_lockfile() {
        let (_g, repo) = scratch().await;
        track(&repo, "web/bun.lock", "a\n").await;
        tokio::fs::write(repo.join("web/pnpm-lock.yaml"), "x\n")
            .await
            .unwrap();
        tokio::fs::write(repo.join("web/app.ts"), "real\n")
            .await
            .unwrap();

        let r = rescue_commit(&repo, "rescue").await.unwrap();
        assert!(r.committed);
        assert_eq!(
            r.withheld,
            [Stray {
                path: "web/pnpm-lock.yaml".to_owned(),
                manager: "pnpm".to_owned(),
                kept_by: "web/bun.lock".to_owned(),
            }]
        );
        let files = git(&repo, &["show", "--name-only", "--format=", "HEAD"])
            .await
            .unwrap();
        assert!(files.contains("web/app.ts"), "{files}");
        assert!(!files.contains("pnpm-lock"), "{files}");
        assert!(repo.join("web/pnpm-lock.yaml").is_file(), "not deleted");
    }

    #[tokio::test]
    async fn rescue_with_only_a_stray_commits_nothing() {
        let (_g, repo) = scratch().await;
        track(&repo, "bun.lock", "a\n").await;
        tokio::fs::write(repo.join("yarn.lock"), "x\n")
            .await
            .unwrap();
        let r = rescue_commit(&repo, "rescue").await.unwrap();
        assert!(!r.committed);
        assert_eq!(r.withheld.len(), 1);
    }

    #[tokio::test]
    async fn rescue_keeps_a_same_manager_lockfile_update() {
        let (_g, repo) = scratch().await;
        track(&repo, "bun.lock", "a\n").await;
        tokio::fs::write(repo.join("bun.lock"), "b\n")
            .await
            .unwrap();
        let r = rescue_commit(&repo, "rescue").await.unwrap();
        assert!(r.committed);
        assert!(r.withheld.is_empty());
        let files = git(&repo, &["show", "--name-only", "--format=", "HEAD"])
            .await
            .unwrap();
        assert_eq!(files, "bun.lock");
    }

    #[tokio::test]
    async fn rescue_keeps_the_first_lockfile_in_a_bare_directory() {
        let (_g, repo) = scratch().await;
        track(&repo, "other/bun.lock", "a\n").await;
        tokio::fs::create_dir_all(repo.join("web")).await.unwrap();
        tokio::fs::write(repo.join("web/package-lock.json"), "{}\n")
            .await
            .unwrap();
        let r = rescue_commit(&repo, "rescue").await.unwrap();
        assert!(r.committed);
        assert!(r.withheld.is_empty());
    }

    #[test]
    fn a_cargo_lock_is_foreign_only_without_a_cargo_toml() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(stray_lockfiles(&s(&["a/Cargo.lock"]), &s(&[])).len(), 1);
        assert!(stray_lockfiles(&s(&["a/Cargo.lock"]), &s(&["a/Cargo.toml"])).is_empty());
        assert!(stray_lockfiles(&s(&["a/Cargo.lock", "a/Cargo.toml"]), &s(&[])).is_empty());
        // A manifest in another directory does not count.
        assert_eq!(
            stray_lockfiles(&s(&["a/Cargo.lock"]), &s(&["Cargo.toml"])).len(),
            1
        );
    }

    #[tokio::test]
    async fn clean_removal_preserves_edits_while_scratch_removal_discards_them() {
        let (guard, repo) = scratch().await;
        let wt = guard.path().join("scratch-wt");
        worktree_add_detached(&repo, &wt, "HEAD").await.unwrap();
        tokio::fs::write(wt.join("built.txt"), "build output")
            .await
            .unwrap();
        assert!(!worktree_remove_clean(&repo, &wt).await.unwrap());
        assert!(wt.join("built.txt").exists());
        let listing = git(&repo, &["worktree", "list", "--porcelain"])
            .await
            .unwrap();
        let registered = listing
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(PathBuf::from)
            .find(|path| path.canonicalize().unwrap() == wt.canonicalize().unwrap())
            .expect("the refused removal must retain the worktree registration");
        assert!(worktree_remove(&repo, &wt).await.unwrap());
        assert!(!wt.exists());
        let listing = git(&repo, &["worktree", "list", "--porcelain"])
            .await
            .unwrap();
        assert!(!listing.lines().any(|line| {
            line.strip_prefix("worktree ")
                .is_some_and(|path| Path::new(path) == registered)
        }));
    }

    #[tokio::test]
    async fn worktree_lifecycle_and_diff() {
        let (guard, repo) = scratch().await;
        let base = rev_parse(&repo, "HEAD").await.unwrap();
        let wt = guard.path().join("wt-a");
        worktree_add_branch(&repo, &wt, "magi/test/a", &base)
            .await
            .unwrap();
        tokio::fs::write(wt.join("b.txt"), "candidate\n")
            .await
            .unwrap();

        assert!(commit_all(&wt, "candidate work").await.unwrap());
        assert!(!commit_all(&wt, "nothing left").await.unwrap());

        assert_eq!(commits_ahead(&wt, &base, "HEAD").await.unwrap(), 1);
        let patch = diff(&wt, &base, "HEAD").await.unwrap();
        assert!(patch.contains("b.txt"), "patch was: {patch}");
        assert_eq!(
            changed_files(&wt, &base, "HEAD").await.unwrap(),
            ["b.txt".to_owned()]
        );

        // The rescue commit must not carry the operator's identity.
        let author = git(&wt, &["log", "-1", "--format=%an <%ae>"])
            .await
            .unwrap();
        assert_eq!(author, "magi candidate <magi@localhost>");

        let head = rev_parse(&wt, "HEAD").await.unwrap();
        let prov = commit_provenance(&wt, &head).await.unwrap();
        assert_eq!(prov.commit, head);
        assert_eq!(prov.parents, vec![base.clone()]);
        assert_eq!(prov.author_name, NEUTRAL_IDENTITY_NAME);
        assert_eq!(prov.author_email, NEUTRAL_IDENTITY_EMAIL);
        assert_eq!(prov.committer_name, NEUTRAL_IDENTITY_NAME);
        assert_eq!(prov.committer_email, NEUTRAL_IDENTITY_EMAIL);
        assert_eq!(prov.message, "candidate work");

        assert!(worktree_remove(&repo, &wt).await.unwrap());
        assert!(branch_exists(&repo, "magi/test/a").await.unwrap());
        assert!(branch_delete(&repo, "magi/test/a").await.unwrap());
        assert!(!branch_exists(&repo, "magi/test/a").await.unwrap());
    }

    #[tokio::test]
    async fn commit_provenance_distinguishes_merge_commits_body_and_identities() {
        let (_guard, repo) = scratch().await;
        let base = rev_parse(&repo, "HEAD").await.unwrap();

        // Non-neutral author with neutral committer and extra body line.
        tokio::fs::write(repo.join("body.txt"), "one\n")
            .await
            .unwrap();
        git(&repo, &["add", "body.txt"]).await.unwrap();
        let out = tokio::process::Command::new("git")
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "Alice")
            .env("GIT_AUTHOR_EMAIL", "alice@example.com")
            .env("GIT_COMMITTER_NAME", NEUTRAL_IDENTITY_NAME)
            .env("GIT_COMMITTER_EMAIL", NEUTRAL_IDENTITY_EMAIL)
            .args(["commit", "--no-verify", "-m", "subject\n\nextra body"])
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        let extra = rev_parse(&repo, "HEAD").await.unwrap();
        let prov = commit_provenance(&repo, &extra).await.unwrap();
        assert_eq!(prov.parents, vec![base.clone()]);
        assert_eq!(prov.author_name, "Alice");
        assert_eq!(prov.author_email, "alice@example.com");
        assert_eq!(prov.committer_name, NEUTRAL_IDENTITY_NAME);
        assert_eq!(prov.committer_email, NEUTRAL_IDENTITY_EMAIL);
        assert_eq!(prov.message, "subject\n\nextra body");

        // Merge commit reports two parents.
        git(&repo, &["checkout", "-b", "side", &base])
            .await
            .unwrap();
        tokio::fs::write(repo.join("side.txt"), "two\n")
            .await
            .unwrap();
        assert!(commit_all(&repo, "side change").await.unwrap());
        let side = rev_parse(&repo, "HEAD").await.unwrap();
        git(&repo, &["checkout", "-"]).await.unwrap();
        let merge_out = git_raw(
            &repo,
            &[
                "-c",
                &format!("user.name={NEUTRAL_IDENTITY_NAME}"),
                "-c",
                &format!("user.email={NEUTRAL_IDENTITY_EMAIL}"),
                "merge",
                "--no-ff",
                "-m",
                "merge side",
                &side,
            ],
        )
        .await
        .unwrap();
        assert!(merge_out.ok(), "{}", merge_out.stderr);
        let merged = rev_parse(&repo, "HEAD").await.unwrap();
        let merged_prov = commit_provenance(&repo, &merged).await.unwrap();
        assert_eq!(merged_prov.parents, vec![extra, side]);
        assert_eq!(merged_prov.message, "merge side");
    }

    #[tokio::test]
    async fn worktree_scoped_hooks_path_does_not_leak_to_primary() {
        let (guard, repo) = scratch().await;
        let base = rev_parse(&repo, "HEAD").await.unwrap();
        let wt = guard.path().join("wt-h");
        worktree_add_branch(&repo, &wt, "magi/test/h", &base)
            .await
            .unwrap();
        let hooks = guard.path().join("hooks");
        tokio::fs::create_dir_all(&hooks).await.unwrap();
        git(&repo, &["config", "--local", HOOKS_PATH, "operator-hooks"])
            .await
            .unwrap();
        assert!(set_worktree_hooks_path(&wt, &hooks).await.is_err());
        assert!(enable_worktree_config(&repo).await.unwrap());
        assert!(set_worktree_hooks_path(&repo, &hooks).await.is_err());
        set_worktree_hooks_path(&wt, &hooks).await.unwrap();

        assert_eq!(
            git(&wt, &["config", "--get", HOOKS_PATH]).await.unwrap(),
            path_arg(&hooks)
        );
        assert_eq!(
            git(&repo, &["config", "--local", "--get-all", HOOKS_PATH])
                .await
                .unwrap(),
            "operator-hooks"
        );
        git(
            &wt,
            &["config", "--worktree", "--add", HOOKS_PATH, "other "],
        )
        .await
        .unwrap();
        assert!(set_worktree_hooks_path(&wt, &hooks).await.is_err());
        // Cleanup still works on dormant config.worktree after a restart.
        let file = linked_hooks_config(&wt).await.unwrap();
        disable_worktree_config(&repo).await.unwrap();
        clear_worktree_hooks_path(&wt, &hooks).await.unwrap();
        clear_worktree_hooks_path(&wt, &hooks).await.unwrap();
        assert_eq!(direct_hooks_values(&wt, &file).await.unwrap(), "other \0");
        // A resumed linked install does not prove ownership of shared config.
        git(
            &repo,
            &["config", "--local", "--add", HOOKS_PATH, &path_arg(&hooks)],
        )
        .await
        .unwrap();
        let shared = repo.join(".git/config").canonicalize().unwrap();
        assert_eq!(clear_hooks_in(&repo, &shared, &hooks).await.unwrap(), 0);
        assert_eq!(
            git(&repo, &["config", "--get-all", HOOKS_PATH])
                .await
                .unwrap(),
            format!("operator-hooks\n{}", path_arg(&hooks))
        );
    }

    #[tokio::test]
    async fn worktree_hooks_never_claim_a_preexisting_identical_value() {
        let (guard, repo) = scratch().await;
        let wt = guard.path().join("wt");
        worktree_add_detached(&repo, &wt, "HEAD").await.unwrap();
        enable_worktree_config(&repo).await.unwrap();
        let hooks = guard.path().join("hooks");
        begin_worktree_hooks(&hooks).unwrap();
        let file = linked_hooks_config(&wt).await.unwrap();
        let shared = repo.canonicalize().unwrap().join(".git/config");
        let value = path_arg(&hooks);
        // Config copied by Git at worktree creation, or deliberately set by
        // another tool: same literal as ours, but no installation receipt.
        git(&wt, &["config", "--worktree", HOOKS_PATH, &value])
            .await
            .unwrap();
        git(&wt, &["config", "--local", HOOKS_PATH, &value])
            .await
            .unwrap();
        for _ in 0..2 {
            set_worktree_hooks_path(&wt, &hooks).await.unwrap();
            clear_worktree_hooks_path(&wt, &hooks).await.unwrap();
            assert_eq!(clear_hooks_in(&repo, &shared, &hooks).await.unwrap(), 0);
            assert_eq!(
                direct_hooks_values(&wt, &file).await.unwrap(),
                format!("{value}\0")
            );
            assert_eq!(
                direct_hooks_values(&repo, &shared).await.unwrap(),
                format!("{value}\0")
            );
        }
        git(&wt, &["config", "--worktree", "--unset", HOOKS_PATH])
            .await
            .unwrap();
        set_worktree_hooks_path(&wt, &hooks).await.unwrap();
        set_worktree_hooks_path(&wt, &hooks).await.unwrap();
        assert_eq!(clear_hooks_in(&wt, &file, &hooks).await.unwrap(), 1);
        git(&wt, &["config", "--worktree", HOOKS_PATH, &value])
            .await
            .unwrap();
        assert_eq!(clear_hooks_in(&wt, &file, &hooks).await.unwrap(), 0);
        assert_eq!(
            direct_hooks_values(&wt, &file).await.unwrap(),
            format!("{value}\0")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worktree_hooks_refuse_config_redirected_to_shared_file() {
        let (guard, repo) = scratch().await;
        let wt = guard.path().join("wt");
        worktree_add_detached(&repo, &wt, "HEAD").await.unwrap();
        enable_worktree_config(&repo).await.unwrap();
        let file = linked_hooks_config(&wt).await.unwrap();
        let config = repo.join(".git/config");
        let original = std::fs::read(&config).unwrap();
        std::os::unix::fs::symlink(&config, file).unwrap();
        let hooks = guard.path().join("hooks");
        assert!(set_worktree_hooks_path(&wt, &hooks).await.is_err());
        assert!(clear_worktree_hooks_path(&wt, &hooks).await.is_err());
        assert_eq!(std::fs::read(config).unwrap(), original);
    }

    #[tokio::test]
    async fn worktree_hooks_run_when_the_hooks_dir_is_canonical() {
        let (guard, repo) = scratch().await;
        let base = rev_parse(&repo, "HEAD").await.unwrap();
        let wt = guard.path().join("wt-canon");
        worktree_add_branch(&repo, &wt, "magi/test/canon", &base)
            .await
            .unwrap();
        let hooks = guard.path().join("hooks with spaces");
        tokio::fs::create_dir_all(&hooks).await.unwrap();
        shell_script(
            &hooks.join("commit-msg"),
            &crate::blind::commit_msg_hook(&["private-marker".into()]),
        );
        git(&repo, &["config", "--local", HOOKS_PATH, "primary-hooks"])
            .await
            .unwrap();

        assert!(enable_worktree_config(&repo).await.unwrap());
        set_worktree_hooks_path(&wt, &hooks.canonicalize().unwrap())
            .await
            .unwrap();
        let actual = git(&wt, &["config", "--worktree", "--get", HOOKS_PATH])
            .await
            .unwrap();
        assert!(!actual.starts_with("//?/"), "{actual}");
        let commit = [
            "commit",
            "--allow-empty",
            "-qm",
            "original",
            "-m",
            "private-marker",
        ];
        git(&wt, &commit).await.unwrap();
        git(&repo, &commit).await.unwrap();
        assert_eq!(
            git(&wt, &["log", "-1", "--format=%B"]).await.unwrap(),
            "original"
        );
        assert_eq!(
            git(&repo, &["log", "-1", "--format=%B"]).await.unwrap(),
            "original\n\nprivate-marker"
        );
        clear_worktree_hooks_path(&wt, &hooks).await.unwrap();
        #[cfg(windows)]
        {
            // Simulate a run last written by a version without receipts.
            std::fs::remove_file(HookWrites::path(&hooks).unwrap()).unwrap();
            let legacy = hooks
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .replace('\\', "/");
            assert!(legacy.starts_with("//?/"));
            git(&wt, &["config", "--worktree", HOOKS_PATH, &legacy])
                .await
                .unwrap();
            clear_worktree_hooks_path(&wt, &hooks).await.unwrap();
            assert_eq!(
                git(&wt, &["config", "--worktree", "--get", HOOKS_PATH])
                    .await
                    .unwrap(),
                legacy
            );
            git(&wt, &["config", "--worktree", "--unset", HOOKS_PATH])
                .await
                .unwrap();
        }
        clear_worktree_hooks_path(&wt, &hooks).await.unwrap();
        assert!(
            !git_raw(&wt, &["config", "--worktree", "--get", HOOKS_PATH])
                .await
                .unwrap()
                .ok()
        );

        disable_worktree_config(&repo).await.unwrap();
    }

    #[tokio::test]
    async fn worktree_config_stays_on_while_a_sibling_run_still_holds_it() {
        let (_g, repo) = scratch().await;

        // The child exits before either release: the registry cannot depend
        // on its process (and the surviving owner can resume idempotently).
        let first = repo.join("first-run");
        let second = repo.join("second-run");
        acquire_worktree_config(&repo, &first).await.unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .quiet()
            .args([
                "--exact",
                "git::tests::worktree_config_child_acquire",
                "--ignored",
            ])
            .current_dir(&repo)
            .env("MAGI_TEST_CONFIG_OWNER", &second)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
        assert_eq!(worktree_config_owners(&repo.join(".git")).unwrap().len(), 2);
        acquire_worktree_config(&repo, &second).await.unwrap();

        let on = git(&repo, &["config", "--get", "extensions.worktreeConfig"])
            .await
            .unwrap();
        assert_eq!(on, "true");

        // The first run to finish releases its own reference. A plain
        // `disable_worktree_config` here is exactly the bug: it would turn
        // the setting off while the second run still depends on it.
        release_worktree_config(&repo, &first).await.unwrap();
        let still_on = git(&repo, &["config", "--get", "extensions.worktreeConfig"])
            .await
            .unwrap();
        assert_eq!(
            still_on, "true",
            "a sibling run's release must not disable the setting for the one still working"
        );

        // Only the last release actually turns it back off.
        release_worktree_config(&repo, &second).await.unwrap();
        let after = git_raw(&repo, &["config", "--get", "extensions.worktreeConfig"])
            .await
            .unwrap();
        assert!(
            !after.ok(),
            "the last release must turn the setting back off: {after:?}"
        );
    }

    #[tokio::test]
    #[ignore = "spawned by worktree_config_stays_on_while_a_sibling_run_still_holds_it"]
    async fn worktree_config_child_acquire() {
        let Some(owner) = std::env::var_os("MAGI_TEST_CONFIG_OWNER") else {
            return;
        };
        acquire_worktree_config(&std::env::current_dir().unwrap(), Path::new(&owner))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn worktree_config_already_on_before_magi_touched_it_is_left_alone() {
        let (_g, repo) = scratch().await;
        git(&repo, &["config", "extensions.worktreeConfig", "true"])
            .await
            .unwrap();

        // magi did not turn this on, so even after every acquire is released,
        // it must not turn it off - that is what a bare `enable_worktree_config`
        // already promised for the single-run case, and the ref-counted
        // version must keep that promise.
        acquire_worktree_config(&repo, &repo).await.unwrap();
        release_worktree_config(&repo, &repo).await.unwrap();

        let still_on = git(&repo, &["config", "--get", "extensions.worktreeConfig"])
            .await
            .unwrap();
        assert_eq!(still_on, "true");
    }

    #[tokio::test]
    async fn local_exclude_is_idempotent() {
        let (_g, repo) = scratch().await;
        local_exclude(&repo, "/.magi/").await.unwrap();
        local_exclude(&repo, "/.magi/").await.unwrap();
        let path = repo.join(".git/info/exclude");
        let body = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(body.matches("/.magi/").count(), 1);
    }

    fn sh(cwd: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .quiet()
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A checkout whose `origin` is a local bare repository holding `trunk`,
    /// with `origin/HEAD` unset (as after `git remote add` + push).
    async fn with_remote() -> (tempfile::TempDir, PathBuf) {
        let (g, repo) = scratch().await;
        let bare = g.path().join("bare.git");
        sh(g.path(), &["init", "--bare", "-b", "trunk", "bare.git"]);
        sh(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
        sh(&repo, &["push", "origin", "HEAD:refs/heads/trunk"]);
        sh(&repo, &["fetch", "origin"]);
        (g, repo)
    }

    #[test]
    fn remote_head_branch_strips_only_the_matching_remote() {
        assert_eq!(
            remote_head_branch("origin", "refs/remotes/origin/main\n").as_deref(),
            Some("main")
        );
        assert_eq!(remote_head_branch("up", "refs/remotes/origin/main"), None);
        assert_eq!(remote_head_branch("origin", "refs/remotes/origin/"), None);
    }

    #[tokio::test]
    async fn merge_base_branch_reads_origin_head_when_present() {
        let (_g, repo) = with_remote().await;
        sh(&repo, &["remote", "set-head", "origin", "trunk"]);
        assert_eq!(
            merge_base_branch(&repo, "origin", None).await.unwrap(),
            "trunk"
        );
    }

    #[tokio::test]
    async fn merge_base_branch_recovers_a_missing_origin_head() {
        let (_g, repo) = with_remote().await;
        // Newer git sets it on fetch; make the precondition true everywhere.
        sh(&repo, &["remote", "set-head", "origin", "-d"]);
        let head = git_raw(
            &repo,
            &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
        )
        .await
        .unwrap();
        assert!(!head.ok(), "precondition: no origin/HEAD");
        assert_eq!(
            merge_base_branch(&repo, "origin", None).await.unwrap(),
            "trunk"
        );
    }

    #[tokio::test]
    async fn merge_base_branch_errors_without_a_remote_and_never_uses_head() {
        let (_g, repo) = scratch().await;
        let err = merge_base_branch(&repo, "origin", None).await.unwrap_err();
        assert!(format!("{err:#}").contains("[merge] base"), "{err:#}");
    }

    #[tokio::test]
    async fn merge_base_branch_prefers_the_explicit_base() {
        let (_g, repo) = with_remote().await;
        assert_eq!(
            merge_base_branch(&repo, "origin", Some("release"))
                .await
                .unwrap(),
            "release"
        );
    }

    #[tokio::test]
    async fn merge_base_branch_names_an_unfetched_default_branch() {
        // A remote added after the fact, never fetched: no tracking refs, so
        // `set-head -a` cannot work, but the remote's own HEAD still names it.
        let (g, repo) = scratch().await;
        let bare = g.path().join("bare.git");
        sh(g.path(), &["init", "--bare", "-b", "trunk", "bare.git"]);
        sh(
            &repo,
            &["push", &bare.to_string_lossy(), "HEAD:refs/heads/trunk"],
        );
        sh(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
        assert!(!rev_exists(&repo, "refs/remotes/origin/trunk").await);
        assert_eq!(
            merge_base_branch(&repo, "origin", None).await.unwrap(),
            "trunk"
        );
    }

    #[test]
    fn symref_branch_reads_ls_remote_output() {
        assert_eq!(
            symref_branch("ref: refs/heads/main\tHEAD\nabc\tHEAD\n").as_deref(),
            Some("main")
        );
        assert_eq!(symref_branch("abc\tHEAD\n"), None);
    }
}
