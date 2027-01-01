//! Releasing without GitHub Actions (`[release] mode = "local"`).
//!
//! On a repository whose Actions never run, `auto-tag.yml` and `release.yml`
//! never fire, so nothing tags or publishes after the release pull request
//! merges. In local mode [`crate::release_watch`] merges that pull request on
//! the owner's approval and then drives the [`Job`] defined here, from a clean
//! detached checkout of the merge commit:
//!
//! 1. create and push the `vX.Y.Z` tag - **never over a tag that exists**
//!    ([`tag_step`] is the whole decision);
//! 2. run `[release] commands` one at a time, stopping at the first failure.
//!
//! - **Progress is saved before every step**, through the caller's `save`. A
//!   step that was started and never finished (a crash, a kill) is
//!   [`Job::interrupted`]: magi cannot know whether `gh release create` got as
//!   far as the forge, so it holds for the owner instead of repeating it.
//! - **A failure is a hold, not a retry.** [`run_job`] returns the reason; the
//!   watcher records it, raises a notice and asks. Resuming skips the tag and
//!   every command that already succeeded.
//! - **Environment, not templates.** Commands see `MAGI_RELEASE_VERSION`,
//!   `MAGI_RELEASE_TAG`, `MAGI_RELEASE_COMMIT` and `MAGI_RELEASE_PR`; teravars
//!   renders the whole config before any release exists, so `{{ version }}`
//!   cannot work.
//! - Only `git` and the commands the operator wrote run; there is no API path.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{Release, VersionKind};
use crate::git;
use crate::proc::Quiet as _;
use crate::release_manifest;

/// Bytes of a command's output kept in the record; the whole of it goes to
/// `release-<n>.out` beside the job.
const TAIL: usize = 4_000;

/// Head of a release branch name, before the version.
pub const BRANCH_PREFIX: &str = "chore/release-v";

/// What happened in one step, kept in the record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StepLog {
    /// `tag` or the command line.
    pub name: String,
    /// Exit code; `None` for a signal or a timeout.
    pub code: Option<i32>,
    /// Last bytes of the combined output.
    pub tail: String,
    /// Absolute path of the file holding the whole output, when one was kept.
    pub output: Option<String>,
}

/// One release of one merged pull request, resumable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    /// `X.Y.Z`, without the `v`.
    pub version: String,
    /// The merged release pull request.
    pub pr_url: String,
    /// The commit the pull request merged as; what the tag points at.
    pub commit: String,
    /// The tag exists on the remote at `commit`.
    pub tag_done: bool,
    /// Commands that finished successfully.
    pub done: usize,
    /// The step started and not yet finished (`tag` or `command N`).
    pub running: Option<String>,
    /// Why the job stopped. Held until the owner decides.
    pub failed: Option<String>,
    /// Everything ran.
    pub finished: bool,
    /// What each step that ran said, in order.
    pub log: Vec<StepLog>,
    /// Other versions the pull request itself names (its title, which an
    /// escalation rewrites while the branch keeps its first name). The merge
    /// commit's manifest may replace `version` with one of these, never with
    /// anything else.
    pub accepted: Vec<String>,
}

impl Job {
    /// A job that has not started.
    pub fn new(version: &str, pr_url: &str, commit: &str) -> Self {
        Self {
            version: version.to_owned(),
            pr_url: pr_url.to_owned(),
            commit: commit.to_owned(),
            ..Self::default()
        }
    }

    /// The tag name, `vX.Y.Z`.
    pub fn tag(&self) -> String {
        format!("v{}", self.version)
    }

    /// Stopped in the middle of a step with nothing recorded about how it
    /// ended: the outcome is unknown, so it is not retried on its own.
    pub fn interrupted(&self) -> bool {
        self.running.is_some() && self.failed.is_none() && !self.finished
    }

    /// Owner chose to retry: forget the stop and resume from the progress.
    pub fn resume(&mut self) {
        self.failed = None;
        self.running = None;
    }
}

/// Start of the message [`drive`] fails with when the manifest at the merge
/// commit disagrees with the job; the watcher recognises a recoverable record
/// by it.
pub const VERSION_MISMATCH_PREFIX: &str = "Cargo.toml at the merge commit says ";

/// `1.2.3` out of a title such as `chore: release v1.2.3 (minor bump)`.
pub fn version_from_title(title: &str) -> Option<String> {
    let rest = title.split_once("release v")?.1;
    let v: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    (!v.is_empty()).then_some(v)
}

/// The manifest's version is the truth, but it may replace the job's only
/// before anything has been tagged or run, and only when the pull request named
/// it (title) or the merge commit itself changed the manifest's version
/// (`bumped`: an escalation whose title edit failed still qualifies). A
/// manifest the commit did not touch and nobody named stays a mismatch. Pure.
pub fn reconcile_version(manifest: &str, bumped: bool, job: &mut Job) -> bool {
    if manifest == job.version {
        return true;
    }
    if job.tag_done || job.done > 0 || !(bumped || job.accepted.iter().any(|a| a == manifest)) {
        return false;
    }
    job.log.push(StepLog {
        name: "version".to_owned(),
        code: Some(0),
        tail: format!(
            "the release is {manifest} (the manifest), not {} (the branch name)",
            job.version
        ),
        output: None,
    });
    job.version = manifest.to_owned();
    true
}

