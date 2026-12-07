//! Durable repository identity and safe execution-cwd recovery for chats.
//!
//! A conversation's [`crate::talk::Talk::repo`] records the historical checkout
//! path and repository control scope. When that path was a linked Git worktree
//! that has since been removed, this module resolves a verified existing
//! canonical (non-bare, main) checkout of the exact same Git repository without
//! mutating `Talk::repo`, recreating deleted worktrees, or guessing by name or
//! remote URL.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::proc::Quiet as _;
use crate::queue::{Queue, Task};
use crate::talk::Talk;

/// Durable Git repository identity captured while a conversation's checkout was
/// live (or proven unambiguously during legacy recovery).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoIdentity {
    /// Canonical shared Git common directory (`--git-common-dir`).
    pub git_common_dir: PathBuf,
    /// Canonical non-bare main checkout root, when the repository has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_checkout: Option<PathBuf>,
    /// Earliest root commit object id observed in the repository, used to
    /// detect in-place replacement of a repository at the exact same path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_commit: Option<String>,
    /// Filesystem creation times of the common directory and its object store.
    /// Unlike commit IDs, these identify the local repository incarnation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<[std::time::SystemTime; 2]>,
    /// Original linked worktree registration, independent of the shared repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worktree: Option<WorktreeIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WorktreeIdentity {
    git_dir: PathBuf,
    created: Option<[std::time::SystemTime; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_ids: Option<[RegistrationFileId; 2]>,
}

type RegistrationFileId = (u64, [u8; 16]);

#[cfg(unix)]
fn registration_file_id(path: &Path) -> Option<RegistrationFileId> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), u128::from(meta.ino()).to_le_bytes()))
}

#[cfg(windows)]
fn registration_file_id(path: &Path) -> Option<RegistrationFileId> {
    use std::os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _};
    #[repr(C)]
    struct FileId {
        volume: u64,
        id: [u8; 16],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut std::ffi::c_void,
            class: i32,
            output: *mut std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x02000000) // FILE_FLAG_BACKUP_SEMANTICS permits directories.
        .open(path)
        .ok()?;
    let mut id = std::mem::MaybeUninit::<FileId>::uninit();
    // FileIdInfo (18) fills a FILE_ID_INFO buffer on success.
    unsafe {
        if GetFileInformationByHandleEx(
            file.as_raw_handle(),
            18,
            id.as_mut_ptr().cast(),
            std::mem::size_of::<FileId>() as u32,
        ) == 0
        {
            return None;
        }
        let id = id.assume_init();
        Some((id.volume, id.id))
    }
}

#[cfg(not(any(unix, windows)))]
fn registration_file_id(_: &Path) -> Option<RegistrationFileId> {
    None
}

impl WorktreeIdentity {
    fn inspect(info: &RevParseInfo) -> Option<Self> {
        if paths_match(&info.git_dir, &info.git_common_dir) {
            return None;
        }
        Some(Self {
            git_dir: info.git_dir.clone(),
            file_ids: (|| {
                Some([
                    registration_file_id(&info.git_dir)?,
                    registration_file_id(&info.git_dir.join("gitdir"))?,
                ])
            })(),
            created: (|| {
                Some([
                    std::fs::metadata(&info.git_dir).ok()?.created().ok()?,
                    std::fs::metadata(info.git_dir.join("gitdir"))
                        .ok()?
                        .created()
                        .ok()?,
                ])
            })(),
        })
    }
}

/// How a deleted worktree's repository identity was proven.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CwdRecoverySource {
    /// Verified from durable [`RepoIdentity`] persisted on the conversation.
    SavedIdentity,
    /// Proven unambiguously from retained task/run/worktree metadata.
    LegacyMetadata,
}

/// Snapshot of a CLI session held before a cwd-driven session migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousSession {
    /// Roster agent id that held the previous session.
    pub agent: String,
    /// Previous Claude session uuid, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_session: Option<String>,
    /// Previous captured CLI session id, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_session: Option<String>,
    /// Previous isolated omp session directory, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omp_session_dir: Option<PathBuf>,
    /// Working directory bound to the previous session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<PathBuf>,
}

impl PreviousSession {
    /// Capture the previous session fields from a seat before migrating it.
    pub(crate) fn from_seat(seat: &crate::agent::SeatState, cwd: &Path) -> Self {
        Self {
            agent: seat.agent.clone(),
            claude_session: seat.claude_session.clone(),
            captured_session: seat.captured_session.clone(),
            omp_session_dir: seat.omp_session_dir.clone(),
            session_cwd: Some(cwd.to_path_buf()),
        }
    }
}

/// Durable record of how a conversation recovered its execution working
/// directory after its saved worktree was deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CwdRecovery {
    /// Original saved checkout path (`Talk::repo`) that no longer exists.
    pub from_repo: PathBuf,
    /// Verified canonical checkout path used for execution.
    pub recovered_cwd: PathBuf,
    /// Canonical shared Git common directory proven during recovery.
    pub git_common_dir: PathBuf,
    /// Provenance of the recovery match.
    pub source: CwdRecoverySource,
    /// Previous CLI session reference when cwd change required migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_session: Option<PreviousSession>,
    /// Reason the CLI session was migrated, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_reason: Option<String>,
    /// Whether the one-time recovery/migration notice was appended to the transcript.
    #[serde(default)]
    pub notice_posted: bool,
    /// Timestamp when this recovery was established.
    pub recovered_at: Timestamp,
}

/// Outcome of resolving where a conversation may safely execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedCwd {
    /// Verified existing directory to use for config discovery and agent execution.
    pub cwd: PathBuf,
    /// Verified Git repository identity (for creation, backfill, or recovery persistence).
    pub identity: Option<RepoIdentity>,
    /// Present only when `talk.repo` disappeared and execution recovered to a
    /// verified canonical checkout.
    pub recovered: Option<RecoveryOutcome>,
}

/// Verified deleted-worktree recovery details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecoveryOutcome {
    pub git_common_dir: PathBuf,
    pub canonical_checkout: PathBuf,
    pub source: CwdRecoverySource,
}

/// Environment overrides that could redirect Git discovery away from the
/// directory being inspected. Keep `GIT_CEILING_DIRECTORIES` intact to honor
/// caller/test discovery boundaries.
const STRIPPED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_PREFIX",
    "GIT_SUPER_PREFIX",
];

/// Run a strictly read-only `git` command with inherited checkout/config
/// overrides stripped.
fn git_ro(cwd: Option<&Path>, args: &[&str]) -> Result<std::process::Output> {
    #[cfg(test)]
    crate::web::request_cost::git();
    let mut cmd = std::process::Command::new("git");
    cmd.arg("--no-optional-locks")
        .args(args)
        .quiet()
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for key in STRIPPED_GIT_ENV {
        cmd.env_remove(key);
    }
    cmd.output()
        .with_context(|| format!("spawn git {}", args.join(" ")))
}

/// Normalize a path (which may or may not exist on disk) into a comparable key.
///
/// Canonicalizes the longest existing ancestor prefix so macOS `/var` ->
/// `/private/var` and Windows 8.3 short paths (`RUNNER~1`) agree between
/// pre-deletion records and post-deletion paths, then normalizes separators
/// and strips Windows verbatim `\\?\` prefixes using the repository's existing
/// `git::path_arg` rules.
pub(crate) fn normalize_path_key(path: &Path) -> String {
    let resolved = resolve_with_existing_ancestor(path);
    let mut rendered = crate::git::path_arg(&resolved).replace('\\', "/");
    // Strip trailing slashes except root ("/" or "C:/").
    while rendered.len() > 1 && rendered.ends_with('/') {
        let is_drive_root = rendered.len() == 3
            && rendered.as_bytes()[0].is_ascii_alphabetic()
            && rendered.as_bytes()[1] == b':';
        if is_drive_root {
            break;
        }
        rendered.pop();
    }
    if cfg!(windows) {
        rendered.to_ascii_lowercase()
    } else {
        rendered
    }
}

/// Compare two paths using [`normalize_path_key`], supporting deleted paths.
pub(crate) fn paths_match(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    normalize_path_key(left) == normalize_path_key(right)
}

fn resolve_with_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = abs.as_path();
    let base = loop {
        if let Ok(canon) = std::fs::canonicalize(cursor) {
            break canon;
        }
        match (cursor.file_name(), cursor.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                cursor = parent;
            }
            _ => break lexical_clean(&abs),
        }
    };
    let mut out = base;
    for part in tail.into_iter().rev() {
        out.push(part);
    }
    lexical_clean(&out)
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[derive(Debug, Clone)]
struct RevParseInfo {
    inside_work_tree: bool,
    is_bare: bool,
    toplevel: PathBuf,
    git_common_dir: PathBuf,
    git_dir: PathBuf,
}

fn inspect_rev_parse(dir: &Path) -> Result<Option<RevParseInfo>> {
    let out = git_ro(
        Some(dir),
        &[
            "rev-parse",
            "--path-format=absolute",
            "--is-inside-work-tree",
            "--is-bare-repository",
            "--show-toplevel",
            "--git-common-dir",
            "--absolute-git-dir",
        ],
    )?;
    if !out.status.success() {
        return Ok(None);
    }
    let stdout = std::str::from_utf8(&out.stdout).context("non UTF-8 git rev-parse output")?;
    let lines: Vec<&str> = stdout
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() != 5 {
        return Ok(None);
    }
    let inside_work_tree = lines[0] == "true";
    let is_bare = lines[1] == "true";
    let toplevel = std::fs::canonicalize(lines[2])
        .with_context(|| format!("canonicalize Git toplevel {}", lines[2]))?;
    let git_common_dir = std::fs::canonicalize(lines[3])
        .with_context(|| format!("canonicalize Git common directory {}", lines[3]))?;
    let git_dir = std::fs::canonicalize(lines[4])
        .with_context(|| format!("canonicalize Git directory {}", lines[4]))?;
    Ok(Some(RevParseInfo {
        inside_work_tree,
        is_bare,
        toplevel,
        git_common_dir,
        git_dir,
    }))
}

#[derive(Debug, Clone)]
struct WorktreeEntry {
    path: PathBuf,
    bare: bool,
    prunable: bool,
}

fn list_worktrees(common_dir: &Path) -> Result<Vec<WorktreeEntry>> {
    let git_dir_arg = crate::git::path_arg(common_dir);
    let out = git_ro(
        None,
        &[
            "--git-dir",
            &git_dir_arg,
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ],
    )?;
    ensure!(
        out.status.success(),
        "list Git worktrees for {}: {}",
        common_dir.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let text = String::from_utf8(out.stdout).context("non UTF-8 git worktree list output")?;
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for token in text.split('\0') {
        if token.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = token.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeEntry {
                path: PathBuf::from(path),
                bare: false,
                prunable: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if token == "bare" {
                entry.bare = true;
            } else if token == "prunable" || token.starts_with("prunable ") {
                entry.prunable = true;
            }
        }
    }
    if let Some(entry) = current.take() {
        entries.push(entry);
    }
    Ok(entries)
}

/// Validate that `candidate` is the existing, readable, non-bare, complete,
/// main (canonical) working tree belonging to `expected_common_dir`.
fn validate_canonical_checkout(candidate: &Path, expected_common_dir: &Path) -> Result<PathBuf> {
    let expected_common = std::fs::canonicalize(expected_common_dir).with_context(|| {
        format!(
            "repository Git common directory `{}` is missing or inaccessible",
            expected_common_dir.display()
        )
    })?;
    match std::fs::metadata(candidate) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!(
            "canonical checkout `{}` is not a directory; refusing to execute there",
            candidate.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "canonical checkout `{}` no longer exists; restore the repository checkout or start a new conversation",
            candidate.display()
        ),
        Err(e) => bail!(
            "canonical checkout `{}` is inaccessible ({e}); check filesystem permissions or mount state",
            candidate.display()
        ),
    }
    ensure!(
        !crate::repo_clone::acquisition_incomplete(candidate),
        "canonical checkout `{}` has an incomplete acquisition marker; finish or remove the partial clone before continuing",
        candidate.display()
    );
    let canonical = std::fs::canonicalize(candidate)
        .with_context(|| format!("canonicalize checkout `{}`", candidate.display()))?;
    ensure!(
        !crate::repo_clone::acquisition_incomplete(&canonical),
        "canonical checkout `{}` has an incomplete acquisition marker; finish or remove the partial clone before continuing",
        canonical.display()
    );
    let info = inspect_rev_parse(&canonical)?.with_context(|| {
        format!(
            "canonical checkout `{}` was replaced by a non-Git directory (expected repository `{}`)",
            canonical.display(),
            expected_common.display()
        )
    })?;
    ensure!(
        info.inside_work_tree && !info.is_bare,
        "canonical checkout `{}` is bare or not a working tree",
        canonical.display()
    );
    ensure!(
        info.git_common_dir == expected_common,
        "canonical checkout `{}` now belongs to a different Git repository (`{}`, expected `{}`); refusing to switch repositories",
        canonical.display(),
        info.git_common_dir.display(),
        expected_common.display()
    );
    ensure!(
        info.git_dir == expected_common,
        "checkout `{}` is a linked worktree rather than the repository's canonical main checkout",
        canonical.display()
    );
    ensure!(
        info.toplevel == canonical,
        "canonical checkout `{}` is not the Git working tree root (`{}`)",
        canonical.display(),
        info.toplevel.display()
    );
    ensure!(
        info.git_dir.join("HEAD").is_file() && expected_common.join("objects").is_dir(),
        "canonical checkout `{}` has incomplete Git metadata",
        canonical.display()
    );
    let entries = list_worktrees(&expected_common)?;
    let main_entry = entries.first().with_context(|| {
        format!(
            "repository `{}` reported no worktrees",
            expected_common.display()
        )
    })?;
    ensure!(
        !main_entry.bare,
        "repository `{}` is bare and has no canonical working tree",
        expected_common.display()
    );
    ensure!(
        !main_entry.prunable,
        "canonical checkout `{}` is marked prunable by Git",
        canonical.display()
    );
    ensure!(
        paths_match(&main_entry.path, &canonical),
        "canonical checkout `{}` does not match Git's main worktree `{}`",
        canonical.display(),
        main_entry.path.display()
    );
    Ok(canonical)
}

