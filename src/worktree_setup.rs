//! `[worktree] setup`: what a fresh worktree needs beyond its tracked files.
//!
//! magi makes its worktrees with plain `git worktree add`, so a `.env` or a
//! one-off bootstrap that `renri add` would have produced is missing. Each
//! step runs in order, right after the worktree exists and before any agent
//! or verify command touches it. A failing step fails that worktree with the
//! step and its output; nothing here is ever swallowed.
//!
//! Three rules keep the competition honest:
//!
//! - **Blindness.** `MAGI_RUN` / `MAGI_NODE` are removed from a command's
//!   environment, and nothing seat- or agent-shaped is exported.
//! - **Products are not work.** Every path the steps leave untracked is
//!   recorded in the worktree's own git dir ([`RECORD`]) and hidden from `git
//!   add -A` by a per-worktree `core.excludesFile`; [`withheld_paths`] is the
//!   second line, used by the rescue commits.
//! - **Setup does not edit tracked files.** One that does fails the worktree,
//!   which also stops a `kata apply`-shaped step: every candidate would carry
//!   the same diff.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::{Config, SetupStep};
use crate::git;
use crate::proc::Quiet as _;

/// File in the worktree's git dir listing the setup products, NUL-separated.
pub const RECORD: &str = "magi-setup-paths";
/// Per-worktree exclude file `core.excludesFile` points at.
const EXCLUDE: &str = "magi-setup-exclude";
/// Output kept in an error message.
const TAIL: usize = 4000;

/// Run `cfg.worktree.setup` in `wt`, a worktree of `repo` (the primary checkout).
///
/// A no-op for the default empty list. Idempotent, since a reviewer's worktree
/// is wiped and set up again every round.
pub async fn prepare(cfg: &Config, repo: &Path, wt: &Path) -> Result<()> {
    let owner = crate::writer_intent::resolve(wt)?;
    prepare_with(
        cfg,
        repo,
        wt,
        crate::build_target::Coordination::Acquire,
        owner.as_ref().map(|s| s.scope().run_dir),
    )
    .await
}

pub(crate) async fn prepare_with(
    cfg: &Config,
    repo: &Path,
    wt: &Path,
    coordination: crate::build_target::Coordination<'_>,
    run_dir: Option<&Path>,
) -> Result<()> {
    let steps = &cfg.worktree.setup;
    if steps.is_empty() {
        return Ok(());
    }
    let total = steps.len();
    let shell = steps
        .iter()
        .any(|step| step.run.is_some())
        .then(|| cfg.shell());
    // Reserve once, before even a copy step. AdmissionDiskWait must prove
    // that no setup step has run, so a caller can safely retry from scratch.
    let build = if let Some(shell) = &shell
        && crate::build_target::isolated(cfg)
    {
        crate::build_target::command::check_shell(shell)?;
        // Every setup command must fit the isolated grammar, as each did at
        // its own step before admission moved up here. Checked for all of
        // them first, so an unsupported one stops setup before anything ran.
        for (i, step) in steps.iter().enumerate() {
            if let Some(command) = &step.run {
                crate::build_target::command::plan(command).with_context(|| {
                    format!(
                        "worktree setup step {}/{total} ({}) failed",
                        i + 1,
                        step.describe()
                    )
                })?;
            }
        }
        let build = crate::build_target::Operation::admit(cfg, wt, "", "setup", coordination)
            .await
            .context("worktree setup admission")?;
        Some(build)
    } else {
        None
    };
    let mut copied: Vec<String> = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let n = i + 1;
        let what = step.describe();
        match (&step.copy, &step.run) {
            (Some(spec), None) => {
                let made = copy_step(repo, wt, spec, step.optional)
                    .await
                    .with_context(|| format!("worktree setup step {n}/{total} ({what}) failed"))?;
                copied.extend(made);
            }
            (None, Some(command)) => {
                let secs = step
                    .timeout_secs
                    .unwrap_or_else(|| cfg.graph.verify_timeout());
                let shell = shell.as_deref().expect("setup command has a shell");
                let timeout = Duration::from_secs(secs);
                let (lease, outputs, target) = if let Some(build) = &build {
                    let mut outputs: Vec<_> = build
                        .outputs
                        .iter()
                        .map(crate::retention::OutputLease::duplicate)
                        .collect();
                    outputs.extend(crate::retention::OutputLease::borrow(wt)?);
                    (
                        build
                            .lease
                            .as_ref()
                            .map(crate::repo_lock::SeatLease::share_operation),
                        outputs,
                        Some((build.target.as_path(), cfg.disk.min_free_bytes)),
                    )
                } else {
                    #[cfg(windows)]
                    let outputs = crate::retention::OutputLease::borrow(wt)?
                        .into_iter()
                        .collect();
                    #[cfg(not(windows))]
                    let outputs = Vec::new();
                    (None, outputs, None)
                };
                let result = run_command(
                    shell, command, wt, timeout, lease, outputs, false, target, run_dir,
                )
                .await;
                result
                    .with_context(|| format!("worktree setup step {n}/{total} ({what}) failed"))?;
            }
            _ => bail!("worktree setup step {n}/{total} must set exactly one of copy / run"),
        }
    }
    seal(wt, &copied).await.context("worktree setup")
}