/// Whether the merge commit itself moved the manifest to `version`: its first
/// parent says something else. A root commit has no parent and never counts; a
/// parent that exists but cannot be read (a shallow clone, a manifest that did
/// not exist yet) is unknown, and then the commit's own manifest is trusted,
/// since the commit is the one the pull request merged as. A shallow boundary
/// hides its parent from every revision lookup, so existence is read from the
/// commit object's own `parent` header, which no graft rewrites.
async fn bumped_by(wt: &Path, commit: &str, version: &str, primary: (&str, VersionKind)) -> bool {
    let parent = format!("{commit}^1");
    if let Ok(v) = release_manifest::version_at(wt, &parent, primary).await {
        return v != version;
    }
    git::git_raw(wt, &["cat-file", "commit", commit])
        .await
        .is_ok_and(|o| o.code == Some(0) && has_parent_header(&o.stdout))
}

/// Whether a raw commit object names a parent: a `parent ` line in the header,
/// which ends at the first blank line (a message line must not count).
fn has_parent_header(raw: &str) -> bool {
    raw.lines()
        .take_while(|l| !l.is_empty())
        .any(|l| l.starts_with("parent "))
}

/// `1.2.3` out of `chore/release-v1.2.3`.
pub fn version_from_branch(branch: &str) -> Option<String> {
    let v = branch.strip_prefix(BRANCH_PREFIX)?;
    (!v.is_empty()).then(|| v.to_owned())
}

/// What to do about the tag. Pure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagStep {
    /// Neither the remote nor this checkout has it: create it and push.
    Create,
    /// A local tag already at the commit but not on the remote: push it.
    PushExisting,
    /// The remote already has it at the commit: nothing to do.
    Present,
    /// A tag of that name points elsewhere. Never touched.
    Foreign(String),
    /// The remote could not be read, so "does not exist" is not known.
    Unreadable(String),
}

/// Decide the tag step from what was read. `remote` is the commit the remote's
/// tag peels to (`Ok(None)`: absent), or the reason it could not be read;
/// `local` is the commit of a local tag of that name.
pub fn tag_step(
    tag: &str,
    commit: &str,
    remote: std::result::Result<Option<&str>, &str>,
    local: Option<&str>,
) -> TagStep {
    match remote {
        Err(e) => TagStep::Unreadable(format!("could not read the remote's {tag}: {e}")),
        Ok(Some(r)) if r == commit => TagStep::Present,
        Ok(Some(r)) => TagStep::Foreign(format!(
            "{tag} already exists on the remote at {r}, not at the merge commit {commit}"
        )),
        Ok(None) => match local {
            Some(l) if l == commit => TagStep::PushExisting,
            Some(l) => TagStep::Foreign(format!(
                "{tag} already exists locally at {l}, not at the merge commit {commit}"
            )),
            None => TagStep::Create,
        },
    }
}

/// The commit `tag` peels to, out of `git ls-remote --tags <remote>
/// refs/tags/<tag> refs/tags/<tag>^{}`. The peeled line wins over the tag
/// object's own.
pub fn parse_ls_remote(out: &str, tag: &str) -> Option<String> {
    let direct = format!("refs/tags/{tag}");
    let peeled = format!("{direct}^{{}}");
    let mut found = None;
    for line in out.lines() {
        let mut it = line.split_whitespace();
        let (Some(oid), Some(name)) = (it.next(), it.next()) else {
            continue;
        };
        if name == peeled {
            return Some(oid.to_owned());
        }
        if name == direct {
            found = Some(oid.to_owned());
        }
    }
    found
}

/// Last `max` bytes of `s`, on a character boundary.
pub fn tail(s: &str, max: usize) -> String {
    let s = s.trim_end();
    if s.len() <= max {
        return s.to_owned();
    }
    let mut cut = s.len() - max;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    format!("...{}", &s[cut..])
}

/// Where a job keeps its worktree and full command output.
pub fn job_dir(home: &Path, key: &str) -> PathBuf {
    home.join("release-local").join(crate::notices::id_of(key))
}

fn env_of(job: &Job) -> Vec<(&'static str, String)> {
    vec![
        ("MAGI_RELEASE_VERSION", job.version.clone()),
        ("MAGI_RELEASE_TAG", job.tag()),
        ("MAGI_RELEASE_COMMIT", job.commit.clone()),
        ("MAGI_RELEASE_PR", job.pr_url.clone()),
    ]
}

/// Persists the job; `false` means it could not be, and nothing may run.
pub type Save<'a> = &'a mut (dyn FnMut(&Job) -> bool + Send);

/// Where and how a job runs.
pub struct Env<'a> {
    /// Primary checkout; only used to add and remove the detached worktree.
    pub repo: &'a Path,
    /// magi home, for the job's directory.
    pub home: &'a Path,
    /// Names the job's directory (the pull request key).
    pub key: &'a str,
    /// Remote the tag is pushed to (`[merge] remote`).
    pub remote: &'a str,
    /// [`crate::config::Config::shell`].
    pub shell: &'a [String],
    /// The `[release]` table.
    pub release: &'a Release,
}