/// Resolve and validate the canonical non-bare main checkout for `common_dir`.
fn find_canonical_checkout(common_dir: &Path) -> Result<PathBuf> {
    let common_dir = std::fs::canonicalize(common_dir).with_context(|| {
        format!(
            "Git common directory `{}` is missing or inaccessible",
            common_dir.display()
        )
    })?;
    let entries = list_worktrees(&common_dir)?;
    let main = entries.first().with_context(|| {
        format!(
            "Git repository `{}` reported no worktrees",
            common_dir.display()
        )
    })?;
    ensure!(
        !main.bare,
        "repository `{}` is bare and has no canonical working tree; create a checkout or start a new conversation in an existing checkout",
        common_dir.display()
    );
    ensure!(
        !main.prunable,
        "canonical checkout `{}` for repository `{}` is missing or prunable",
        main.path.display(),
        common_dir.display()
    );
    validate_canonical_checkout(&main.path, &common_dir)
}

/// Read the earliest root commit of `HEAD` (or any ref when HEAD is unborn)
/// from `common_dir` so an in-place `rm -rf && git init` replacement at the
/// same path is detected even when `git_common_dir` keeps the same path.
fn inspect_root_commit(common_dir: &Path) -> Option<String> {
    let git_dir_arg = crate::git::path_arg(common_dir);
    let out = git_ro(
        None,
        &[
            "--git-dir",
            &git_dir_arg,
            "rev-list",
            "--max-parents=0",
            "HEAD",
        ],
    )
    .ok()?;
    let stdout = if out.status.success() {
        out.stdout
    } else {
        let all = git_ro(
            None,
            &[
                "--git-dir",
                &git_dir_arg,
                "rev-list",
                "--max-parents=0",
                "--all",
            ],
        )
        .ok()?;
        if !all.status.success() {
            return None;
        }
        all.stdout
    };
    let text = std::str::from_utf8(&stdout).ok()?;
    let mut roots: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    roots.sort();
    roots.first().map(|s| (*s).to_owned())
}

fn verify_root_commit(common_dir: &Path, expected_root: &str) -> Result<()> {
    let git_dir_arg = crate::git::path_arg(common_dir);
    let spec = format!("{expected_root}^{{commit}}");
    let out = git_ro(None, &["--git-dir", &git_dir_arg, "cat-file", "-e", &spec])?;
    ensure!(
        out.status.success(),
        "repository `{}` no longer contains recorded root commit `{expected_root}`; \
         the repository appears to have been replaced at the same path. Refusing to continue \
         in a different repository; start a new conversation in the intended checkout.",
        common_dir.display()
    );
    Ok(())
}

fn incarnation(common: &Path) -> Option<[std::time::SystemTime; 2]> {
    Some([
        std::fs::metadata(common).ok()?.created().ok()?,
        std::fs::metadata(common.join("objects"))
            .ok()?
            .created()
            .ok()?,
    ])
}

fn verify_incarnation(common: &Path, saved: &RepoIdentity, recovering: bool) -> Result<()> {
    if let Some(expected) = saved.incarnation {
        ensure!(
            incarnation(common) == Some(expected),
            "repository `{}` was replaced at the same path or its filesystem identity is unavailable; restore the original repository or start a new conversation",
            common.display()
        );
    } else {
        ensure!(
            !recovering,
            "repository `{}` has no recorded filesystem identity; restore the original checkout or start a new conversation",
            common.display()
        );
    }
    Ok(())
}

/// Inspect an existing directory to capture its durable [`RepoIdentity`].
///
/// Returns `Ok(None)` for non-Git directories (preserving non-Git conversation
/// scopes and test fixtures). Returns `Ok(Some(_))` for a valid non-bare Git
/// checkout (with `canonical_checkout: None` if the backing repo is bare).
pub(crate) fn inspect_checkout(dir: &Path) -> Result<Option<RepoIdentity>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let Some(info) = inspect_rev_parse(dir)? else {
        return Ok(None);
    };
    if !info.inside_work_tree || info.is_bare {
        return Ok(None);
    }
    let canonical_checkout = find_canonical_checkout(&info.git_common_dir).ok();
    let root_commit = inspect_root_commit(&info.git_common_dir);
    Ok(Some(RepoIdentity {
        worktree: WorktreeIdentity::inspect(&info),
        incarnation: incarnation(&info.git_common_dir),
        git_common_dir: info.git_common_dir,
        canonical_checkout,
        root_commit,
    }))
}

/// Resolve where an existing conversation may safely execute.
///
/// - When `talk.repo` still exists and is a directory:
///   - If `talk.repo_identity` is present, verify `talk.repo` still belongs to
///     the same `git_common_dir` (detecting checkout replacement).
///   - If `talk.repo_identity` is absent and `inspect_live` is `false`, take
///     the zero-subprocess fast path.
///   - If `talk.repo_identity` is absent and `inspect_live` is `true`, inspect
///     `talk.repo` best-effort so callers can backfill `RepoIdentity`.
/// - When `talk.repo` is missing (`NotFound`):
///   - If `talk.repo_identity` is present, validate and recover to the
///     repository's canonical non-bare checkout.
///   - Otherwise, attempt unambiguous legacy recovery from trusted retained
///     metadata under `home`.
/// - Inaccessible paths, non-directories, replaced checkouts, bare/incomplete
///   targets, missing metadata, and ambiguous matches all fail explicitly with
///   actionable diagnostics.
pub(crate) fn resolve(talk: &Talk, home: Option<&Path>, inspect_live: bool) -> Result<ResolvedCwd> {
    match std::fs::metadata(&talk.repo) {
        Ok(meta) if meta.is_dir() => {
            if let Some(saved) = &talk.repo_identity {
                let info = inspect_rev_parse(&talk.repo)?.with_context(|| {
                    format!(
                        "saved working directory `{}` was replaced by a non-Git directory \
                         (expected Git repository `{}`); refusing to continue in a different \
                         directory. Restore the original checkout or start a new conversation.",
                        talk.repo.display(),
                        saved.git_common_dir.display()
                    )
                })?;
                ensure!(
                    info.inside_work_tree && !info.is_bare,
                    "saved working directory `{}` is no longer a non-bare Git working tree \
                     (expected repository `{}`)",
                    talk.repo.display(),
                    saved.git_common_dir.display()
                );
                ensure!(
                    paths_match(&info.git_common_dir, &saved.git_common_dir),
                    "saved working directory `{}` was replaced by a different Git repository \
                     (`{}`, expected `{}`); refusing to switch repositories. Restore the \
                     original checkout or start a new conversation in the intended repository.",
                    talk.repo.display(),
                    info.git_common_dir.display(),
                    saved.git_common_dir.display()
                );
                if let Some(expected_root) = saved.root_commit.as_deref() {
                    verify_root_commit(&info.git_common_dir, expected_root)?;
                }
                verify_incarnation(&info.git_common_dir, saved, false)?;
                let worktree = WorktreeIdentity::inspect(&info);
                let compatible = match (&saved.worktree, &worktree) {
                    (Some(old), Some(now)) => {
                        paths_match(&old.git_dir, &now.git_dir)
                            && old.created == now.created
                            && old.file_ids.is_none_or(|ids| now.file_ids == Some(ids))
                    }
                    (Some(_), None) => false,
                    (None, Some(now)) => now.created.is_none_or(|times| {
                        times.into_iter().all(|time| {
                            Timestamp::try_from(time).is_ok_and(|birth| birth <= talk.created_at)
                        })
                    }),
                    (None, None) => true,
                };
                ensure!(
                    compatible && talk.cwd_recovery.is_none(),
                    "saved working directory `{}` was recreated or its worktree registration changed; refusing to resume an incompatible session. Start a new conversation in the intended checkout.",
                    talk.repo.display()
                );
                let canonical_checkout = find_canonical_checkout(&info.git_common_dir)
                    .ok()
                    .or_else(|| saved.canonical_checkout.clone());
                let root_commit = saved
                    .root_commit
                    .clone()
                    .or_else(|| inspect_root_commit(&info.git_common_dir));
                return Ok(ResolvedCwd {
                    cwd: talk.repo.clone(),
                    identity: Some(RepoIdentity {
                        worktree,
                        incarnation: saved
                            .incarnation
                            .or_else(|| incarnation(&info.git_common_dir)),
                        git_common_dir: info.git_common_dir,
                        canonical_checkout,
                        root_commit,
                    }),
                    recovered: None,
                });
            }
            let identity = if inspect_live {
                inspect_checkout(&talk.repo).ok().flatten()
            } else {
                None
            };
            if let Some(worktree) = identity
                .as_ref()
                .and_then(|identity| identity.worktree.as_ref())
            {
                ensure!(
                    worktree
                        .created
                        .is_none_or(|times| times.into_iter().all(|time| {
                            Timestamp::try_from(time).is_ok_and(|birth| birth <= talk.created_at)
                        })),
                    "saved working directory `{}` was recreated after this chat opened; start a new conversation in the intended checkout",
                    talk.repo.display()
                );
            }
            Ok(ResolvedCwd {
                cwd: talk.repo.clone(),
                identity,
                recovered: None,
            })
        }
        Ok(_) => bail!(
            "saved working directory `{}` is not a directory; refusing to execute chat `{}`. \
             Restore the checkout or start a new conversation in a valid checkout.",
            talk.repo.display(),
            talk.short()
        ),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => bail!(
            "saved working directory `{}` is inaccessible ({e}); check filesystem permissions \
             or mount state before continuing chat `{}`.",
            talk.repo.display(),
            talk.short()
        ),
        Err(_) => recover_missing_worktree(talk, home),
    }
}

/// Resolve a working directory for creating a new task/notice chat when the
/// task/run's recorded `repo` path may already have been deleted.
pub(crate) fn resolve_for_new_chat(home: &Path, talk_id: &str, repo: &Path) -> Result<ResolvedCwd> {
    match std::fs::metadata(repo) {
        Ok(meta) if meta.is_dir() => {
            let identity = inspect_checkout(repo).ok().flatten();
            Ok(ResolvedCwd {
                cwd: repo.to_path_buf(),
                identity,
                recovered: None,
            })
        }
        Ok(_) => bail!(
            "repository path `{}` is not a directory; cannot open chat `{}`",
            repo.display(),
            talk_id
        ),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => bail!(
            "repository path `{}` is inaccessible ({e}); cannot open chat `{}`",
            repo.display(),
            talk_id
        ),
        Err(_) => {
            let probe = crate::talk::probe_talk(talk_id, repo.to_path_buf());
            recover_missing_worktree(&probe, Some(home))
        }
    }
}

/// Resolve an existing directory for reading a task's config when `task.repo`
/// was a worktree that has since been removed.
pub(crate) fn resolve_task_repo_for_config(home: &Path, task: &Task) -> Result<PathBuf> {
    match std::fs::metadata(&task.repo) {
        Ok(meta) if meta.is_dir() => Ok(task.repo.clone()),
        Ok(_) => bail!(
            "task repository `{}` is not a directory",
            task.repo.display()
        ),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => bail!(
            "task repository `{}` is inaccessible ({e})",
            task.repo.display()
        ),
        Err(_) => {
            if let Some(id) = &task.chat {
                let talks = crate::talk::Talks::at(home.join("talks"));
                if !talks.missing(id) {
                    let chat = talks.get(id)?;
                    if chat.id == *id
                        && paths_match(&chat.repo, &task.repo)
                        && chat.repo_identity.is_some()
                    {
                        return chat.execution_cwd(Some(home));
                    }
                }
            }
            let id = task
                .chat
                .clone()
                .unwrap_or_else(|| format!("task-{}", task.id));
            let probe = crate::talk::probe_talk(&id, task.repo.clone());
            Ok(recover_from_legacy_metadata(&probe, Some(home), task.chat.is_none())?.cwd)
        }
    }
}