/// `src -> dst`, or just `path` for the same path on both sides.
fn split_copy(spec: &str) -> (&str, &str) {
    match spec.split_once("->") {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (spec.trim(), spec.trim()),
    }
}

/// Is `p` a path that stays inside the worktree, and out of `.git`?
pub fn valid_destination(p: &str) -> Result<()> {
    if p.is_empty() {
        bail!("destination is empty");
    }
    let path = Path::new(p);
    if path.is_absolute() || p.starts_with('/') || p.starts_with('\\') || p.contains(':') {
        bail!("destination `{p}` must be relative to the worktree");
    }
    let mut first = true;
    for c in path.components() {
        match c {
            Component::Normal(s) => {
                if first && s.eq_ignore_ascii_case(".git") {
                    bail!("destination `{p}` is inside .git");
                }
                first = false;
            }
            Component::CurDir => {}
            _ => bail!("destination `{p}` must not contain `..`"),
        }
    }
    Ok(())
}

/// Validate a `copy` spec at load time.
pub fn validate_copy(spec: &str) -> Result<()> {
    let (src, dst) = split_copy(spec);
    if src.is_empty() {
        bail!("copy `{spec}` has no source");
    }
    valid_destination(dst)
}

/// Returns the destination when this call created it.
async fn copy_step(repo: &Path, wt: &Path, spec: &str, optional: bool) -> Result<Option<String>> {
    let (src, dst) = split_copy(spec);
    validate_copy(spec)?;
    let src_path = if Path::new(src).is_absolute() {
        PathBuf::from(src)
    } else {
        repo.join(src)
    };
    let dst_path = wt.join(dst);
    // A destination reached through a symlink could land outside the worktree.
    let mut probe = wt.to_path_buf();
    for c in Path::new(dst).components() {
        if let Component::Normal(s) = c {
            probe.push(s);
            if let Ok(meta) = tokio::fs::symlink_metadata(&probe).await
                && meta.file_type().is_symlink()
            {
                bail!("destination `{dst}` goes through a symlink");
            }
        }
    }
    let data = match tokio::fs::read(&src_path).await {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && optional => return Ok(None),
        Err(e) => bail!("cannot read source {}: {e}", src_path.display()),
    };
    if let Some(parent) = dst_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create {}", parent.display()))?;
    }
    // `create_new`: an existing file in the worktree wins, never overwritten.
    use tokio::io::AsyncWriteExt as _;
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dst_path)
        .await
    {
        Ok(mut f) => {
            f.write_all(&data).await?;
            f.flush().await?;
            #[cfg(unix)]
            if let Ok(meta) = tokio::fs::metadata(&src_path).await {
                tokio::fs::set_permissions(&dst_path, meta.permissions())
                    .await
                    .ok();
            }
            Ok(Some(dst.trim_start_matches("./").to_owned()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => bail!("cannot create {}: {e}", dst_path.display()),
    }
}

fn tail(s: &str) -> &str {
    let s = s.trim();
    if s.len() <= TAIL {
        return s;
    }
    let mut at = s.len() - TAIL;
    while !s.is_char_boundary(at) {
        at += 1;
    }
    &s[at..]
}

/// Shared contained shell runner for setup and pre-clean commands.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_command(
    shell: &[String],
    command: &str,
    wt: &Path,
    timeout: Duration,
    lease: Option<crate::repo_lock::SeatLease>,
    outputs: Vec<crate::retention::OutputLease>,
    pre_clean: bool,
    target: Option<(&Path, u64)>,
    run_dir: Option<&Path>,
) -> Result<()> {
    let plan = target
        .map(|_| crate::build_target::command::plan(command))
        .transpose()?;
    let script = plan.as_ref().map_or(command, |plan| plan.script);
    let dir = match plan.as_ref().and_then(|plan| plan.dir.as_deref()) {
        Some(dir) => crate::build_target::command::resolve_dir(wt, dir)?,
        None => wt.to_owned(),
    };
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let log = std::env::temp_dir().join(format!(
        "magi-setup-{}-{}.out",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if pre_clean {
        tracing::info!(cwd = %wt.display(), output = %log.display(), command, "pre-clean command output (retained on interruption)");
    }
    let out = std::fs::File::create(&log).context("create output file")?;
    let err = out.try_clone()?;
    let mut cmd = tokio::process::Command::new(&shell[0]);
    cmd.quiet();
    cmd.args(&shell[1..])
        .arg(script)
        .current_dir(&dir)
        .env_remove("MAGI_RUN")
        .env_remove("MAGI_NODE")
        .env_remove(crate::build_id::EXPECT_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .kill_on_drop(true);
    crate::chat_control::bridge::clear_environment(&mut cmd);
    if pre_clean {
        cmd.env("MAGI_PRE_CLEAN_ACTIVE", "1");
        for key in crate::worker::INVOCATION_ENV {
            cmd.env_remove(key);
        }
    }
    crate::incremental::configure(&mut cmd, wt)?;
    let spawn = if let Some((target, _)) = target {
        crate::build_target::command::configure(&mut cmd, target)?;
        crate::seat_process::Running::spawn_build
    } else {
        crate::build_target::command::clear(&mut cmd)?;
        crate::seat_process::Running::spawn_operation
    };
    let scope = run_dir.map(|run_dir| crate::writer_intent::WriterScope {
        run_dir,
        worktree: wt,
    });
    let mut running = spawn(cmd, lease, outputs, scope)
        .with_context(|| format!("spawn `{}` for `{command}`", shell[0]))?;
    let pressure = async {
        match target {
            Some((target, floor)) => {
                crate::retention::emergency(vec![wt.to_owned(), target.to_owned()], floor, true)
                    .await
            }
            None => std::future::pending().await,
        }
    };
    let waited = tokio::select! {
        waited = tokio::time::timeout(timeout, running.child().wait()) => waited,
        reason = pressure => {
            running.finish().await;
            std::fs::remove_file(&log).ok();
            return Err(crate::repo_lock::ResourceBlocked(reason).into());
        }
    };
    // Compiler wrappers supervise their own process groups. Join cleanup of
    // the entire setup tree before returning, on success as well as timeout.
    // Cancellation transfers the same ownership to Running's cleanup thread.
    running.finish().await;
    let body = || {
        use std::io::{Read, Seek, SeekFrom};
        let mut bytes = Vec::new();
        if let Ok(mut f) = std::fs::File::open(&log) {
            let _ = f.seek(SeekFrom::End(-(TAIL as i64)));
            let _ = f.take(TAIL as u64).read_to_end(&mut bytes);
        }
        tail(&String::from_utf8_lossy(&bytes)).to_owned()
    };
    let result = match waited {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(anyhow::anyhow!(
            "`{command}` exited with {status}\n{}",
            body()
        )),
        Ok(Err(e)) => Err(anyhow::anyhow!("`{command}` could not be awaited: {e}")),
        Err(_) => Err(anyhow::anyhow!(
            "`{command}` timed out after {}s\n{}",
            timeout.as_secs(),
            body()
        )),
    };
    std::fs::remove_file(&log).ok();
    result
}

async fn git_dir(wt: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(
        git::git(wt, &["rev-parse", "--absolute-git-dir"])
            .await?
            .trim(),
    ))
}

/// Paths a worktree's setup recorded, relative to it. Empty when none.
pub async fn withheld_paths(wt: &Path) -> Vec<String> {
    let Ok(dir) = git_dir(wt).await else {
        return Vec::new();
    };
    let Ok(raw) = tokio::fs::read(dir.join(RECORD)).await else {
        return Vec::new();
    };
    raw.split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect()
}

/// Unstage whatever setup produced, so a rescue commit never carries it.
pub async fn unstage_products(wt: &Path) -> Result<()> {
    let paths = withheld_paths(wt).await;
    if paths.is_empty() {
        return Ok(());
    }
    let mut args = vec!["reset", "-q", "--"];
    args.extend(paths.iter().map(String::as_str));
    git::git(wt, &args).await.map(|_| ())
}

/// After the steps: refuse tracked edits, record the untracked products and
/// hide them from `git add`.
async fn seal(wt: &Path, copied: &[String]) -> Result<()> {
    let tracked = git::git(wt, &["diff", "--name-only", "HEAD"]).await?;
    if !tracked.trim().is_empty() {
        bail!(
            "setup must not change tracked files (every seat would carry the same diff), \
             but it changed:\n{}",
            tail(&tracked)
        );
    }
    let out = git::git(wt, &["ls-files", "-z", "--others", "--exclude-standard"]).await?;
    let mut paths: Vec<String> = withheld_paths(wt).await;
    // Copied files are recorded even when `.gitignore` hides them from
    // `--exclude-standard`: a later `git add -f` or an edited ignore rule must
    // still not carry them into a commit.
    for p in copied
        .iter()
        .map(String::as_str)
        .chain(out.split('\0').filter(|p| !p.is_empty()))
    {
        if !paths.iter().any(|q| q == p) {
            paths.push(p.to_owned());
        }
    }
    if paths.is_empty() {
        return Ok(());
    }
    let dir = git_dir(wt).await?;
    let mut raw = Vec::new();
    for p in &paths {
        raw.extend_from_slice(p.as_bytes());
        raw.push(0);
    }
    tokio::fs::write(dir.join(RECORD), raw).await?;
    hide(wt, &dir, &paths).await
}

fn exclude_line(p: &str) -> String {
    let mut s = String::from("/");
    for c in p.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\' | '#' | '!' | ' ') {
            s.push('\\');
        }
        s.push(c);
    }
    s
}

/// Point this worktree's `core.excludesFile` at its products, keeping the
/// user's own excludes. Needs `extensions.worktreeConfig`, which the caller
/// takes with `git::acquire_worktree_config`; without it `--worktree` would
/// write the shared config and change the operator's checkout, so that is a
/// loud failure, never a fallback.
async fn hide(wt: &Path, dir: &Path, paths: &[String]) -> Result<()> {
    let ext = git::git_raw(wt, &["config", "--get", "extensions.worktreeConfig"]).await?;
    if !(ext.ok() && ext.stdout.trim() == "true") {
        bail!(
            "setup left untracked files ({}) but extensions.worktreeConfig is off, so they \
             cannot be hidden from `git add` per worktree",
            paths.join(", ")
        );
    }
    let file = dir.join(EXCLUDE);
    let file_s = file.to_string_lossy().replace('\\', "/");
    let current = git::git_raw(wt, &["config", "--get", "core.excludesFile"])
        .await
        .ok()
        .filter(|o| o.ok())
        .map(|o| o.stdout.trim().to_owned())
        .filter(|s| !s.is_empty());
    let mut body = match current {
        Some(c) if c == file_s => std::fs::read_to_string(&file).unwrap_or_default(),
        Some(c) => {
            let c = match c.strip_prefix("~/") {
                Some(rest) => std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(rest))
                    .unwrap_or_else(|| PathBuf::from(&c)),
                None => PathBuf::from(&c),
            };
            std::fs::read_to_string(c).unwrap_or_default()
        }
        None => String::new(),
    };
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    for p in paths {
        let line = exclude_line(p);
        if !body.lines().any(|l| l == line) {
            body.push_str(&line);
            body.push('\n');
        }
    }
    std::fs::write(&file, body).with_context(|| format!("write {}", file.display()))?;
    git::git(wt, &["config", "--worktree", "core.excludesFile", &file_s])
        .await
        .map(|_| ())
}