/// Drive `job` to the end or to the first failure. `Err` carries the reason it
/// stopped; the job itself already says how far it got. Never retries.
pub async fn run_job(env: &Env<'_>, job: &mut Job, save: Save<'_>) -> Result<()> {
    let dir = job_dir(env.home, env.key);
    let wt = dir.join("wt");
    // The first Git checkout already runs hooks. Its durable writer record
    // belongs to the release job, so create that directory before checkout.
    #[cfg(windows)]
    std::fs::create_dir_all(&dir).context("create local release job directory")?;
    let scope = crate::writer_intent::WriterScope {
        run_dir: &dir,
        worktree: &wt,
    };
    crate::proc::in_writer_scope(scope, async {
        let result = drive(env, &dir, &wt, job, save).await;
        // A held job keeps its checkout: a resumed command (say `gh release
        // create`) needs what an earlier one built (`target/release/...`), and a
        // fresh checkout would skip the build and attach nothing. Only a finished
        // release cleans up.
        if job.finished {
            remove_release_worktree(env.repo, &wt).await?;
        }
        result
    })
    .await
}

/// Remove disposable release output, retaining registered trees if Git refuses.
/// An unregistered leftover may be removed only after registration is checked
/// successfully; a live foreign repository is never a leftover.
async fn remove_release_worktree(repo: &Path, wt: &Path) -> Result<()> {
    if !wt.exists() {
        return Ok(());
    }
    if !std::fs::symlink_metadata(wt)?.is_dir() {
        bail!("release checkout is not a directory: {}", wt.display());
    }
    if git::worktree_remove(repo, wt)
        .await
        .context("remove release checkout")?
    {
        return Ok(());
    }
    // Do not infer missing registration from the removal error: locked trees
    // and permission errors must not become permission to delete by hand.
    let listing = git::git(repo, &["worktree", "list", "--porcelain", "-z"])
        .await
        .context("check release checkout registration")?;
    let target = std::fs::canonicalize(wt)?;
    for entry in listing.split('\0') {
        if let Some(path) = entry.strip_prefix("worktree ") {
            let registered = Path::new(path);
            if registered == wt || std::fs::canonicalize(registered)? == target {
                bail!("release checkout removal refused: {}", wt.display());
            }
        }
    }
    if wt.join(".git").exists() && git::git_raw(wt, &["rev-parse", "--git-dir"]).await?.ok() {
        bail!(
            "release checkout contains an unregistered repository: {}",
            wt.display()
        );
    }
    std::fs::remove_dir_all(wt).context("remove unregistered release checkout")?;
    Ok(())
}

async fn drive(env: &Env<'_>, dir: &Path, wt: &Path, job: &mut Job, save: Save<'_>) -> Result<()> {
    let (repo, remote) = (env.repo, env.remote);
    if job.commit.is_empty() {
        bail!("the merge commit of {} is unknown", job.pr_url);
    }
    // Resuming after progress reuses the checkout the finished steps ran in
    // (it is no longer "clean": their output is there, which is the point).
    let progressed = job.tag_done || job.done > 0;
    let reusable = progressed
        && wt.exists()
        && git::rev_parse(wt, "HEAD").await.ok().as_deref() == Some(job.commit.as_str());
    if !reusable {
        if wt.exists() {
            remove_release_worktree(repo, wt).await?;
        }
        // The merge commit exists on the remote; this checkout may not have it
        // yet. A failed fetch is only fatal if the commit is still missing.
        let fetched = git::git_raw(repo, &["fetch", "--quiet", remote]).await?;
        if !git::rev_exists(repo, &format!("{}^{{commit}}", job.commit)).await {
            bail!(
                "the merge commit {} is not available locally (git fetch {remote}: {})",
                job.commit,
                fetched.stderr
            );
        }
        git::worktree_add_detached(repo, wt, &job.commit)
            .await
            .context("check out the merge commit")?;
        let head = git::rev_parse(wt, "HEAD").await?;
        if head != job.commit {
            bail!(
                "the release checkout is at {head}, not the merge commit {}",
                job.commit
            );
        }
        if !git::is_clean(wt).await? {
            bail!("the release checkout is not clean");
        }
    }
    let primary = release_manifest::primary(&env.release.version_files);
    let version = if primary.1 == VersionKind::Semver {
        Some(release_manifest::version_at(wt, &job.commit, primary).await)
    } else {
        std::fs::read_to_string(wt.join(primary.0))
            .ok()
            .map(|text| release_manifest::read_version(primary.1, &text))
    };
    if let Some(version) = version {
        let before = job.version.clone();
        match version {
            Ok(v) if v != job.version && !job.tag_done && job.done == 0 => {
                let bumped = bumped_by(wt, &job.commit, &v, primary).await;
                if !reconcile_version(&v, bumped, job) {
                    bail!(
                        "{VERSION_MISMATCH_PREFIX}{v}, but the release is {}; not tagging",
                        job.version
                    );
                }
                // Record an adopted version before anything is tagged.
                if job.version != before && !save(job) {
                    bail!("could not record progress; nothing was run");
                }
            }
            Ok(v) if v == job.version => {}
            Ok(v) => bail!(
                "{VERSION_MISMATCH_PREFIX}{v}, but the release is {}; not tagging",
                job.version
            ),
            Err(e) => bail!("cannot read the version at the merge commit: {e:#}"),
        }
    }

    if !job.tag_done {
        job.running = Some("tag".to_owned());
        if !save(job) {
            bail!("could not record progress; nothing was run");
        }
        let note = tag(wt, remote, job).await?;
        job.log.push(StepLog {
            name: "tag".to_owned(),
            code: Some(0),
            tail: note,
            output: None,
        });
        job.tag_done = true;
        job.running = None;
        if !save(job) {
            bail!("the tag was pushed but progress could not be recorded");
        }
    }

    let release = env.release;
    let timeout = Duration::from_secs(release.timeout_minutes.max(1) * 60);
    while job.done < release.commands.len() {
        let n = job.done;
        let command = &release.commands[n];
        job.running = Some(format!("command {}", n + 1));
        if !save(job) {
            bail!("could not record progress; nothing was run");
        }
        let (code, output) = run_command(wt, env.shell, command, job, timeout).await;
        let _ = std::fs::create_dir_all(dir);
        let out_path = dir.join(format!("release-{}.out", n + 1));
        let kept = std::fs::write(&out_path, &output).is_ok();
        job.log.push(StepLog {
            name: command.clone(),
            code,
            tail: tail(&output, TAIL),
            output: kept.then(|| out_path.display().to_string()),
        });
        if code != Some(0) {
            let why = match code {
                Some(c) => format!("command {} `{command}` exited {c}", n + 1),
                None => format!(
                    "command {} `{command}` did not finish (timeout is {} minute(s))",
                    n + 1,
                    release.timeout_minutes
                ),
            };
            // `failed` is saved together with the cleared step: a stop between
            // the two must never read as an unmarked, retryable job.
            job.failed = Some(why.clone());
            job.running = None;
            let _ = save(job);
            bail!("{why}");
        }
        job.running = None;
        job.done += 1;
        if !save(job) {
            bail!(
                "command {} succeeded but progress could not be recorded",
                n + 1
            );
        }
    }
    job.finished = true;
    let _ = save(job);
    Ok(())
}