/// Check whether a running resident RPC process's working directory is still
/// valid and compatible with the conversation's current resolved cwd.
pub(crate) fn resident_cwd_compatible(
    running_cwd: &Path,
    talk: &Talk,
    home: Option<&Path>,
) -> bool {
    if !running_cwd.is_dir() {
        return false;
    }
    match resolve(talk, home, false) {
        Ok(resolved) => paths_match(&resolved.cwd, running_cwd),
        Err(_) => false,
    }
}

fn recover_missing_worktree(talk: &Talk, home: Option<&Path>) -> Result<ResolvedCwd> {
    if let Some(saved) = &talk.repo_identity {
        return recover_from_saved_identity(talk, saved);
    }
    recover_from_legacy_metadata(talk, home, false)
}

fn recover_from_saved_identity(talk: &Talk, saved: &RepoIdentity) -> Result<ResolvedCwd> {
    match std::fs::metadata(&saved.git_common_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!(
            "saved working directory `{}` was removed, and recorded Git common directory `{}` \
             is not a directory; start a new conversation in a valid checkout.",
            talk.repo.display(),
            saved.git_common_dir.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "saved working directory `{}` was removed, and its original Git repository `{}` \
             no longer exists; restore the repository or start a new conversation.",
            talk.repo.display(),
            saved.git_common_dir.display()
        ),
        Err(e) => bail!(
            "saved working directory `{}` was removed, and its original Git repository `{}` \
             is inaccessible ({e}); check filesystem permissions or mount state.",
            talk.repo.display(),
            saved.git_common_dir.display()
        ),
    }
    let common_dir = std::fs::canonicalize(&saved.git_common_dir).with_context(|| {
        format!(
            "canonicalize recorded Git common directory `{}`",
            saved.git_common_dir.display()
        )
    })?;
    if let Some(expected_root) = saved.root_commit.as_deref() {
        verify_root_commit(&common_dir, expected_root)?;
    }
    verify_incarnation(&common_dir, saved, true)?;
    let canonical_checkout = match &saved.canonical_checkout {
        Some(expected) => {
            if paths_match(expected, &talk.repo) {
                bail!(
                    "canonical repository checkout `{}` no longer exists; restore the checkout \
                     or start a new conversation in another checkout.",
                    talk.repo.display()
                );
            }
            validate_canonical_checkout(expected, &common_dir).with_context(|| {
                format!(
                    "saved working directory `{}` was removed and its recorded canonical \
                     checkout `{}` cannot be used",
                    talk.repo.display(),
                    expected.display()
                )
            })?
        }
        None => find_canonical_checkout(&common_dir).with_context(|| {
            format!(
                "saved working directory `{}` was removed and no canonical working tree \
                 could be resolved for `{}`",
                talk.repo.display(),
                common_dir.display()
            )
        })?,
    };
    let root_commit = saved
        .root_commit
        .clone()
        .or_else(|| inspect_root_commit(&common_dir));
    Ok(ResolvedCwd {
        cwd: canonical_checkout.clone(),
        identity: Some(RepoIdentity {
            worktree: saved.worktree.clone(),
            incarnation: saved.incarnation,
            git_common_dir: common_dir.clone(),
            canonical_checkout: Some(canonical_checkout.clone()),
            root_commit,
        }),
        recovered: Some(RecoveryOutcome {
            git_common_dir: common_dir,
            canonical_checkout,
            source: CwdRecoverySource::SavedIdentity,
        }),
    })
}

#[derive(Debug, Deserialize)]
struct LegacyRunEvidence {
    #[serde(default)]
    id: String,
    #[serde(default)]
    repo: PathBuf,
    #[serde(default)]
    base_commit: String,
    #[serde(default)]
    created_at: Option<Timestamp>,
    #[serde(default)]
    events: Vec<crate::run::Event>,
    #[serde(default)]
    origin: Option<LegacyRunOrigin>,
    #[serde(default)]
    foreign_checkout: Option<LegacyForeignCheckout>,
    #[serde(default)]
    candidates: Vec<LegacyCandidate>,
}

impl LegacyRunEvidence {
    fn repository_predates_run(&self, common: &Path) -> bool {
        self.created_at.is_some_and(|at| {
            incarnation(common).is_some_and(|times| {
                times
                    .into_iter()
                    .all(|time| Timestamp::try_from(time).is_ok_and(|birth| birth <= at))
            })
        })
    }

    // The initial successful preparation event is emitted only after candidate
    // worktree registration. Later run saves are not evidence of its lifetime.
    fn candidate_registration_deadline(&self) -> Option<Timestamp> {
        self.events
            .iter()
            .filter(|event| {
                (event.node == "start" && event.message.starts_with("review-only run "))
                    || (event.node == "prep"
                        && event.message.contains(" candidates, ")
                        && event.message.contains(" judges, base "))
            })
            .map(|event| event.at)
            .min()
    }
}

fn filesystem_entry_existed_at(path: &Path, at: Timestamp) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.created())
        .ok()
        .and_then(|birth| Timestamp::try_from(birth).ok())
        .is_some_and(|birth| birth <= at)
}

#[derive(Debug, Deserialize)]
struct LegacyRunOrigin {
    task: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LegacyForeignCheckout {
    path: PathBuf,
    git_dir: PathBuf,
    #[serde(default)]
    synced_head: String,
}

#[derive(Debug, Deserialize)]
struct LegacyCandidate {
    worktree: PathBuf,
    #[serde(default)]
    branch: String,
}

fn retained_candidate_common_dir(
    cand: &LegacyCandidate,
    run: &LegacyRunEvidence,
    original_worktree: &Path,
) -> Option<PathBuf> {
    // A pathname alone is not evidence: it may have been reused since the run.
    if cand.branch.is_empty() || !valid_commit_id(&run.base_commit) {
        return None;
    }
    let info = inspect_rev_parse(&cand.worktree).ok()??;
    if !paths_match(&info.toplevel, &cand.worktree)
        || paths_match(&info.git_dir, &info.git_common_dir)
        || !run.candidate_registration_deadline().is_some_and(|at| {
            filesystem_entry_existed_at(&info.git_dir, at)
                && filesystem_entry_existed_at(&info.git_dir.join("gitdir"), at)
                && unpruned_worktrees_match(&info.git_common_dir, &cand.worktree, at)
        })
    {
        return None;
    }
    if !(run
        .created_at
        .is_some_and(|at| unpruned_worktrees_match(&info.git_common_dir, original_worktree, at))
        || run.repository_predates_run(&info.git_common_dir))
    {
        return None;
    }
    let branch = git_ro(Some(&cand.worktree), &["symbolic-ref", "HEAD"]).ok()?;
    if !branch.status.success()
        || std::str::from_utf8(&branch.stdout).ok()?.trim() != format!("refs/heads/{}", cand.branch)
    {
        return None;
    }
    repository_has_commit(&info.git_common_dir, &run.base_commit).then_some(info.git_common_dir)
}

fn valid_commit_id(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

fn repository_has_commit(common: &Path, commit: &str) -> bool {
    valid_commit_id(commit)
        && git_ro(
            None,
            &[
                "--git-dir",
                &crate::git::path_arg(common),
                "cat-file",
                "-t",
                commit,
            ],
        )
        .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"commit")
}

fn read_legacy_run(home: &Path, run_id: &str) -> Option<LegacyRunEvidence> {
    if run_id.is_empty()
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let path = home.join("runs").join(run_id).join("run.json");
    let bytes = std::fs::read(path).ok()?;
    let parsed: LegacyRunEvidence = serde_json::from_slice(&bytes).ok()?;
    (parsed.id == run_id).then_some(parsed)
}

/// Which repository assignment in `task` was active for `task.runs[run_index]`.
fn assignment_repo_for_run(task: &Task, run_index: usize) -> &Path {
    if task.reassignments.is_empty() {
        return &task.repo;
    }
    let mut current: &Path = &task.reassignments[0].from;
    for reassignment in &task.reassignments {
        if run_index >= reassignment.run_boundary {
            current = &reassignment.to;
        } else {
            break;
        }
    }
    current
}

fn common_dir_from_worktree_git_dir(git_dir: &Path) -> Option<PathBuf> {
    // Standard linked-worktree admin dir: `<common_dir>/worktrees/<name>`.
    let worktrees_dir = git_dir.parent()?;
    if worktrees_dir.file_name().and_then(|n| n.to_str()) == Some("worktrees") {
        let common = worktrees_dir.parent()?;
        if common.is_dir() {
            return verify_git_common_dir(common).ok();
        }
    }
    // Fallback when `git_dir` itself still exists and contains a `commondir` file.
    if git_dir.is_dir()
        && let Ok(rel) = std::fs::read_to_string(git_dir.join("commondir"))
    {
        let rel = rel.trim();
        if !rel.is_empty() {
            let candidate = if Path::new(rel).is_relative() {
                git_dir.join(rel)
            } else {
                PathBuf::from(rel)
            };
            if candidate.is_dir() {
                return verify_git_common_dir(&candidate).ok();
            }
        }
    }
    None
}

fn verify_git_common_dir(dir: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(dir)?;
    let arg = crate::git::path_arg(&canonical);
    let out = git_ro(
        None,
        &[
            "--git-dir",
            &arg,
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ],
    )?;
    ensure!(out.status.success(), "invalid Git common directory");
    let parsed = std::str::from_utf8(&out.stdout)?.trim();
    std::fs::canonicalize(parsed).context("canonicalize verified Git common directory")
}

/// Check for an exact Git registration that already existed at the historical
/// cutoff; a newly registered worktree at a reused path is not evidence.
fn unpruned_worktrees_match(common_dir: &Path, target_worktree: &Path, cutoff: Timestamp) -> bool {
    let worktrees_dir = common_dir.join("worktrees");
    let Ok(entries) = std::fs::read_dir(&worktrees_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        let gitdir_file = admin.join("gitdir");
        if !filesystem_entry_existed_at(&admin, cutoff)
            || !filesystem_entry_existed_at(&gitdir_file, cutoff)
        {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&gitdir_file) else {
            continue;
        };
        let raw = raw.trim_end_matches(['\r', '\n']);
        if raw.is_empty() {
            continue;
        }
        let git_file = if Path::new(raw).is_relative() {
            admin.join(raw)
        } else {
            PathBuf::from(raw)
        };
        // `gitdir` points to `<worktree>/.git`; its parent is the worktree root.
        let wt_root = if git_file.file_name().and_then(|n| n.to_str()) == Some(".git") {
            git_file.parent().unwrap_or(&git_file)
        } else {
            &git_file
        };
        if paths_match(wt_root, target_worktree) {
            return true;
        }
    }
    false
}

/// Pure-filesystem check of `<checkout>/.git/worktrees/*/gitdir` before
/// spawning `git` to verify the common directory.
fn probe_unpruned_checkout(
    checkout: &Path,
    target_worktree: &Path,
    cutoff: Timestamp,
) -> Option<PathBuf> {
    if !checkout.is_dir() {
        return None;
    }
    let dot_git = checkout.join(".git");
    let candidate_common = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        // Linked worktree: follow gitfile to `<common>/worktrees/<name>`, then `commondir`.
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let line = raw.lines().next()?.trim().strip_prefix("gitdir:")?.trim();
        let admin = if Path::new(line).is_relative() {
            checkout.join(line)
        } else {
            PathBuf::from(line)
        };
        let rel = std::fs::read_to_string(admin.join("commondir")).ok()?;
        let rel = rel.trim();
        if Path::new(rel).is_relative() {
            admin.join(rel)
        } else {
            PathBuf::from(rel)
        }
    } else {
        return None;
    };
    if !unpruned_worktrees_match(&candidate_common, target_worktree, cutoff) {
        return None;
    }
    verify_git_common_dir(&candidate_common).ok()
}