impl SetupStep {
    /// One-line description for errors.
    pub fn describe(&self) -> String {
        match (&self.copy, &self.run) {
            (Some(c), _) => format!("copy {c}"),
            (_, Some(r)) => format!("run {r}"),
            _ => "empty".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SetupStep;

    fn copy(spec: &str) -> SetupStep {
        SetupStep {
            copy: Some(spec.to_owned()),
            ..Default::default()
        }
    }

    fn run(cmd: &str) -> SetupStep {
        SetupStep {
            run: Some(cmd.to_owned()),
            ..Default::default()
        }
    }

    fn cfg(steps: Vec<SetupStep>) -> Config {
        let mut c = Config::default();
        c.worktree.setup = steps;
        c.verify.shell = Some(vec!["sh".to_owned(), "-c".to_owned()]);
        c
    }

    /// A repository with one commit and a detached linked worktree.
    async fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.name", "t"],
            vec!["config", "user.email", "t@example.com"],
        ] {
            git::git(&repo, &args).await.unwrap();
        }
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git::git(&repo, &["add", "-A"]).await.unwrap();
        git::git(&repo, &["commit", "-m", "init"]).await.unwrap();
        let wt = tmp.path().join("wt");
        git::worktree_add_detached(&repo, &wt, "HEAD")
            .await
            .unwrap();
        // What `prep` and the other callers take before setup runs.
        git::acquire_worktree_config(&repo).await.unwrap();
        (tmp, repo, wt)
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn shared_setup_refuses_to_run_with_outputs_exclusively_leased() {
        let (_tmp, repo, wt) = scratch().await;
        let config = cfg(vec![run("touch setup-completed")]);
        let exclusive = crate::retention::OutputLease::take(&wt, true).unwrap();
        let error = prepare(&config, &repo, &wt).await.unwrap_err();
        assert!(error.is::<crate::retention::OutputsInUse>(), "{error:#}");
        assert!(!wt.join("setup-completed").exists());
        drop(exclusive);
        prepare(&config, &repo, &wt).await.unwrap();
        assert!(wt.join("setup-completed").is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_setup_runs_under_the_existing_repository_operation() {
        crate::run::pin_test_home();
        let (_tmp, repo, wt) = scratch().await;
        let mut config = cfg(vec![run("touch setup-completed")]);
        config.verify.build_cache = crate::config::BuildCache::Isolated;
        config.disk.min_free_bytes = 0;
        config.coordination = Some(crate::config::Coordination {
            contract_file: "fixture-contract".into(),
            contract_token: "fixture-v1".into(),
            lock_file: "fixture-lock".into(),
        });
        std::fs::write(repo.join(".git/fixture-contract"), "fixture-v1").unwrap();
        let wait = crate::repo_lock::WaitPolicy::new(Duration::from_secs(3), || false);
        let repository =
            crate::repo_lock::SeatLease::operation_with(&repo, config.coordination.as_ref(), &wait)
                .await
                .unwrap()
                .unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            prepare_with(
                &config,
                &repo,
                &wt,
                crate::build_target::Coordination::Held(Some(&repository)),
                None,
            ),
        )
        .await
        .expect("setup must not wait for its own repository operation")
        .unwrap();
        assert!(wt.join("setup-completed").is_file());
    }

    #[tokio::test]
    async fn isolated_setup_reports_disk_admission_without_starting_the_command() {
        crate::run::pin_test_home();
        let (_tmp, repo, wt) = scratch().await;
        let mut config = cfg(vec![run("touch setup-completed")]);
        config.verify.build_cache = crate::config::BuildCache::Isolated;
        config.disk.min_free_bytes = u64::MAX;
        let error = prepare(&config, &repo, &wt).await.unwrap_err();
        assert!(
            error.is::<crate::build_target::AdmissionDiskWait>(),
            "{error:#}"
        );
        assert!(error.is::<crate::repo_lock::ResourceBlocked>(), "{error:#}");
        assert!(!wt.join("setup-completed").exists());
    }

    #[tokio::test]
    async fn default_is_a_no_op() {
        let (_t, repo, wt) = scratch().await;
        prepare(&Config::default(), &repo, &wt).await.unwrap();
        assert!(withheld_paths(&wt).await.is_empty());
    }

    #[tokio::test]
    async fn copy_then_run_in_order() {
        let (_t, repo, wt) = scratch().await;
        std::fs::write(repo.join(".env.example"), "KEY=1\n").unwrap();
        let c = cfg(vec![
            copy(".env.example -> .env"),
            run("cat .env > seen.txt && echo ran >> seen.txt"),
        ]);
        prepare(&c, &repo, &wt).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("seen.txt")).unwrap(),
            "KEY=1\nran\n"
        );
        let mut got = withheld_paths(&wt).await;
        got.sort();
        assert_eq!(got, [".env", "seen.txt"]);
    }