/// Read the tag's state and act on [`tag_step`]. Returns a note for the log.
async fn tag(wt: &Path, remote: &str, job: &Job) -> Result<String> {
    let name = job.tag();
    let listed = git::git_raw(
        wt,
        &[
            "ls-remote",
            "--tags",
            remote,
            &format!("refs/tags/{name}"),
            &format!("refs/tags/{name}^{{}}"),
        ],
    )
    .await?;
    let remote_tag = if listed.ok() {
        Ok(parse_ls_remote(&listed.stdout, &name))
    } else {
        Err(listed.stderr.clone())
    };
    let local = git::git_raw(
        wt,
        &[
            "rev-parse",
            "-q",
            "--verify",
            &format!("refs/tags/{name}^{{commit}}"),
        ],
    )
    .await?;
    let local = local.ok().then(|| local.stdout.clone());
    let step = tag_step(
        &name,
        &job.commit,
        remote_tag
            .as_ref()
            .map(|o| o.as_deref())
            .map_err(String::as_str),
        local.as_deref(),
    );
    match step {
        TagStep::Present => Ok(format!("{name} already on the remote at the merge commit")),
        TagStep::Foreign(why) | TagStep::Unreadable(why) => bail!("{why}"),
        TagStep::Create | TagStep::PushExisting => {
            if step == TagStep::Create {
                // An annotated tag needs a committer. Use the operator's own
                // identity; only when git has none (a bare service account) fall
                // back to a neutral one rather than failing the release.
                let has_ident = git::git_raw(wt, &["var", "GIT_COMMITTER_IDENT"])
                    .await?
                    .ok();
                let mut args = vec![];
                if !has_ident {
                    args.extend(["-c", "user.name=magi", "-c", "user.email=magi@localhost"]);
                }
                args.extend(["tag", "-a", name.as_str(), "-m", name.as_str(), &job.commit]);
                let out = git::git_raw(wt, &args).await?;
                if !out.ok() {
                    bail!("git tag {name}: {}", out.stderr);
                }
            }
            // No `+`, no `--force`: an existing remote tag is refused by git.
            let refspec = format!("refs/tags/{name}:refs/tags/{name}");
            let out = git::git_raw(wt, &["push", remote, &refspec]).await?;
            if !out.ok() {
                bail!("git push {remote} {refspec}: {}", out.stderr);
            }
            Ok(format!("pushed {name} at {}", job.commit))
        }
    }
}