fn recover_from_legacy_metadata(
    talk: &Talk,
    home: Option<&Path>,
    allow_unreserved_task_config: bool,
) -> Result<ResolvedCwd> {
    let Some(home) = home else {
        bail!(
            "saved working directory `{}` no longer exists and no durable repository identity \
             is recorded on chat `{}`; restore the checkout or start a new conversation in the \
             canonical repository.",
            talk.repo.display(),
            talk.short()
        );
    };

    let mut proven_common_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut candidate_run_ids: BTreeSet<String> = BTreeSet::new();
    let mut unpruned_probe_repos: BTreeSet<PathBuf> = BTreeSet::new();

    if let Some(run_id) = talk.id.strip_prefix("notice-run-")
        && !run_id.is_empty()
    {
        candidate_run_ids.insert(run_id.to_owned());
    }
    for notice in &talk.completion_notices {
        if let Some(run_id) = &notice.run {
            candidate_run_ids.insert(run_id.clone());
        }
    }
    for goal in &talk.goals {
        for run_id in &goal.runs {
            candidate_run_ids.insert(run_id.clone());
        }
    }
    for turn in &talk.turns {
        if let Some(run_id) = &turn.posted_by {
            candidate_run_ids.insert(run_id.clone());
        }
    }

    let task_id_from_talk = talk.id.strip_prefix("task-");
    let tasks = Queue::at(home.join("queue")).list();
    let exact_task = if let Some(id) = task_id_from_talk {
        let task = Queue::at(home.join("queue")).get(id)?;
        ensure!(
            task.id == id
                && (task.chat.as_deref() == Some(talk.id.as_str())
                    || (allow_unreserved_task_config && task.chat.is_none()))
                && paths_match(&task.repo, &talk.repo)
                && task.reassignments.is_empty()
                && !task.runs.is_empty(),
            "task repository ownership is not unambiguous; start a new conversation"
        );
        Some(task)
    } else {
        None
    };
    for task in &tasks {
        // Any existing task checkout is eligible only for exact unpruned
        // `.git/worktrees/*/gitdir` path matching (never name/URL guessing).
        if task.repo.is_dir() {
            unpruned_probe_repos.insert(task.repo.clone());
        }
        for reassignment in &task.reassignments {
            if reassignment.from.is_dir() {
                unpruned_probe_repos.insert(reassignment.from.clone());
            }
            if reassignment.to.is_dir() {
                unpruned_probe_repos.insert(reassignment.to.clone());
            }
        }

        let associated = task_id_from_talk == Some(task.id.as_str())
            || task.chat.as_deref() == Some(talk.id.as_str())
            || task.filed_by_chat() == Some(talk.id.as_str())
            || task.origin_chat.as_deref() == Some(talk.id.as_str());
        if !associated {
            continue;
        }
        for (idx, run_id) in task.runs.iter().enumerate() {
            let assigned_repo = assignment_repo_for_run(task, idx);
            // Exclude runs clearly assigned to another repository after a
            // reassignment, unless the run itself holds an exact
            // `foreign_checkout` match for `talk.repo`.
            if paths_match(assigned_repo, &talk.repo) {
                candidate_run_ids.insert(run_id.clone());
            } else if let Some(ev) = read_legacy_run(home, run_id)
                && ev
                    .foreign_checkout
                    .as_ref()
                    .is_some_and(|fc| paths_match(&fc.path, &talk.repo))
            {
                candidate_run_ids.insert(run_id.clone());
            }
        }
    }
    if let Some(task) = &exact_task {
        candidate_run_ids = task.runs.iter().cloned().collect();
    }

    for run_id in &candidate_run_ids {
        let Some(ev) = read_legacy_run(home, run_id) else {
            ensure!(
                exact_task.is_none(),
                "missing retained run `{run_id}`; start a new conversation"
            );
            continue;
        };
        if let Some(task) = &exact_task {
            ensure!(
                ev.origin.as_ref().and_then(|origin| origin.task.as_deref())
                    == Some(task.id.as_str()),
                "retained run `{run_id}` does not belong to the task; start a new conversation"
            );
        }
        let mut run_common_dirs = BTreeSet::new();
        if ev.repo.is_dir() {
            unpruned_probe_repos.insert(ev.repo.clone());
        }

        // Evidence A: exact `foreign_checkout.path` match with `talk.repo`.
        let fc_match = ev
            .foreign_checkout
            .as_ref()
            .filter(|fc| paths_match(&fc.path, &talk.repo));
        if let Some(fc) = fc_match {
            let mut found_fc_common = false;
            if let Some(common) = common_dir_from_worktree_git_dir(&fc.git_dir)
                && ev.repository_predates_run(&common)
                && repository_has_commit(&common, &fc.synced_head)
            {
                run_common_dirs.insert(common);
                found_fc_common = true;
            }
            if ev.repo.is_dir()
                && let Ok(Some(info)) = inspect_rev_parse(&ev.repo)
                && ev.repository_predates_run(&info.git_common_dir)
                && (found_fc_common
                    || ev.created_at.is_some_and(|at| {
                        unpruned_worktrees_match(&info.git_common_dir, &talk.repo, at)
                    }))
                && repository_has_commit(&info.git_common_dir, &fc.synced_head)
            {
                run_common_dirs.insert(info.git_common_dir);
            }
            for cand in &ev.candidates {
                if let Some(common) = retained_candidate_common_dir(cand, &ev, &talk.repo)
                    && repository_has_commit(&common, &fc.synced_head)
                {
                    run_common_dirs.insert(common);
                }
            }
        }

        // Evidence B: exact `run.repo` match with `talk.repo` + retained candidate worktree.
        if fc_match.is_none() && paths_match(&ev.repo, &talk.repo) {
            for cand in &ev.candidates {
                if let Some(common) = retained_candidate_common_dir(cand, &ev, &talk.repo) {
                    run_common_dirs.insert(common);
                }
            }
        }
        if exact_task.is_some() {
            ensure!(
                run_common_dirs.len() == 1,
                "retained run `{run_id}` has missing or conflicting repository evidence; start a new conversation"
            );
        }
        proven_common_dirs.extend(run_common_dirs);
    }

    // Evidence C: exact unpruned Git worktree admin path match across existing
    // checkouts known to this home or configured machine `[repos] roots`.
    if let Some(machine_cfg) = crate::config::Config::machine_layer()
        && let Ok(cfg) = crate::config::Config::load_layers(&[machine_cfg])
        && !cfg.repos.roots.is_empty()
    {
        for repo in crate::repos::scan(&cfg.repos.roots) {
            unpruned_probe_repos.insert(repo.path);
        }
    }
    for repo in &unpruned_probe_repos {
        if let Some(common) = probe_unpruned_checkout(repo, &talk.repo, talk.created_at) {
            proven_common_dirs.insert(common);
        }
    }

    match proven_common_dirs.len() {
        0 => bail!(
            "saved working directory `{}` no longer exists and no unambiguous Git repository \
             could be proven from retained metadata for chat `{}`. Restore the checkout or \
             start a new conversation in the canonical repository.",
            talk.repo.display(),
            talk.short()
        ),
        1 => {
            let common_dir = proven_common_dirs.into_iter().next().expect("one match");
            let canonical_checkout = find_canonical_checkout(&common_dir).with_context(|| {
                format!(
                    "saved working directory `{}` was removed and repository `{}` has no valid \
                     canonical working tree",
                    talk.repo.display(),
                    common_dir.display()
                )
            })?;
            let root_commit = inspect_root_commit(&common_dir);
            let incarnation = incarnation(&common_dir).with_context(|| format!(
                "repository `{}` has no usable filesystem identity; restore the original checkout or start a new conversation",
                common_dir.display()
            ))?;
            Ok(ResolvedCwd {
                cwd: canonical_checkout.clone(),
                identity: Some(RepoIdentity {
                    worktree: None,
                    incarnation: Some(incarnation),
                    git_common_dir: common_dir.clone(),
                    canonical_checkout: Some(canonical_checkout.clone()),
                    root_commit,
                }),
                recovered: Some(RecoveryOutcome {
                    git_common_dir: common_dir,
                    canonical_checkout,
                    source: CwdRecoverySource::LegacyMetadata,
                }),
            })
        }
        _ => {
            let listed = proven_common_dirs
                .iter()
                .map(|p| format!("`{}`", p.display()))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "saved working directory `{}` no longer exists and retained metadata maps it \
                 ambiguously to multiple repositories ({listed}); refusing to guess for chat `{}`. \
                 Start a new conversation in the intended repository.",
                talk.repo.display(),
                talk.short()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{self, Invocation, SeatState};
    use crate::config::{AgentKind, AgentSpec, Config, Graph};
    use crate::queue::{Queue, Reassignment, Source, Task};
    use crate::talk::{self, Talks};
    use std::collections::BTreeMap;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap_or_else(|e| panic!("run git {args:?} in {}: {e}", dir.display()));
        assert!(
            out.status.success(),
            "git {args:?} failed in {}: stdout={} stderr={}",
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Create a real Git repository with a bare `origin` remote and committed
    /// `magi.toml` on `origin/main` so `Config::discover` exercises the real
    /// remote-base path.
    fn init_repo_with_origin(root: &Path, name: &str, magi_toml: &str) -> (PathBuf, PathBuf) {
        let bare = root.join(format!("{name}.origin.git"));
        let repo = root.join(name);
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&bare, &["init", "--bare", "-b", "main"]);
        git_ok(&repo, &["init", "-b", "main"]);
        git_ok(&repo, &["config", "user.name", "Test"]);
        git_ok(&repo, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(repo.join("magi.toml"), magi_toml).unwrap();
        git_ok(&repo, &["add", "magi.toml"]);
        git_ok(&repo, &["commit", "-m", "init"]);
        git_ok(
            &repo,
            &["remote", "add", "origin", &crate::git::path_arg(&bare)],
        );
        git_ok(&repo, &["push", "-u", "origin", "main"]);
        git_ok(&repo, &["remote", "set-head", "origin", "main"]);
        (repo.canonicalize().unwrap(), bare.canonicalize().unwrap())
    }

    fn add_worktree(repo: &Path, wt_path: &Path, branch: &str) -> PathBuf {
        if let Some(parent) = wt_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        git_ok(
            repo,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                &crate::git::path_arg(wt_path),
                "main",
            ],
        );
        wt_path.canonicalize().unwrap()
    }

    fn remove_worktree(repo: &Path, wt_path: &Path, prune: bool) {
        let _ = std::process::Command::new("git")
            .args([
                "worktree",
                "remove",
                "--force",
                &crate::git::path_arg(wt_path),
            ])
            .current_dir(repo)
            .output();
        if wt_path.exists() {
            std::fs::remove_dir_all(wt_path).unwrap();
        }
        if prune {
            git_ok(repo, &["worktree", "prune"]);
        }
    }

    /// Cross-platform mock `command` agent that logs its actual working
    /// directory, `MAGI_ALLOW_WRITE`, and full prompt to a trace directory for
    /// chat turns (`MAGI_NODE=chat`), while answering `talk-title` separately.
    fn trace_agent(dir: &Path, id: &str, trace_dir: &Path, reply: &str) -> AgentSpec {
        std::fs::create_dir_all(trace_dir).unwrap();
        let script = dir.join(format!("mock-{id}.sh"));
        let body = format!(
            "#!/bin/sh\n\
             if [ \"${{MAGI_NODE:-}}\" = \"talk-title\" ]; then\n\
               cat >/dev/null\n\
               if pwd -W >/dev/null 2>&1; then pwd -W > \"{trace}/title.cwd\"; else pwd > \"{trace}/title.cwd\"; fi\n\
               printf '{{\"title\":\"テスト会話\"}}\\n'\n\
               exit 0\n\
             fi\n\
             n=0\n\
             while [ -f \"{trace}/$n.cwd\" ]; do n=$((n+1)); done\n\
             if pwd -W >/dev/null 2>&1; then pwd -W > \"{trace}/$n.cwd\"; else pwd > \"{trace}/$n.cwd\"; fi\n\
             printf '%s' \"${{MAGI_ALLOW_WRITE:-}}\" > \"{trace}/$n.write\"\n\
             cat > \"{trace}/$n.prompt\"\n\
             printf '%s\\n' \"$MOCK_REPLY\"\n",
            trace = crate::git::path_arg(trace_dir)
        );
        std::fs::write(&script, body).unwrap();
        AgentSpec {
            id: id.to_owned(),
            kind: AgentKind::Command,
            model: None,
            command: vec!["sh".to_owned(), crate::git::path_arg(&script)],
            extra_args: Vec::new(),
            env: BTreeMap::from([("MOCK_REPLY".to_owned(), reply.to_owned())]),
            prompt_delivery: None,
            max_turn_secs: None,
        }
    }

    fn cfg_with(spec: AgentSpec) -> Config {
        Config {
            agents: vec![spec],
            graph: Graph {
                language: "en".to_owned(),
                sessions: true,
                ..Graph::default()
            },
            ..Config::default()
        }
    }

    fn mock_omp_spec(dir: &Path, id: &str, trace_dir: &Path) -> AgentSpec {
        std::fs::create_dir_all(trace_dir).unwrap();
        let bin = dir.join("mock-omp-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sh_script = bin.join("omp-rpc.sh");
        // Cross-platform mock `omp --mode rpc` implemented in POSIX sh.
        let body = format!(
            r#"#!/bin/sh
trace="{trace}"
if [ "${{MAGI_NODE:-}}" = "talk-title" ]; then
  cat >/dev/null
  printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"{{\"title\":\"RPCテスト\"}}"}}]}}}}\n'
  exit 0
fi
n=0
while [ -f "$trace/$n.cwd" ]; do n=$((n+1)); done
if pwd -W >/dev/null 2>&1; then pwd -W > "$trace/$n.cwd"; else pwd > "$trace/$n.cwd"; fi
printf '%s\n' "$@" > "$trace/$n.args"
printf '%s' "${{MAGI_ALLOW_WRITE:-}}" > "$trace/$n.write"
sess="omp-sess-$n"
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then
    sess="$a"
  fi
  prev="$a"