    #[tokio::test]
    async fn a_failing_step_stops_and_names_step_and_output() {
        let (_t, repo, wt) = scratch().await;
        let c = cfg(vec![run("echo boom >&2; exit 3"), run("touch after.txt")]);
        let err = format!("{:#}", prepare(&c, &repo, &wt).await.unwrap_err());
        assert!(err.contains("step 1/2"), "{err}");
        assert!(err.contains("boom"), "{err}");
        assert!(!wt.join("after.txt").exists());
    }

    #[tokio::test]
    async fn a_timeout_keeps_the_partial_output() {
        let (_t, repo, wt) = scratch().await;
        let mut step = run("echo partial; sleep 30");
        step.timeout_secs = Some(1);
        let err = format!(
            "{:#}",
            prepare(&cfg(vec![step]), &repo, &wt).await.unwrap_err()
        );
        assert!(err.contains("timed out"), "{err}");
        assert!(err.contains("partial"), "{err}");
    }

    #[tokio::test]
    async fn copy_never_overwrites() {
        let (_t, repo, wt) = scratch().await;
        std::fs::write(repo.join("src.txt"), "new\n").unwrap();
        std::fs::write(wt.join("dst.txt"), "mine\n").unwrap();
        prepare(&cfg(vec![copy("src.txt -> dst.txt")]), &repo, &wt)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("dst.txt")).unwrap(),
            "mine\n"
        );
    }

    #[tokio::test]
    async fn a_missing_source_is_an_error_unless_optional() {
        let (_t, repo, wt) = scratch().await;
        let err = format!(
            "{:#}",
            prepare(&cfg(vec![copy("nope")]), &repo, &wt)
                .await
                .unwrap_err()
        );
        assert!(err.contains("step 1/1") && err.contains("nope"), "{err}");
        let mut opt = copy("nope");
        opt.optional = true;
        prepare(&cfg(vec![opt]), &repo, &wt).await.unwrap();
        assert!(!wt.join("nope").exists());
    }

    #[tokio::test]
    async fn setup_may_not_edit_tracked_files() {
        let (_t, repo, wt) = scratch().await;
        let err = format!(
            "{:#}",
            prepare(&cfg(vec![run("echo x >> a.txt")]), &repo, &wt)
                .await
                .unwrap_err()
        );
        assert!(err.contains("tracked") && err.contains("a.txt"), "{err}");
    }

    #[tokio::test]
    async fn the_command_does_not_see_the_run_identity() {
        let (_t, repo, wt) = scratch().await;
        // Safe in a unit test: only this process reads them, via the child.
        unsafe {
            std::env::set_var("MAGI_RUN", "r1");
            std::env::set_var("MAGI_NODE", "n1");
        }
        prepare(
            &cfg(vec![run("echo \"[$MAGI_RUN][$MAGI_NODE]\" > ids.txt")]),
            &repo,
            &wt,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("ids.txt")).unwrap(),
            "[][]\n"
        );
    }

    #[tokio::test]
    async fn products_are_kept_out_of_both_commit_paths() {
        let (_t, repo, wt) = scratch().await;
        std::fs::write(repo.join("secret"), "s\n").unwrap();
        prepare(&cfg(vec![copy("secret")]), &repo, &wt)
            .await
            .unwrap();

        // Hidden from the agent's own `git add -A` ...
        git::git(&wt, &["add", "-A"]).await.unwrap();
        assert!(
            git::git(&wt, &["diff", "--cached", "--name-only"])
                .await
                .unwrap()
                .is_empty()
        );

        // ... and a rescue with only the product commits nothing.
        assert!(!git::commit_all(&wt, "rescue").await.unwrap());
        let r = git::rescue_commit(&wt, "rescue").await.unwrap();
        assert!(!r.committed);

        // Real work beside it is committed, the product is not.
        std::fs::write(wt.join("work.txt"), "w\n").unwrap();
        assert!(git::commit_all(&wt, "rescue").await.unwrap());
        let files = git::git(&wt, &["show", "--name-only", "--format=", "HEAD"])
            .await
            .unwrap();
        assert_eq!(files.trim(), "work.txt");
    }

    #[tokio::test]
    async fn products_without_worktree_config_fail_loudly_and_leave_shared_config_alone() {
        let (_t, repo, wt) = scratch().await;
        git::release_worktree_config(&repo).await.unwrap();
        std::fs::write(repo.join("secret"), "s\n").unwrap();
        let err = format!(
            "{:#}",
            prepare(&cfg(vec![copy("secret")]), &repo, &wt)
                .await
                .unwrap_err()
        );
        assert!(err.contains("worktreeConfig"), "{err}");
        let shared = git::git_raw(&repo, &["config", "--get", "core.excludesFile"])
            .await
            .unwrap();
        assert!(!shared.ok(), "shared config was written: {}", shared.stdout);
    }

    #[tokio::test]
    async fn an_ignored_copy_is_still_withheld_from_commits() {
        let (_t, repo, wt) = scratch().await;
        std::fs::write(wt.join(".gitignore"), ".env\n").unwrap();
        git::git(&wt, &["add", ".gitignore"]).await.unwrap();
        git::git(&wt, &["commit", "-m", "ignore"]).await.unwrap();
        std::fs::write(repo.join(".env"), "s\n").unwrap();
        prepare(&cfg(vec![copy(".env")]), &repo, &wt).await.unwrap();
        assert_eq!(withheld_paths(&wt).await, [".env"]);
        // The agent force-adds it, then magi rescues.
        git::git(&wt, &["add", "-f", ".env"]).await.unwrap();
        std::fs::write(wt.join("work.txt"), "w\n").unwrap();
        assert!(git::commit_all(&wt, "rescue").await.unwrap());
        let files = git::git(&wt, &["show", "--name-only", "--format=", "HEAD"])
            .await
            .unwrap();
        assert_eq!(files.trim(), "work.txt");
    }

    #[test]
    fn destinations_must_stay_inside() {
        for bad in ["/etc/x", "../x", "a/../../x", ".git/hooks/x", "C:/x", ""] {
            assert!(valid_destination(bad).is_err(), "{bad}");
        }
        assert!(valid_destination("a/b.env").is_ok());
    }
}