/// Run one command in `wt`; `(None, ..)` when it could not run or timed out.
async fn run_command(
    wt: &Path,
    shell: &[String],
    command: &str,
    job: &Job,
    timeout: Duration,
) -> (Option<i32>, String) {
    let Some((prog, args)) = shell.split_first() else {
        return (None, "no shell is configured".to_owned());
    };
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(args)
        .arg(command)
        .current_dir(wt)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    for (k, v) in env_of(job) {
        cmd.env(k, v);
    }
    cmd.quiet();
    // Cancellation drops the helper and drains its Job before this guard.
    #[cfg(windows)]
    let _outputs = match crate::retention::OutputLease::take(wt, false) {
        Ok(lease) => lease,
        Err(e) => return (None, format!("could not lease release outputs: {e:#}")),
    };
    match tokio::time::timeout(timeout, crate::proc::async_output(&mut cmd)).await {
        Err(_) => (None, "timed out".to_owned()),
        Ok(Err(e)) => (None, format!("could not run: {e}")),
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.code(), text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: &str = "aaaa";

    #[test]
    fn the_tag_decision_never_touches_an_existing_tag() {
        let t = "v1.0.0";
        assert_eq!(tag_step(t, C, Ok(None), None), TagStep::Create);
        assert_eq!(tag_step(t, C, Ok(None), Some(C)), TagStep::PushExisting);
        assert_eq!(tag_step(t, C, Ok(Some(C)), None), TagStep::Present);
        assert_eq!(tag_step(t, C, Ok(Some(C)), Some("bbbb")), TagStep::Present);
        assert!(matches!(
            tag_step(t, C, Ok(Some("bbbb")), Some(C)),
            TagStep::Foreign(_)
        ));
        assert!(matches!(
            tag_step(t, C, Ok(None), Some("bbbb")),
            TagStep::Foreign(_)
        ));
        // Unreadable is not absent.
        assert!(matches!(
            tag_step(t, C, Err("boom"), None),
            TagStep::Unreadable(_)
        ));
    }

    #[test]
    fn ls_remote_prefers_the_peeled_commit() {
        let out = "1111\trefs/tags/v1.0.0\n2222\trefs/tags/v1.0.0^{}\n3333\trefs/tags/v1.0.0-rc\n";
        assert_eq!(parse_ls_remote(out, "v1.0.0").as_deref(), Some("2222"));
        assert_eq!(
            parse_ls_remote("1111\trefs/tags/v1.0.0\n", "v1.0.0").as_deref(),
            Some("1111")
        );
        assert_eq!(parse_ls_remote("", "v1.0.0"), None);
    }

    #[test]
    fn version_comes_from_the_release_branch() {
        assert_eq!(
            version_from_branch("chore/release-v1.2.3").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(version_from_branch("chore/release-v"), None);
        assert_eq!(version_from_branch("feat/x"), None);
    }

    #[test]
    fn a_started_and_unfinished_step_is_interrupted_not_retried() {
        let mut j = Job::new("1.0.0", "u", C);
        assert!(!j.interrupted());
        j.running = Some("command 1".to_owned());
        assert!(j.interrupted());
        j.failed = Some("x".to_owned());
        assert!(!j.interrupted());
        j.resume();
        assert!(!j.interrupted() && j.failed.is_none());
    }

    #[test]
    fn tail_keeps_the_end_on_a_char_boundary() {
        assert_eq!(tail("abc", 10), "abc");
        assert_eq!(tail("abcdef", 3), "...def");
        // `é` is two bytes: cutting inside it moves forward to the boundary.
        assert_eq!(tail("aéb", 2), "...b");
    }

    /// Run git in `dir`, panicking on failure.
    fn g(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .quiet()
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        repo: PathBuf,
        remote: PathBuf,
        home: PathBuf,
        commit: String,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        let repo = dir.path().join("repo");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        g(&remote, &["init", "--bare", "-q"]);
        g(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"x\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        g(&repo, &["add", "."]);
        g(&repo, &["commit", "-q", "-m", "init"]);
        g(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        g(&repo, &["push", "-q", "origin", "main"]);
        let commit = g(&repo, &["rev-parse", "HEAD"]);
        Fixture {
            _dir: dir,
            repo,
            remote,
            home,
            commit,
        }
    }

    fn release(commands: &[&str]) -> Release {
        Release {
            mode: crate::config::ReleaseMode::Local,
            commands: commands.iter().map(|s| (*s).to_owned()).collect(),
            timeout_minutes: 1,
            version_files: Vec::new(),
        }
    }

    async fn go(f: &Fixture, rel: &Release, job: &mut Job) -> Result<()> {
        let shell = vec!["sh".to_owned(), "-c".to_owned()];
        let env = Env {
            repo: &f.repo,
            home: &f.home,
            key: "o/r#1",
            remote: "origin",
            shell: &shell,
            release: rel,
        };
        run_job(&env, job, &mut |_: &Job| true).await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn release_command_refuses_to_run_with_outputs_exclusively_leased() {
        let f = fixture();
        let wt = f.repo.with_file_name("release");
        git::worktree_add_detached(&f.repo, &wt, "HEAD")
            .await
            .unwrap();
        let shell = ["sh".to_owned(), "-c".to_owned()];
        let job = Job::new("1.0.0", "u", &f.commit);
        let timeout = Duration::from_secs(10);
        let command = "echo done > release-completed";
        let exclusive = crate::retention::OutputLease::take(&wt, true).unwrap();
        let (code, output) = run_command(&wt, &shell, command, &job, timeout).await;
        assert_eq!(code, None);
        assert!(output.contains("outputs are in use"), "{output}");
        assert!(!wt.join("release-completed").exists());
        drop(exclusive);
        let (code, output) = run_command(&wt, &shell, command, &job, timeout).await;
        assert_eq!(code, Some(0), "{output}");
        assert!(wt.join("release-completed").is_file());
    }

    #[tokio::test]
    async fn a_release_tags_once_runs_every_command_and_keeps_the_output() {
        let f = fixture();
        let mut job = Job::new("1.0.0", "https://github.com/o/r/pull/1", &f.commit);
        let rel = release(&["echo tag=$MAGI_RELEASE_TAG", "true"]);
        go(&f, &rel, &mut job).await.unwrap();
        assert!(job.finished && job.tag_done);
        assert_eq!(job.done, 2);
        assert!(job.log[1].tail.contains("tag=v1.0.0"), "{:?}", job.log);
        assert_eq!(
            g(&f.remote, &["rev-parse", "refs/tags/v1.0.0^{commit}"]),
            f.commit
        );
        let out = job_dir(&f.home, "o/r#1").join("release-1.out");
        assert!(std::fs::read_to_string(out).unwrap().contains("tag=v1.0.0"));
    }

    #[tokio::test]
    async fn the_first_failure_stops_the_list_and_a_resume_skips_what_succeeded() {
        let f = fixture();
        let mut job = Job::new("1.0.0", "u", &f.commit);
        let rel = release(&["true", "exit 3", "echo never"]);
        let err = go(&f, &rel, &mut job).await.unwrap_err().to_string();
        assert!(err.contains("exited 3"), "{err}");
        assert_eq!(job.done, 1);
        assert!(job.tag_done && !job.finished);
        assert!(!job.log.iter().any(|l| l.tail.contains("never")));

        // The owner fixed it and retried: the tag is not redone, the first
        // command is not repeated.
        job.resume();
        let rel = release(&["true", "true", "echo now"]);
        let tags_before = g(&f.remote, &["tag", "-l"]);
        go(&f, &rel, &mut job).await.unwrap();
        assert!(job.finished);
        assert_eq!(job.done, 3);
        assert_eq!(tags_before, g(&f.remote, &["tag", "-l"]));
        assert_eq!(job.log.iter().filter(|l| l.name == "true").count(), 2);
    }

    #[tokio::test]
    async fn a_failure_is_never_saved_as_a_plain_unmarked_job_and_the_checkout_survives() {
        let f = fixture();
        let mut job = Job::new("1.0.0", "u", &f.commit);
        let rel = release(&["touch built.txt", "exit 1"]);
        let shell = vec!["sh".to_owned(), "-c".to_owned()];
        let env = Env {
            repo: &f.repo,
            home: &f.home,
            key: "o/r#1",
            remote: "origin",
            shell: &shell,
            release: &rel,
        };
        let mut seen: Vec<Job> = Vec::new();
        run_job(&env, &mut job, &mut |j: &Job| {
            seen.push(j.clone());
            true
        })
        .await
        .unwrap_err();
        // Every saved state either is mid-step or carries the failure.
        assert!(
            seen.iter()
                .all(|j| j.running.is_some() || j.failed.is_some() || j.done > 0 || j.tag_done)
        );
        assert!(seen.last().unwrap().failed.is_some());
        // The first command's output is still there for the resumed one.
        let wt = job_dir(&f.home, "o/r#1").join("wt");
        assert!(wt.join("built.txt").exists());
        job.resume();
        let rel = release(&["touch built.txt", "test -f built.txt"]);
        go(&f, &rel, &mut job).await.unwrap();
        assert!(job.finished);
        assert!(!wt.exists(), "a finished release removes its checkout");
    }

    #[tokio::test]
    async fn release_preclean_recovers_an_unregistered_leftover() {
        let f = fixture();
        let wt = job_dir(&f.home, "o/r#1").join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("leftover"), "interrupted setup").unwrap();
        let mut job = Job::new("1.0.0", "u", &f.commit);
        go(&f, &release(&["test ! -e leftover"]), &mut job)
            .await
            .unwrap();
        assert!(job.finished);
        assert!(!wt.exists());
    }

    #[tokio::test]
    async fn release_preclean_recovers_a_pruned_checkout_with_a_stale_git_link() {
        let f = fixture();
        let wt = job_dir(&f.home, "o/r#1").join("wt");
        git::worktree_add_detached(&f.repo, &wt, &f.commit)
            .await
            .unwrap();
        let moved = wt.with_file_name("moved");
        std::fs::rename(&wt, &moved).unwrap();
        g(&f.repo, &["worktree", "prune", "--expire", "now"]);
        std::fs::rename(&moved, &wt).unwrap();
        let mut job = Job::new("1.0.0", "u", &f.commit);
        go(&f, &release(&["true"]), &mut job).await.unwrap();
        assert!(job.finished);
        assert!(!wt.exists());
    }

    #[tokio::test]
    async fn release_preclean_retains_an_unregistered_live_repository() {
        let f = fixture();
        let wt = job_dir(&f.home, "o/r#1").join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        g(&wt, &["init", "-q"]);
        std::fs::write(wt.join("owned"), "retain").unwrap();
        let mut job = Job::new("1.0.0", "u", &f.commit);
        let err = go(&f, &release(&["true"]), &mut job).await.unwrap_err();
        assert!(err.to_string().contains("unregistered repository"), "{err}");
        assert!(wt.join("owned").exists());
        assert!(!job.tag_done);
    }

    #[tokio::test]
    async fn finished_release_reports_cleanup_refusal_and_keeps_the_checkout() {
        let f = fixture();
        let mut job = Job::new("1.0.0", "u", &f.commit);
        let rel = release(&["touch built.txt", "git worktree lock ."]);
        let err = go(&f, &rel, &mut job).await.unwrap_err().to_string();
        assert!(err.contains("release checkout removal refused"), "{err}");
        assert!(job.finished);
        let wt = job_dir(&f.home, "o/r#1").join("wt");
        assert!(wt.join("built.txt").exists());
        g(&f.repo, &["worktree", "unlock", wt.to_str().unwrap()]);
        // Retrying cleanup does not repeat any completed release command.
        go(&f, &rel, &mut job).await.unwrap();
        assert_eq!(job.done, 2);
        assert!(!wt.exists());
        assert!(!g(&f.repo, &["worktree", "list", "--porcelain"]).contains(wt.to_str().unwrap()));
    }

    #[tokio::test]
    async fn an_existing_tag_elsewhere_is_never_pushed_over_and_runs_nothing() {
        let f = fixture();
        // A foreign v1.0.0 on the remote, at a different commit.
        std::fs::write(f.repo.join("x"), "x").unwrap();
        g(&f.repo, &["add", "."]);
        g(&f.repo, &["commit", "-q", "-m", "other"]);
        let other = g(&f.repo, &["rev-parse", "HEAD"]);
        g(&f.repo, &["tag", "v1.0.0", &other]);
        g(&f.repo, &["push", "-q", "origin", "refs/tags/v1.0.0"]);

        let mut job = Job::new("1.0.0", "u", &f.commit);
        let rel = release(&["echo ran > ran.txt"]);
        let err = go(&f, &rel, &mut job).await.unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
        assert!(!job.tag_done && job.done == 0);
        assert_eq!(
            g(&f.remote, &["rev-parse", "refs/tags/v1.0.0^{commit}"]),
            other
        );
    }

    #[tokio::test]
    async fn a_remote_tag_at_the_merge_commit_is_not_pushed_again() {
        let f = fixture();
        g(&f.repo, &["tag", "v1.0.0", &f.commit]);
        g(&f.repo, &["push", "-q", "origin", "refs/tags/v1.0.0"]);
        let mut job = Job::new("1.0.0", "u", &f.commit);
        go(&f, &release(&["true"]), &mut job).await.unwrap();
        assert!(job.finished);
        assert!(job.log[0].tail.contains("already on the remote"));
    }

    #[tokio::test]
    async fn a_version_that_disagrees_with_the_merge_commit_is_not_tagged() {
        let f = fixture();
        let mut job = Job::new("2.0.0", "u", &f.commit);
        let err = go(&f, &release(&[]), &mut job)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not tagging"), "{err}");
        assert_eq!(g(&f.remote, &["tag", "-l"]), "");
    }

    #[test]
    fn the_title_names_the_escalated_version() {
        assert_eq!(
            version_from_title("chore: release v0.2.0 (minor bump)").as_deref(),
            Some("0.2.0")
        );
        assert_eq!(version_from_title("feat: x"), None);
    }

    #[test]
    fn only_a_version_the_pull_request_named_replaces_the_job_version() {
        let mut job = Job::new("1.0.0", "u", "c");
        job.accepted = vec!["2.0.0".to_owned()];
        assert!(!reconcile_version("3.0.0", false, &mut job));
        assert_eq!(job.version, "1.0.0");
        job.tag_done = true;
        assert!(!reconcile_version("2.0.0", false, &mut job));
        job.tag_done = false;
        assert!(reconcile_version("2.0.0", false, &mut job));
        assert_eq!(job.version, "2.0.0");
    }

    #[tokio::test]
    async fn an_escalated_version_named_by_the_title_is_tagged() {
        let f = fixture();
        let mut job = Job::new("0.9.0", "u", &f.commit);
        job.accepted = vec!["1.0.0".to_owned()];
        go(&f, &release(&[]), &mut job).await.unwrap();
        assert_eq!(job.version, "1.0.0");
        assert_eq!(g(&f.remote, &["tag", "-l"]), "v1.0.0");
    }

    #[tokio::test]
    async fn a_manifest_matching_no_candidate_is_not_tagged() {
        let f = fixture();
        let mut job = Job::new("0.9.0", "u", &f.commit);
        job.accepted = vec!["0.8.0".to_owned()];
        let err = go(&f, &release(&[]), &mut job)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with(VERSION_MISMATCH_PREFIX), "{err}");
        assert_eq!(g(&f.remote, &["tag", "-l"]), "");
    }

    #[tokio::test]
    async fn a_merge_that_bumped_the_manifest_recovers_a_stale_branch_version() {
        let f = fixture();
        std::fs::write(
            f.repo.join("Cargo.toml"),
            "[package]\nname = \"x\"\nversion = \"1.1.0\"\n",
        )
        .unwrap();
        g(&f.repo, &["commit", "-q", "-am", "bump"]);
        g(&f.repo, &["push", "-q", "origin", "main"]);
        let commit = g(&f.repo, &["rev-parse", "HEAD"]);
        // A record failed on the mismatch, nothing in `accepted`.
        let mut job = Job::new("1.0.1", "u", &commit);
        job.failed = Some(format!(
            "{VERSION_MISMATCH_PREFIX}1.1.0, but the release is 1.0.1; not tagging"
        ));
        job.resume();
        go(&f, &release(&[]), &mut job).await.unwrap();
        assert_eq!(job.version, "1.1.0");
        assert_eq!(g(&f.remote, &["tag", "-l"]), "v1.1.0");
    }

    #[tokio::test]
    async fn a_plain_version_is_required_and_controls_the_local_tag() {
        let f = fixture();
        let mut release = release(&[]);
        release.version_files = vec![crate::config::VersionFile {
            path: "VERSION".to_owned(),
            kind: VersionKind::Semver,
        }];
        let mut missing = Job::new("1.0.1", "u", &f.commit);
        let err = go(&f, &release, &mut missing).await.unwrap_err();
        assert!(format!("{err:#}").contains("VERSION"));
        assert_eq!(g(&f.remote, &["tag", "-l"]), "");

        std::fs::write(f.repo.join("VERSION"), "1.1.0\n").unwrap();
        g(&f.repo, &["add", "VERSION"]);
        g(&f.repo, &["commit", "-qm", "release"]);
        g(&f.repo, &["push", "-q", "origin", "main"]);
        let commit = g(&f.repo, &["rev-parse", "HEAD"]);
        let mut job = Job::new("1.0.1", "u", &commit);
        go(&f, &release, &mut job).await.unwrap();
        assert_eq!(job.version, "1.1.0");
        assert_eq!(g(&f.remote, &["tag", "-l"]), "v1.1.0");
    }

    #[tokio::test]
    async fn a_plain_version_symlink_is_not_tagged_as_its_target_name() {
        let f = fixture();
        let mut release = release(&[]);
        release.version_files = vec![crate::config::VersionFile {
            path: "VERSION".to_owned(),
            kind: VersionKind::Semver,
        }];
        std::fs::write(f.repo.join("1.2.3"), "2.0.0\n").unwrap();
        std::fs::write(f.repo.join("VERSION"), "1.2.3").unwrap();
        let oid = g(&f.repo, &["hash-object", "-w", "VERSION"]);
        g(&f.repo, &["add", "1.2.3"]);
        // Record the symlink in Git without needing OS permission to create it.
        let entry = format!("120000,{oid},VERSION");
        g(&f.repo, &["update-index", "--add", "--cacheinfo", &entry]);
        g(&f.repo, &["commit", "-qm", "release"]);
        g(&f.repo, &["push", "-q", "origin", "main"]);
        let commit = g(&f.repo, &["rev-parse", "HEAD"]);

        let mut job = Job::new("1.2.3", "u", &commit);
        let err = go(&f, &release, &mut job).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("VERSION is not a regular file"),
            "{err:#}"
        );
        assert_eq!(g(&f.remote, &["tag", "-l"]), "");
    }

    #[tokio::test]
    async fn a_commit_that_left_the_version_alone_is_not_tagged_under_a_stale_one() {
        let f = fixture();
        std::fs::write(f.repo.join("a.txt"), "x").unwrap();
        g(&f.repo, &["add", "."]);
        g(&f.repo, &["commit", "-q", "-m", "other"]);
        g(&f.repo, &["push", "-q", "origin", "main"]);
        let commit = g(&f.repo, &["rev-parse", "HEAD"]);
        let mut job = Job::new("1.0.1", "u", &commit);
        let err = go(&f, &release(&[]), &mut job)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with(VERSION_MISMATCH_PREFIX), "{err}");
        assert_eq!(g(&f.remote, &["tag", "-l"]), "");
    }

    #[tokio::test]
    async fn a_shallow_boundary_merge_commit_still_recovers_a_stale_branch_version() {
        let mut f = fixture();
        std::fs::write(
            f.repo.join("Cargo.toml"),
            "[package]\nname = \"x\"\nversion = \"1.1.0\"\n",
        )
        .unwrap();
        g(&f.repo, &["commit", "-q", "-am", "bump"]);
        g(&f.repo, &["push", "-q", "origin", "main"]);
        let commit = g(&f.repo, &["rev-parse", "HEAD"]);
        let shallow = f.repo.parent().unwrap().join("shallow-clone");
        let url = format!("file://{}", f.remote.display());
        g(
            &f.repo,
            &[
                "clone",
                "-q",
                "--branch",
                "main",
                "--depth",
                "1",
                &url,
                shallow.to_str().unwrap(),
            ],
        );
        assert!(shallow.join(".git/shallow").exists());
        let probe = std::process::Command::new("git")
            .current_dir(&shallow)
            .quiet()
            .args(["rev-parse", "--verify", "--quiet", &format!("{commit}^1")])
            .output()
            .unwrap();
        assert!(!probe.status.success(), "the parent must be hidden");
        f.repo = shallow;
        let mut job = Job::new("1.0.1", "u", &commit);
        job.failed = Some(format!(
            "{VERSION_MISMATCH_PREFIX}1.1.0, but the release is 1.0.1; not tagging"
        ));
        job.resume();
        go(&f, &release(&[]), &mut job).await.unwrap();
        assert_eq!(job.version, "1.1.0");
        assert_eq!(g(&f.remote, &["tag", "-l"]), "v1.1.0");
    }
}