done
printf '{{"type":"ready"}}\n'
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '{{"id":"state","type":"response","success":true,"data":{{"sessionId":"%s"}}}}\n' "$sess"
      ;;
    *'"type":"prompt"'*)
      pid=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
      printf '%s\n' "$line" >> "$trace/$n.prompts"
      printf '{{"id":"%s","type":"response","success":true}}\n' "$pid"
      printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"rpc-reply-%s-%s"}}]}}}}\n' "$n" "$sess"
      printf '{{"id":"%s","type":"prompt_result","status":"ok"}}\n' "$pid"
      printf '{{"type":"session_settled"}}\n'
      ;;
    *'"type":"abort"'*)
      printf '{{"id":"abort","type":"response","success":true}}\n'
      ;;
  esac
done
"#,
            trace = crate::git::path_arg(trace_dir)
        );
        std::fs::write(&sh_script, body).unwrap();
        #[cfg(windows)]
        {
            let cmd_path = bin.join("omp.cmd");
            std::fs::write(
                &cmd_path,
                format!(
                    "@echo off\r\nsh \"{}\" %*\r\n",
                    crate::git::path_arg(&sh_script)
                ),
            )
            .unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let omp_path = bin.join("omp");
            std::fs::write(
                &omp_path,
                format!(
                    "#!/bin/sh\nexec sh \"{}\" \"$@\"\n",
                    crate::git::path_arg(&sh_script)
                ),
            )
            .unwrap();
            std::fs::set_permissions(&omp_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path_env = std::env::join_paths(paths)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        AgentSpec {
            id: id.to_owned(),
            kind: AgentKind::Omp,
            model: None,
            command: Vec::new(),
            extra_args: Vec::new(),
            env: BTreeMap::from([("PATH".to_owned(), path_env)]),
            prompt_delivery: None,
            max_turn_secs: None,
        }
    }

    fn write_legacy_talk_json(talks: &Talks, id: &str, repo: &Path, agent: &str, seat: SeatState) {
        std::fs::create_dir_all(talks.root()).unwrap();
        let now = Timestamp::now();
        let json = serde_json::json!({
            "schema": talk::SCHEMA,
            "id": id,
            "repo": repo,
            "agent": agent,
            "status": "open",
            "turns": [
                {
                    "sender": "operator",
                    "who": "operator",
                    "body": "prior message in worktree",
                    "at": now,
                    "attachments": []
                },
                {
                    "sender": "persona",
                    "who": "agent",
                    "body": "prior reply in worktree",
                    "at": now,
                    "attachments": []
                }
            ],
            "created_at": now,
            "updated_at": now,
            "seat": seat,
        });
        std::fs::write(
            talks.path_of(id),
            serde_json::to_string_pretty(&json).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn begin_in_live_worktree_persists_repo_identity_and_keeps_live_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, _) =
            init_repo_with_origin(tmp.path(), "app", "[graph]\nlanguage = \"en\"\n");
        let wt = add_worktree(&canonical, &tmp.path().join("wt/feat-live"), "feat-live");
        let home = tmp.path().join("home");
        let talks = Talks::at(home.join("talks"));
        let trace = tmp.path().join("trace");
        let cfg = cfg_with(trace_agent(tmp.path(), "mock", &trace, "live ok"));

        let mut chat = talk::begin(&talks, &cfg, wt.clone(), Some("mock")).unwrap();
        let identity = chat
            .repo_identity
            .as_ref()
            .expect("durable repo_identity captured at creation");
        assert!(paths_match(
            &identity.git_common_dir,
            &canonical.join(".git")
        ));
        assert!(paths_match(
            identity.canonical_checkout.as_deref().unwrap(),
            &canonical
        ));
        assert!(identity.root_commit.is_some());

        let lease = talks.claim_turn(&chat.id).unwrap().unwrap();
        talk::say(&lease, &mut chat, &talks, &cfg, "check live", Vec::new())
            .await
            .unwrap();
        let ran_cwd = std::fs::read_to_string(trace.join("0.cwd")).unwrap();
        assert!(
            paths_match(Path::new(ran_cwd.trim()), &wt),
            "normal live worktree chat must stay in live worktree: got {ran_cwd}, expected {}",
            wt.display()
        );
        assert!(chat.cwd_recovery.is_none());
        assert!(paths_match(&chat.repo, &wt));
        git_ok(&wt, &["switch", "-c", "switched-branch"]);
        let mut chat = talks.get(&chat.id).unwrap();
        assert!(resident_cwd_compatible(&wt, &chat, Some(&home)));
        talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "check switched branch",
            Vec::new(),
        )
        .await
        .unwrap();
        assert!(paths_match(
            Path::new(std::fs::read_to_string(trace.join("1.cwd")).unwrap().trim()),
            &wt
        ));
        remove_worktree(&canonical, &wt, true);
        let recreated = add_worktree(&canonical, &wt, "different-branch");
        let saved = talks.get(&chat.id).unwrap();
        assert!(paths_match(&recreated, &saved.repo));
        assert!(!resident_cwd_compatible(&recreated, &saved, Some(&home)));
        let err = resolve(&saved, Some(&home), true).unwrap_err().to_string();
        assert!(err.contains("worktree registration changed"), "{err}");
    }

    #[tokio::test]
    async fn legacy_chat_backfills_identity_on_live_turn_then_recovers_and_resumes_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, _) =
            init_repo_with_origin(tmp.path(), "app", "[graph]\nlanguage = \"en\"\n");
        let wt = add_worktree(&canonical, &tmp.path().join("wt/feat-bf"), "feat-bf");
        let home = tmp.path().join("home");
        let talks = Talks::at(home.join("talks"));
        let trace = tmp.path().join("trace");
        let cfg = cfg_with(trace_agent(tmp.path(), "mock", &trace, "ok"));

        let mut old_seat = SeatState::new("talk", "mock", 1);
        old_seat.turns = 1;
        write_legacy_talk_json(&talks, "legacy-backfill", &wt, "mock", old_seat);

        // Turn 1 while worktree is alive: executes in wt and backfills repo_identity.
        let mut chat = talks.get("legacy-backfill").unwrap();
        assert!(chat.repo_identity.is_none());
        let lease = talks.claim_turn(&chat.id).unwrap().unwrap();
        talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "turn while live",
            Vec::new(),
        )
        .await
        .unwrap();
        let after_live = talks.get(&chat.id).unwrap();
        assert!(
            after_live.repo_identity.is_some(),
            "live turn backfills repo_identity"
        );
        assert!(after_live.cwd_recovery.is_none());
        let cwd0 = std::fs::read_to_string(trace.join("0.cwd")).unwrap();
        assert!(paths_match(Path::new(cwd0.trim()), &wt));

        // Delete and prune the worktree.
        remove_worktree(&canonical, &wt, true);
        assert!(!wt.exists());

        // Turn 2 after deletion: recovers to canonical checkout with one-time notice.
        let mut chat = talks.get(&chat.id).unwrap();
        talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "turn after delete",
            Vec::new(),
        )
        .await
        .unwrap();
        assert!(!wt.exists(), "deleted worktree must never be recreated");
        let cwd1 = std::fs::read_to_string(trace.join("1.cwd")).unwrap();
        assert!(
            paths_match(Path::new(cwd1.trim()), &canonical),
            "expected canonical {}, got {cwd1}",
            canonical.display()
        );
        let after_rec = talks.get(&chat.id).unwrap();
        assert!(
            paths_match(&after_rec.repo, &wt),
            "Talk.repo remains original path"
        );
        let rec = after_rec.cwd_recovery.as_ref().expect("recovery recorded");
        assert_eq!(rec.source, CwdRecoverySource::SavedIdentity);
        assert!(rec.notice_posted);
        assert!(rec.previous_session.is_some());
        assert!(rec.migration_reason.is_some());
        let notices_after_2 = after_rec
            .turns
            .iter()
            .filter(|t| t.body.contains("saved worktree"))
            .count();
        assert_eq!(notices_after_2, 1, "one-time recovery notice");

        // Turn 3 in canonical checkout: continues without duplicate notice or second migration.
        let mut chat = after_rec;
        talk::say(&lease, &mut chat, &talks, &cfg, "turn 3", Vec::new())
            .await
            .unwrap();
        let after_3 = talks.get(&chat.id).unwrap();
        let notices_after_3 = after_3
            .turns
            .iter()
            .filter(|t| t.body.contains("saved worktree"))
            .count();
        assert_eq!(
            notices_after_3, 1,
            "notice must not repeat on subsequent turns"
        );
        let prompt2 = std::fs::read_to_string(trace.join("2.prompt")).unwrap();
        assert!(
            !prompt2.contains("# Session continuity notice"),
            "subsequent turn in same recovered cwd must resume, not migrate again"
        );
    }

    #[tokio::test]
    async fn legacy_task_chat_recovers_from_retained_review_worktree_and_preserves_landing() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, _) = init_repo_with_origin(
            tmp.path(),
            "omp-term.nvim",
            "[graph]\nlanguage = \"en\"\n[talk]\nallow_write = true\n",
        );
        let wt = add_worktree(
            &canonical,
            &tmp.path().join("wt/omp-term.nvim/fix-switch-from-prompt"),
            "fix-switch-from-prompt",
        );
        let review_wt = add_worktree(
            &canonical,
            &tmp.path().join("wt/magi/ad64/review"),
            "magi/ad64/review",
        );

        let home = tmp.path().join("home");
        let talks = Talks::at(home.join("talks"));
        let queue = Queue::at(home.join("queue"));

        let task_id = "20261206-145620-70ce";
        let run_id = "20261206-145717-ad64";
        let talk_id = format!("task-{task_id}");

        let mut task = Task::new(
            "Review branch".into(),
            "review fix-switch-from-prompt".into(),
            wt.clone(),
            Source::Human,
        );
        task.id = task_id.to_owned();
        task.runs.push(run_id.to_owned());
        task.chat = Some(talk_id.clone());
        queue.put(&mut task).unwrap();

        let run_dir = home.join("runs").join(run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let run_json = serde_json::json!({
            "schema": crate::run::SCHEMA,
            "id": run_id,
            "created_at": Timestamp::now(),
            "events": [{"at": Timestamp::now(), "node": "start", "message": "review-only run fixture"}],
            "repo": wt,
            "origin": {"task": task_id},
            "base_branch": "main",
            "base_commit": git_ok(&canonical, &["rev-parse", "HEAD"]),
            "pr_head": "fix-switch-from-prompt",
            "pr_pushed_head": "1111111111111111111111111111111111111111",
            "candidates": [{
                "index": 0,
                "label": "A",
                "agent": "existing-branch",
                "branch": "magi/ad64/review",
                "worktree": review_wt
            }]
        });
        let run_path = run_dir.join("run.json");
        let run_before = serde_json::to_string_pretty(&run_json).unwrap();
        std::fs::write(&run_path, &run_before).unwrap();

        let mut old_seat = SeatState::new("talk", "mock", 7);
        old_seat.turns = 1;
        old_seat.captured_session = Some("old-session-id".into());
        write_legacy_talk_json(&talks, &talk_id, &wt, "mock", old_seat);

        // Delete AND prune the saved worktree; canonical checkout and retained review worktree remain.
        remove_worktree(&canonical, &wt, true);
        assert!(!wt.exists());
        assert!(canonical.is_dir());
        assert!(review_wt.is_dir());

        // Config discovery via Talk::config_in succeeds from origin/main through canonical checkout.
        let mut chat = talks.get(&talk_id).unwrap();
        let mut wrong_owner = run_json.clone();
        wrong_owner["origin"]["task"] = serde_json::json!("another-task");
        std::fs::write(&run_path, wrong_owner.to_string()).unwrap();
        assert!(resolve(&chat, Some(&home), false).is_err());
        std::fs::remove_file(&run_path).unwrap();
        assert!(resolve(&chat, Some(&home), false).is_err());
        std::fs::write(&run_path, &run_before).unwrap();
        let discovered = chat
            .config_in(Some(&home))
            .expect("legacy chat discovers config via recovered canonical checkout");
        assert_eq!(discovered.graph.language, "en");
        assert!(discovered.talk.allow_write);

        let trace = tmp.path().join("trace");
        let mut cfg = cfg_with(trace_agent(tmp.path(), "mock", &trace, "recovered reply"));
        cfg.talk.write_confirmation = crate::config::WriteConfirmation::Operator;
        let lease = talks.claim_turn(&chat.id).unwrap().unwrap();
        talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "please inspect the PR status",
            Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(trace.join("0.write")).unwrap(), "0");

        assert!(!wt.exists(), "deleted worktree must not be recreated");
        let ran_cwd = std::fs::read_to_string(trace.join("0.cwd")).unwrap();
        assert!(
            paths_match(Path::new(ran_cwd.trim()), &canonical),
            "must execute in canonical checkout {}, got {ran_cwd}",
            canonical.display()
        );
        let prompt = std::fs::read_to_string(trace.join("0.prompt")).unwrap();
        assert!(prompt.contains("# Session continuity notice"));
        assert!(prompt.contains("do not replay"));
        assert!(prompt.contains("prior message in worktree"));
        assert!(prompt.contains("please inspect the PR status"));
        assert!(prompt.contains("Read-only: the original checkout was removed"));

        let saved = talks.get(&talk_id).unwrap();
        assert_eq!(saved.id, talk_id);
        assert!(
            paths_match(&saved.repo, &wt),
            "Talk.repo control scope preserved"
        );
        assert_eq!(
            saved.cwd_recovery.as_ref().unwrap().source,
            CwdRecoverySource::LegacyMetadata
        );
        assert_eq!(
            saved
                .cwd_recovery
                .as_ref()
                .unwrap()
                .previous_session
                .as_ref()
                .unwrap()
                .captured_session
                .as_deref(),
            Some("old-session-id")
        );

        // Task landing metadata (RunState and Task) remained completely untouched.
        assert_eq!(std::fs::read_to_string(&run_path).unwrap(), run_before);
        let task_after = queue.get(task_id).unwrap();
        assert!(paths_match(&task_after.repo, &wt));
        assert_eq!(task_after.runs, vec![run_id]);
        let err = talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "/apply change the checkout",
            Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("direct changes require a new chat"));
        assert!(!trace.join("1.cwd").exists());
    }

    #[test]
    fn completion_chat_recovers_before_reservation() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, _) = init_repo_with_origin(
            tmp.path(),
            "repo",
            "[[agents]]\nid = \"w\"\nkind = \"command\"\ncommand = [\"w\"]\n[roles]\nchatter = [\"w\"]\n",
        );
        let wt = add_worktree(&repo, &tmp.path().join("wt/task"), "task-branch");
        let review = add_worktree(&repo, &tmp.path().join("wt/review"), "review-branch");
        let home = tmp.path().join("home");
        let queue = Queue::at(home.join("queue"));
        let talks = Talks::at(home.join("talks"));
        let mut task = Task::new("t".into(), "work".into(), wt.clone(), Source::Human);
        task.start("run-1".into());
        let ctx = crate::queue::CompletionContext::new(
            crate::queue::CompletionActor::DaemonSettle,
            None,
            &home,
            &task,
        );
        task.succeed(ctx);
        queue.put(&mut task).unwrap();
        let run_dir = home.join("runs/run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("run.json"),
            serde_json::json!({
                "id": "run-1",
                "created_at": Timestamp::now(),
                "events": [{"at": Timestamp::now(), "node": "prep", "message": "1 candidates, 0 judges, base fixture"}],
                "origin": {"task": task.id},
                "repo": wt,
                "base_commit": git_ok(&repo, &["rev-parse", "HEAD"]),
                "candidates": [{"worktree": review, "branch": "review-branch"}]
            })
            .to_string(),
        )
        .unwrap();
        remove_worktree(&repo, &wt, true);
        let id = format!("task-{}", task.id);
        assert!(task.chat.is_none());
        assert!(resolve(&talk::probe_talk(&id, wt.clone()), Some(&home), false).is_err());
        assert_eq!(
            crate::chat_notify::sweep(&queue, &talks, &home, None),
            vec![id.clone()]
        );
        let saved = queue.get(&task.id).unwrap();
        assert_eq!(saved.chat.as_deref(), Some(id.as_str()));
        assert_eq!(
            saved.chat_reservation,
            crate::queue::ChatReservation::Established
        );
        let chat = talks.get(&id).unwrap();
        assert!(paths_match(&chat.repo, &wt));
        assert!(paths_match(
            &resolve(&chat, Some(&home), false).unwrap().cwd,
            &repo
        ));
        assert_eq!(chat.pending_messages.len(), 1);
        assert!(crate::chat_notify::sweep(&queue, &talks, &home, None).is_empty());
    }

    #[test]
    fn completion_chat_uses_saved_identity_after_all_worktrees_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, _) = init_repo_with_origin(
            tmp.path(),
            "repo",
            "[[agents]]\nid = \"w\"\nkind = \"command\"\ncommand = [\"w\"]\n[roles]\nchatter = [\"w\"]\n",
        );
        let wt = add_worktree(&repo, &tmp.path().join("wt/task"), "task-branch");
        let review = add_worktree(&repo, &tmp.path().join("wt/review"), "review-branch");
        let home = tmp.path().join("home");
        let queue = Queue::at(home.join("queue"));
        let talks = Talks::at(home.join("talks"));
        let mut task = Task::new("t".into(), "work".into(), wt.clone(), Source::Human);
        let id = format!("task-{}", task.id);
        task.chat = Some(id.clone());
        task.chat_reservation = crate::queue::ChatReservation::Established;
        task.start("run-1".into());
        let chat = crate::task_chat::destination_in(&talks, &wt, &id).unwrap();
        assert!(chat.repo_identity.is_some());
        let ctx = crate::queue::CompletionContext::new(
            crate::queue::CompletionActor::DaemonSettle,
            None,
            &home,
            &task,
        );
        task.succeed(ctx);
        queue.put(&mut task).unwrap();
        let run_dir = home.join("runs/run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("run.json"),
            serde_json::json!({
                "id": "run-1",
                "origin": {"task": task.id},
                "repo": wt,
                "base_commit": git_ok(&repo, &["rev-parse", "HEAD"]),
                "candidates": [{"worktree": review, "branch": "review-branch"}]
            })
            .to_string(),
        )
        .unwrap();
        remove_worktree(&repo, &wt, true);
        remove_worktree(&repo, &review, true);
        assert!(resolve(&talk::probe_talk(&id, wt.clone()), Some(&home), false).is_err());
        assert_eq!(
            crate::chat_notify::sweep(&queue, &talks, &home, None),
            vec![id.clone()]
        );
        assert_eq!(talks.get(&id).unwrap().pending_messages.len(), 1);
        assert!(queue.get(&task.id).unwrap().chat_notice_due().is_none());
        assert!(crate::chat_notify::sweep(&queue, &talks, &home, None).is_empty());
        task.repo = tmp.path().join("other-missing");
        assert!(resolve_task_repo_for_config(&home, &task).is_err());
    }

    #[test]
    fn legacy_chat_recovers_from_foreign_checkout_and_unpruned_git_admin() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, origin) =
            init_repo_with_origin(tmp.path(), "repo-fc", "[graph]\nlanguage = \"en\"\n");
        let wt_fc = add_worktree(&canonical, &tmp.path().join("wt/fc"), "fc-branch");
        let wt_unpruned = add_worktree(
            &canonical,
            &tmp.path().join("wt/unpruned"),
            "unpruned-branch",
        );
        let fc_git_dir = PathBuf::from(git_ok(&wt_fc, &["rev-parse", "--absolute-git-dir"]))
            .canonicalize()
            .unwrap();

        let home = tmp.path().join("home");
        let talks = Talks::at(home.join("talks"));
        let queue = Queue::at(home.join("queue"));

        // Case 1: ForeignCheckout match after worktree deletion + prune + folded candidates.
        let mut task_fc = Task::new("FC".into(), "fc".into(), wt_fc.clone(), Source::Human);
        task_fc.id = "20261206-000001-aaaa".into();
        task_fc.runs.push("20261206-000002-bbbb".into());
        task_fc.chat = Some("task-20261206-000001-aaaa".into());
        queue.put(&mut task_fc).unwrap();
        let run_dir = home.join("runs/20261206-000002-bbbb");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("run.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "id": "20261206-000002-bbbb",
                "created_at": Timestamp::now(),
                "origin": {"task": task_fc.id},
                "repo": canonical,
                "foreign_checkout": {
                    "branch": "fc-branch",
                    "path": wt_fc,
                    "git_dir": fc_git_dir,
                    "synced_head": git_ok(&wt_fc, &["rev-parse", "HEAD"])
                },
                "candidates": []
            }))
            .unwrap(),
        )
        .unwrap();
        write_legacy_talk_json(
            &talks,
            "task-20261206-000001-aaaa",
            &wt_fc,
            "mock",
            SeatState::new("talk", "mock", 1),
        );
        remove_worktree(&canonical, &wt_fc, true);
        let chat_fc = talks.get("task-20261206-000001-aaaa").unwrap();
        let res_fc = resolve(&chat_fc, Some(&home), false).expect("recover via foreign_checkout");
        assert!(paths_match(&res_fc.cwd, &canonical));
        assert_eq!(
            res_fc.recovered.unwrap().source,
            CwdRecoverySource::LegacyMetadata
        );
        let mut saved_chat = chat_fc.clone();
        saved_chat.repo_identity = res_fc.identity;
        let mut saved_chat: Talk =
            serde_json::from_str(&serde_json::to_string(&saved_chat).unwrap()).unwrap();
        let next = resolve(&saved_chat, Some(&home), false).unwrap();
        assert!(paths_match(&next.cwd, &canonical));
        assert_eq!(
            next.recovered.unwrap().source,
            CwdRecoverySource::SavedIdentity
        );
        saved_chat.repo_identity.as_mut().unwrap().incarnation = None;
        let err = resolve(&saved_chat, Some(&home), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no recorded filesystem identity"), "{err}");

        // Case 2: Unpruned Git worktree admin exact path match (no runs, only another task in canonical).
        let mut canonical_task = Task::new(
            "Other".into(),
            "other".into(),
            canonical.clone(),
            Source::Human,
        );
        canonical_task.id = "20261206-000003-cccc".into();
        queue.put(&mut canonical_task).unwrap();
        write_legacy_talk_json(
            &talks,
            "standalone-unpruned",
            &wt_unpruned,
            "mock",
            SeatState::new("talk", "mock", 2),
        );
        // Remove directory WITHOUT pruning Git worktree admin!
        std::fs::remove_dir_all(&wt_unpruned).unwrap();
        assert!(!wt_unpruned.exists());
        let chat_unpruned = talks.get("standalone-unpruned").unwrap();
        let res_unpruned = resolve(&chat_unpruned, Some(&home), false)
            .expect("recover via unpruned .git/worktrees/*/gitdir exact path");
        assert!(paths_match(&res_unpruned.cwd, &canonical));

        // A replacement clone at the recorded administration path shares
        // every commit, but did not exist when the original run started.
        let head = git_ok(&canonical, &["rev-parse", "HEAD"]);
        std::fs::rename(&canonical, tmp.path().join("old-canonical")).unwrap();
        git_ok(
            tmp.path(),
            &[
                "clone",
                &crate::git::path_arg(&origin),
                &crate::git::path_arg(&canonical),
            ],
        );
        assert!(repository_has_commit(&canonical.join(".git"), &head));
        assert!(resolve(&chat_fc, Some(&home), false).is_err());
    }

    #[test]
    fn legacy_unpruned_registration_reused_by_another_repository_is_not_proof() {
        let tmp = tempfile::tempdir().unwrap();
        let (original, _) = init_repo_with_origin(tmp.path(), "original", "");
        let (other, _) = init_repo_with_origin(tmp.path(), "other", "");
        let wt = add_worktree(&original, &tmp.path().join("wt/chat"), "chat");
        let home = tmp.path().join("home");
        let queue = Queue::at(home.join("queue"));
        let talks = Talks::at(home.join("talks"));
        for repo in [&original, &other] {
            queue
                .put(&mut Task::new(
                    "known".into(),
                    "known".into(),
                    repo.clone(),
                    Source::Human,
                ))
                .unwrap();
        }
        write_legacy_talk_json(
            &talks,
            "legacy-reused",
            &wt,
            "mock",
            SeatState::new("talk", "mock", 1),
        );
        let chat = talks.get("legacy-reused").unwrap();
        std::fs::remove_dir_all(&wt).unwrap();
        assert!(paths_match(
            &resolve(&chat, Some(&home), false).unwrap().cwd,
            &original
        ));
        git_ok(&original, &["worktree", "prune"]);
        let reused = add_worktree(&other, &wt, "chat");
        std::fs::remove_dir_all(reused).unwrap();
        assert!(resolve(&chat, Some(&home), false).is_err());
    }

    #[test]
    fn legacy_recovery_excludes_reassigned_runs_and_refuses_missing_ambiguous_replaced_bare_incomplete()
     {
        let tmp = tempfile::tempdir().unwrap();
        let (repo_a, _) =
            init_repo_with_origin(tmp.path(), "repo-a", "[graph]\nlanguage = \"en\"\n");
        let (repo_b, _) =
            init_repo_with_origin(tmp.path(), "repo-b", "[graph]\nlanguage = \"en\"\n");
        let wt_a = add_worktree(&repo_a, &tmp.path().join("wt/shared-name"), "branch-a");
        let review_a = add_worktree(&repo_a, &tmp.path().join("wt/rev-a"), "rev-a");
        let review_b = add_worktree(&repo_b, &tmp.path().join("wt/rev-b"), "rev-b");

        let home = tmp.path().join("home");
        let talks = Talks::at(home.join("talks"));
        let queue = Queue::at(home.join("queue"));

        // 1. Reassigned tasks cannot establish legacy chat ownership.
        let mut reassigned = Task::new(
            "Reassigned".into(),
            "do work".into(),
            repo_b.clone(),
            Source::Human,
        );
        reassigned.id = "20261206-000010-1111".into();
        reassigned.chat = Some("task-20261206-000010-1111".into());
        reassigned.runs = vec!["20261206-000011-aaaa".into(), "20261206-000012-bbbb".into()];
        reassigned.reassignments.push(Reassignment {
            from: wt_a.clone(),
            to: repo_b.clone(),
            actor: "web".into(),
            at: Timestamp::now(),
            run_boundary: 1,
        });
        queue.put(&mut reassigned).unwrap();
        for (id, repo, cand_wt) in [
            ("20261206-000011-aaaa", &wt_a, &review_a),
            ("20261206-000012-bbbb", &repo_b, &review_b),
        ] {
            let dir = home.join("runs").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("run.json"),
                serde_json::to_string(&serde_json::json!({
                    "id": id,
                    "repo": repo,
                    "candidates": [{"worktree": cand_wt}]
                }))
                .unwrap(),
            )
            .unwrap();
        }
        write_legacy_talk_json(
            &talks,
            "task-20261206-000010-1111",
            &wt_a,
            "mock",
            SeatState::new("talk", "mock", 1),
        );
        remove_worktree(&repo_a, &wt_a, true);
        let chat_reassigned = talks.get("task-20261206-000010-1111").unwrap();
        assert!(resolve(&chat_reassigned, Some(&home), false).is_err());

        // 2. Ambiguous legacy metadata: two runs with same deleted `repo` path pointing to repo_a and repo_b.
        let wt_ambig = tmp.path().join("wt/deleted-ambig");
        let mut ambig_task = Task::new(
            "Ambig".into(),
            "ambig".into(),
            wt_ambig.clone(),
            Source::Human,
        );
        ambig_task.id = "20261206-000020-2222".into();
        ambig_task.chat = Some("task-20261206-000020-2222".into());
        ambig_task.runs = vec!["20261206-000021-aaaa".into(), "20261206-000022-bbbb".into()];
        queue.put(&mut ambig_task).unwrap();
        for (id, cand_wt, branch) in [
            ("20261206-000021-aaaa", &review_a, "rev-a"),
            ("20261206-000022-bbbb", &review_b, "rev-b"),
        ] {
            let dir = home.join("runs").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("run.json"),
                serde_json::to_string(&serde_json::json!({
                    "id": id,
                    "created_at": Timestamp::now(),
                    "origin": {"task": ambig_task.id},
                    "repo": wt_ambig,
                    "foreign_checkout": {
                        "path": wt_ambig,
                        "git_dir": PathBuf::from(git_ok(cand_wt, &["rev-parse", "--absolute-git-dir"])),
                        "synced_head": git_ok(cand_wt, &["rev-parse", "HEAD"])
                    },
                    "base_commit": git_ok(cand_wt, &["rev-parse", "HEAD"]),
                    "candidates": [{"worktree": cand_wt, "branch": branch}]
                }))
                .unwrap(),
            )
            .unwrap();
        }
        write_legacy_talk_json(
            &talks,
            "task-20261206-000020-2222",
            &wt_ambig,
            "mock",
            SeatState::new("talk", "mock", 1),
        );
        let err = resolve(
            &talks.get("task-20261206-000020-2222").unwrap(),
            Some(&home),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("multiple repositories"), "got: {err}");

        // 3. Missing worktree with no metadata (never guesses by name or unrelated shared-chat tasks).
        let wt_unknown = tmp.path().join("wt/repo-a"); // same basename as repo-a!
        write_legacy_talk_json(
            &talks,
            "shared-no-proof",
            &wt_unknown,
            "mock",
            SeatState::new("talk", "mock", 1),
        );
        let mut unrelated_filed = Task::new(
            "Filed".into(),
            "x".into(),
            repo_b.clone(),
            Source::Agent {
                run: "shared-no-proof".into(),
                node: crate::queue::CHAT_NODE.into(),
            },
        );
        unrelated_filed.id = "20261206-000030-3333".into();
        queue.put(&mut unrelated_filed).unwrap();
        let err = resolve(&talks.get("shared-no-proof").unwrap(), Some(&home), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no unambiguous Git repository"), "got: {err}");

        // 4. Replaced checkout at saved worktree path (different git repo created at same path).
        let wt_rep = add_worktree(&repo_a, &tmp.path().join("wt/replaced"), "rep-branch");
        let id_rep = inspect_checkout(&wt_rep).unwrap().unwrap();
        remove_worktree(&repo_a, &wt_rep, true);
        std::fs::create_dir_all(&wt_rep).unwrap();
        git_ok(&wt_rep, &["init", "-b", "main"]);
        let mut talk_rep = talk::probe_talk("replaced-wt", wt_rep.clone());
        talk_rep.repo_identity = Some(id_rep);
        let err = resolve(&talk_rep, Some(&home), false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("replaced by a different Git repository"),
            "got: {err}"
        );

        // 5. Replaced canonical checkout IN PLACE (`rm -rf && git init` at exact same path).
        let (repo_c, _) =
            init_repo_with_origin(tmp.path(), "repo-c", "[graph]\nlanguage = \"en\"\n");
        let wt_c = add_worktree(&repo_c, &tmp.path().join("wt/c"), "c-branch");
        let id_c = inspect_checkout(&wt_c).unwrap().unwrap();
        remove_worktree(&repo_c, &wt_c, true);
        std::fs::remove_dir_all(&repo_c).unwrap();
        std::fs::create_dir_all(&repo_c).unwrap();
        git_ok(&repo_c, &["init", "-b", "main"]);
        git_ok(&repo_c, &["config", "user.name", "Other"]);
        git_ok(&repo_c, &["config", "user.email", "other@example.invalid"]);
        git_ok(
            &repo_c,
            &["commit", "--allow-empty", "-m", "unrelated root"],
        );
        let mut talk_c = talk::probe_talk("replaced-canonical", wt_c.clone());
        talk_c.repo_identity = Some(id_c);
        let err = resolve(&talk_c, Some(&home), false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("replaced at the same path") || err.contains("recorded root commit"),
            "got: {err}"
        );

        // 6. Bare repository has no canonical non-bare checkout.
        let bare = tmp.path().join("only-bare.git");
        std::fs::create_dir_all(&bare).unwrap();
        git_ok(&bare, &["init", "--bare", "-b", "main"]);
        let seed = tmp.path().join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git_ok(&seed, &["init", "-b", "main"]);
        git_ok(&seed, &["config", "user.name", "T"]);
        git_ok(&seed, &["config", "user.email", "t@example.invalid"]);
        git_ok(&seed, &["commit", "--allow-empty", "-m", "init"]);
        git_ok(&seed, &["push", &crate::git::path_arg(&bare), "main:main"]);
        let bare_wt = tmp.path().join("wt/from-bare");
        git_ok(
            &bare,
            &["worktree", "add", &crate::git::path_arg(&bare_wt), "main"],
        );
        let bare_id = inspect_checkout(&bare_wt).unwrap().unwrap();
        assert!(bare_id.canonical_checkout.is_none());
        remove_worktree(&bare, &bare_wt, true);
        let mut talk_bare = talk::probe_talk("bare-chat", bare_wt);
        talk_bare.repo_identity = Some(bare_id);
        let err = format!("{:#}", resolve(&talk_bare, Some(&home), false).unwrap_err());
        assert!(err.contains("bare"), "got: {err}");

        // 7. Incomplete clone marker blocks adoption.
        let (repo_inc, _) =
            init_repo_with_origin(tmp.path(), "repo-inc", "[graph]\nlanguage = \"en\"\n");
        let wt_inc = add_worktree(&repo_inc, &tmp.path().join("wt/inc"), "inc-branch");
        let id_inc = inspect_checkout(&wt_inc).unwrap().unwrap();
        remove_worktree(&repo_inc, &wt_inc, true);
        let marker = repo_inc.with_file_name(".magi-clone@repo-inc");
        std::fs::write(&marker, "in-progress").unwrap();
        let mut talk_inc = talk::probe_talk("inc-chat", wt_inc);
        talk_inc.repo_identity = Some(id_inc);
        let err = format!("{:#}", resolve(&talk_inc, Some(&home), false).unwrap_err());
        assert!(err.contains("incomplete acquisition marker"), "got: {err}");
        let _ = std::fs::remove_file(marker);
    }

    #[test]
    fn saved_identity_rejects_replacement_clone_with_shared_history() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, origin) = init_repo_with_origin(tmp.path(), "repo", "");
        let wt = add_worktree(&repo, &tmp.path().join("wt/task"), "task");
        let mut chat = talk::probe_talk("replacement", wt.clone());
        chat.repo_identity = inspect_checkout(&wt).unwrap();
        remove_worktree(&repo, &wt, true);
        std::fs::rename(&repo, tmp.path().join("old-repo")).unwrap();
        git_ok(
            tmp.path(),
            &[
                "clone",
                &crate::git::path_arg(&origin),
                &crate::git::path_arg(&repo),
            ],
        );
        let saved = chat.repo_identity.as_ref().unwrap();
        assert!(repository_has_commit(
            &repo.join(".git"),
            saved.root_commit.as_deref().unwrap()
        ));
        let err = resolve(&chat, None, false).unwrap_err().to_string();
        assert!(
            err.contains("filesystem identity") || err.contains("replaced at the same path"),
            "{err}"
        );
    }

    #[test]
    fn legacy_candidate_path_reused_by_related_clone_is_not_proof() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, origin) = init_repo_with_origin(tmp.path(), "repo", "");
        let wt = add_worktree(&repo, &tmp.path().join("wt/task"), "task");
        let candidate = add_worktree(&repo, &tmp.path().join("wt/review"), "review");
        let base = git_ok(&repo, &["rev-parse", "HEAD"]);
        let other = tmp.path().join("other");
        git_ok(
            tmp.path(),
            &[
                "clone",
                &crate::git::path_arg(&origin),
                &crate::git::path_arg(&other),
            ],
        );
        let recorded_at = Timestamp::now();
        remove_worktree(&repo, &wt, true);
        remove_worktree(&repo, &candidate, true);
        let reused = add_worktree(&other, &candidate, "review");
        assert_eq!(git_ok(&reused, &["rev-parse", "HEAD"]), base);
        let home = tmp.path().join("home");
        let run = home.join("runs/run-1");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(
            run.join("run.json"),
            serde_json::json!({
                "id": "run-1", "repo": wt, "base_commit": base,
                "created_at": recorded_at,
                "events": [{"at": recorded_at, "node": "start", "message": "review-only run fixture"}],
                "candidates": [{"worktree": reused, "branch": "review"}]
            })
            .to_string(),
        )
        .unwrap();
        assert!(
            resolve(
                &talk::probe_talk("notice-run-run-1", wt),
                Some(&home),
                false
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn failed_migration_preserves_old_seat_and_surfaces_full_spawn_error() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, _) =
            init_repo_with_origin(tmp.path(), "app", "[graph]\nlanguage = \"en\"\n");
        let wt = add_worktree(&canonical, &tmp.path().join("wt/fail-mig"), "fail-mig");
        let home = tmp.path().join("home");
        let talks = Talks::at(home.join("talks"));

        let missing_bin = tmp.path().join("definitely-missing-agent-binary");
        let broken_spec = AgentSpec {
            id: "sol".to_owned(),
            kind: AgentKind::Command,
            model: None,
            command: vec![missing_bin.to_string_lossy().into_owned()],
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            prompt_delivery: None,
            max_turn_secs: None,
        };
        let cfg = cfg_with(broken_spec);

        let mut chat = talk::begin(&talks, &cfg, wt.clone(), Some("sol")).unwrap();
        // Pretend an earlier session was already established in `wt`.
        let mut existing = talks.get(&chat.id).unwrap();
        let mut raw = serde_json::to_value(&existing).unwrap();
        raw["seat"]["turns"] = serde_json::json!(2);
        raw["seat"]["captured_session"] = serde_json::json!("preserve-this-session");
        raw["seat"]["session_cwd"] = serde_json::json!(wt);
        existing = serde_json::from_value(raw).unwrap();
        talks.put(&mut existing).unwrap();
        chat = talks.get(&chat.id).unwrap();

        remove_worktree(&canonical, &wt, true);

        let lease = talks.claim_turn(&chat.id).unwrap().unwrap();
        let err = talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "hello after delete",
            Vec::new(),
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("definitely-missing-agent-binary"),
            "program missing: {msg}"
        );
        assert!(msg.contains("for seat talk"), "seat missing: {msg}");
        assert!(msg.contains("in cwd"), "cwd missing: {msg}");

        // Previous seat must NOT be discarded on launch failure.
        let reloaded = talks.get(&chat.id).unwrap();
        let reloaded_val = serde_json::to_value(&reloaded).unwrap();
        assert_eq!(reloaded_val["seat"]["turns"], 2);
        assert_eq!(
            reloaded_val["seat"]["captured_session"],
            "preserve-this-session"
        );
        assert!(reloaded.cwd_recovery.is_none());
    }

    #[tokio::test]
    async fn migration_does_not_replay_prior_apply_or_grant_write() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, _) =
            init_repo_with_origin(tmp.path(), "app", "[graph]\nlanguage = \"en\"\n");
        let wt = add_worktree(&canonical, &tmp.path().join("wt/apply-wt"), "apply-wt");
        let home = tmp.path().join("home");
        let talks = Talks::at(home.join("talks"));
        let trace = tmp.path().join("trace");
        let cfg = cfg_with(trace_agent(tmp.path(), "mock", &trace, "done"));

        let mut chat = talk::begin(&talks, &cfg, wt.clone(), Some("mock")).unwrap();
        let lease = talks.claim_turn(&chat.id).unwrap().unwrap();
        // Turn 1: explicit /apply in live worktree.
        talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "/apply rename widget",
            Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(trace.join("0.write")).unwrap(), "1");

        // Remove worktree, then send an ordinary discussion question (NOT /apply).
        remove_worktree(&canonical, &wt, true);
        let mut chat = talks.get(&chat.id).unwrap();
        talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "what happened earlier?",
            Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(trace.join("1.write")).unwrap(),
            "0",
            "migrated discussion turn must NOT inherit write grant from prior /apply"
        );
        let prompt = std::fs::read_to_string(trace.join("1.prompt")).unwrap();
        assert!(prompt.contains("# Session continuity notice"));
        assert!(prompt.contains("do not replay"));
        assert!(prompt.contains("Read-only: the original checkout was removed"));
    }

    #[tokio::test]
    async fn omp_rpc_owner_input_recovers_deleted_worktree_and_exits_stale_resident() {
        if !crate::standalone_test(
            "talk_cwd::tests::omp_rpc_owner_input_recovers_deleted_worktree_and_exits_stale_resident",
        ) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        // Safe: dedicated standalone child process.
        unsafe {
            std::env::set_var("MAGI_HOME", &home);
        }

        let (canonical, _) =
            init_repo_with_origin(tmp.path(), "rpc-app", "[graph]\nlanguage = \"en\"\n");
        let wt = add_worktree(&canonical, &tmp.path().join("wt/rpc-wt"), "rpc-wt");
        let talks = Talks::at(home.join("talks"));
        let trace = tmp.path().join("trace");
        let spec = mock_omp_spec(tmp.path(), "sol", &trace);
        // Agent selection checks the process PATH before launching with spec.env.
        // This test is already isolated in a standalone child process.
        unsafe {
            std::env::set_var("PATH", &spec.env["PATH"]);
        }
        let mut cfg = cfg_with(spec);

        let mut chat = talk::begin(&talks, &cfg, wt.clone(), Some("sol")).unwrap();
        let talk_id = chat.id.clone();

        // Turn 1: live resident omp RPC in `wt`. Once its first answer publishes
        // and the session becomes idle, ask it to leave so Windows releases the
        // process cwd handle, then delete `wt`.
        let talks_bg = talks.clone();
        let talk_id_bg = talk_id.clone();
        let leaver1 = tokio::spawn(async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                if let Ok(t) = talks_bg.get(&talk_id_bg)
                    && t.turns.len() >= 2
                    && talk::resident_idle(&talks_bg, &talk_id_bg)
                {
                    crate::omp_rpc::request_leave(
                        &talk::live_path(&talks_bg, &talk_id_bg),
                        &talk::live_stop_path(&talks_bg, &talk_id_bg),
                    )
                    .unwrap();
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for resident omp rpc turn 1 to settle"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });

        let lease = talks.claim_turn(&talk_id).unwrap().unwrap();
        talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "first rpc turn",
            Vec::new(),
        )
        .await
        .unwrap();
        leaver1.await.unwrap();
        let cwd0 = std::fs::read_to_string(trace.join("0.cwd")).unwrap();
        assert!(paths_match(Path::new(cwd0.trim()), &wt));

        // Now remove the worktree and verify resident compatibility rejects the deleted cwd.
        let mut after_1 = talks.get(&talk_id).unwrap();
        cfg.talk.write_confirmation = crate::config::WriteConfirmation::Operator;
        assert!(resident_cwd_compatible(&wt, &after_1, Some(&home)));
        remove_worktree(&canonical, &wt, true);
        assert!(!wt.exists(), "worktree was removed");
        assert!(
            !resident_cwd_compatible(&wt, &after_1, Some(&home)),
            "stale resident running in deleted worktree must not be reused"
        );
        talk::queue(&mut after_1, &talks, "after worktree deleted", Vec::new()).unwrap();

        // Turn 2: drain queued owner input; recovers to canonical checkout with fresh omp session.
        let talks_bg2 = talks.clone();
        let talk_id_bg2 = talk_id.clone();
        let leaver2 = tokio::spawn(async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                if let Ok(t) = talks_bg2.get(&talk_id_bg2)
                    && t.turns
                        .iter()
                        .any(|turn| turn.body.contains("rpc-reply-1-"))
                    && talk::resident_idle(&talks_bg2, &talk_id_bg2)
                {
                    crate::omp_rpc::request_leave(
                        &talk::live_path(&talks_bg2, &talk_id_bg2),
                        &talk::live_stop_path(&talks_bg2, &talk_id_bg2),
                    )
                    .unwrap();
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for recovered omp rpc turn 2"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });

        let mut chat = after_1;
        let (drained, idx) = talk::drain_indexed(&mut chat, &talks).unwrap().unwrap();
        talk::respond_at(&lease, &mut chat, &talks, &cfg, &drained, Some(idx))
            .await
            .unwrap();
        leaver2.await.unwrap();

        let cwd1 = std::fs::read_to_string(trace.join("1.cwd")).unwrap();
        assert!(paths_match(Path::new(cwd1.trim()), &canonical));
        let args1 = std::fs::read_to_string(trace.join("1.args")).unwrap();
        assert_eq!(std::fs::read_to_string(trace.join("1.write")).unwrap(), "0");
        assert!(
            !args1.contains("--resume"),
            "migrated omp session must start fresh without resuming deleted-worktree session: {args1}"
        );
        let after_2 = talks.get(&talk_id).unwrap();
        assert!(
            after_2
                .cwd_recovery
                .as_ref()
                .is_some_and(|r| r.notice_posted)
        );
        assert_eq!(
            after_2
                .turns
                .iter()
                .filter(|t| t.body.contains("saved worktree"))
                .count(),
            1
        );

        // Turn 3: next owner input resumes the NEW omp session in canonical checkout!
        let talks_bg3 = talks.clone();
        let talk_id_bg3 = talk_id.clone();
        let leaver3 = tokio::spawn(async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                if let Ok(t) = talks_bg3.get(&talk_id_bg3)
                    && t.turns
                        .iter()
                        .any(|turn| turn.body.contains("rpc-reply-2-"))
                    && talk::resident_idle(&talks_bg3, &talk_id_bg3)
                {
                    crate::omp_rpc::request_leave(
                        &talk::live_path(&talks_bg3, &talk_id_bg3),
                        &talk::live_stop_path(&talks_bg3, &talk_id_bg3),
                    )
                    .unwrap();
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for resumed omp rpc turn 3"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });

        let mut chat = after_2;
        talk::say(
            &lease,
            &mut chat,
            &talks,
            &cfg,
            "third rpc turn",
            Vec::new(),
        )
        .await
        .unwrap();
        leaver3.await.unwrap();

        let args2 = std::fs::read_to_string(trace.join("2.args")).unwrap();
        assert!(
            args2.contains("--resume\nomp-sess-1"),
            "turn 3 must resume the migrated session in canonical checkout: {args2}"
        );
        let after_3 = talks.get(&talk_id).unwrap();
        assert_eq!(
            after_3
                .turns
                .iter()
                .filter(|t| t.body.contains("saved worktree"))
                .count(),
            1,
            "recovery notice remains one-time"
        );
    }

    #[tokio::test]
    async fn spawn_error_surfaces_program_seat_cwd_and_os_error_for_print_and_rpc() {
        if !crate::standalone_test(
            "talk_cwd::tests::spawn_error_surfaces_program_seat_cwd_and_os_error_for_print_and_rpc",
        ) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        unsafe {
            std::env::set_var("MAGI_HOME", &home);
        }

        let missing_cwd = tmp.path().join("deleted-worktree-dir");
        let artifacts = tmp.path().join("artifacts");

        // 1. Print-mode spawn in missing cwd.
        let print_spec = AgentSpec {
            id: "print-agent".to_owned(),
            kind: AgentKind::Command,
            model: None,
            command: vec!["sh".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            prompt_delivery: None,
            max_turn_secs: None,
        };
        let mut seat = SeatState::new("talk", "print-agent", 1);
        let inv = Invocation {
            coordination: None,
            fetched_base: None,
            cwd: &missing_cwd,
            prompt: "hi",
            timeout: std::time::Duration::from_secs(10),
            allow_write: false,
            sessions: false,
            artifacts: &artifacts,
            stem: "print-missing-cwd",
            run: "talk-1",
            node: crate::queue::CHAT_NODE,
            cache_dir: None,
            attachments: &[],
            writable: &[],
        };
        let err = format!(
            "{:#}",
            agent::invoke(&print_spec, &mut seat, &inv)
                .await
                .unwrap_err()
        );
        assert!(err.contains("`sh`"), "program missing: {err}");
        assert!(err.contains("for seat talk"), "seat missing: {err}");
        assert!(err.contains("deleted-worktree-dir"), "cwd missing: {err}");
        assert!(
            err.contains("directory does not exist"),
            "cwd state missing: {err}"
        );

        // 2. RPC-mode (`omp --mode rpc`) spawn in missing cwd with omp present on PATH.
        let trace = tmp.path().join("trace");
        let omp_spec = mock_omp_spec(tmp.path(), "sol", &trace);
        let mut rpc_seat = SeatState::new("talk", "sol", 2);
        let rpc_inv = Invocation {
            stem: "rpc-missing-cwd",
            ..inv
        };
        let rpc_err = format!(
            "{:#}",
            agent::invoke(&omp_spec, &mut rpc_seat, &rpc_inv)
                .await
                .unwrap_err()
        );
        assert!(rpc_err.contains("`omp`"), "program missing: {rpc_err}");
        assert!(rpc_err.contains("(omp rpc)"), "rpc mode missing: {rpc_err}");
        assert!(rpc_err.contains("for seat talk"), "seat missing: {rpc_err}");
        assert!(
            rpc_err.contains("deleted-worktree-dir"),
            "cwd missing: {rpc_err}"
        );
        assert!(
            rpc_err.contains("directory does not exist"),
            "cwd state missing: {rpc_err}"
        );
    }

    #[test]
    fn control_scope_and_same_checkout_are_not_weakened_by_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo_a, _) =
            init_repo_with_origin(tmp.path(), "scope-a", "[graph]\nlanguage = \"en\"\n");
        let (repo_b, _) =
            init_repo_with_origin(tmp.path(), "scope-b", "[graph]\nlanguage = \"en\"\n");
        let wt_a = add_worktree(&repo_a, &tmp.path().join("wt/scope-a"), "scope-a");
        let home = tmp.path().join("home");
        let talks = Talks::at(home.join("talks"));
        let cfg = Config::default();

        let chat = talk::begin(&talks, &cfg, wt_a.clone(), None).unwrap_or_else(|_| {
            let mut t = talk::probe_talk("scope-chat", wt_a.clone());
            t.repo_identity = inspect_checkout(&wt_a).unwrap();
            talks.put(&mut t).unwrap();
            t
        });
        remove_worktree(&repo_a, &wt_a, true);

        // Execution cwd recovers to repo_a, while Talk.repo stays wt_a.
        let resolved = resolve(&chat, Some(&home), false).unwrap();
        assert!(paths_match(&resolved.cwd, &repo_a));
        assert!(paths_match(&chat.repo, &wt_a));

        // git::same_checkout stays strict: deleted wt_a != repo_b and repo_a != repo_b.
        assert!(crate::git::same_checkout(&wt_a, &repo_b).is_err());
        assert!(!crate::git::same_checkout(&repo_a, &repo_b).unwrap());
        assert!(crate::chat_goal::require_repo("task", "t1", &repo_b, &chat.repo).is_err());
        assert!(crate::chat_goal::require_repo("task", "t1", &repo_b, &resolved.cwd).is_err());
        assert!(
            crate::chat_goal::require_repo("filing", &chat.id, &resolved.cwd, &chat.repo).is_err()
        );
    }
}
