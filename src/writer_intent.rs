//! Windows writer evidence is local to the owning run, never to the checkout
//! (which need not exist yet). No evidence here authorizes reclamation.
//!
//! Store layout (`<run>/writer-intents/`): one `<uuid>-<seq>.json` per
//! operation, published `pending` before the child runs and `complete` once
//! its Job is empty. A completing operation then folds every complete
//! record into `completed.json` - one entry per checkout identity, where
//! `not_proven` is sticky - and only afterwards deletes the folded files.
//! Pending, unreadable and unknown-version records are never folded or
//! removed, so the store is bounded by checkouts plus unfinished writers.

#[cfg(windows)]
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct WriterScope<'a> {
    pub run_dir: &'a Path,
    pub worktree: &'a Path,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct OwnedWriterScope {
    run_dir: PathBuf,
    worktree: PathBuf,
}

impl OwnedWriterScope {
    pub(crate) fn scope(&self) -> WriterScope<'_> {
        WriterScope {
            run_dir: &self.run_dir,
            worktree: &self.worktree,
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn resolve(_: &Path) -> Option<OwnedWriterScope> {
    None
}

#[cfg(windows)]
fn normalized(path: &Path) -> io::Result<PathBuf> {
    // Git worktree add names a not-yet-created destination. Resolve every
    // existing ancestor, then append the missing suffix without following it.
    let path = std::path::absolute(path)?;
    for parent in path.ancestors() {
        match parent.canonicalize() {
            Ok(existing) if path == parent => return Ok(existing),
            Ok(existing) => return Ok(existing.join(path.strip_prefix(parent).unwrap())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no existing path ancestor",
    ))
}

/// For entrypoints outside a graph operation, match the *destination* to an
/// owning record. A short directory name alone is not a run identity.
///
/// An unreadable or ambiguous owner never blocks the command: it runs in a
/// Job without an intent, and a checkout without a record is unproven.
#[cfg(windows)]
pub(crate) fn resolve(path: &Path) -> Option<OwnedWriterScope> {
    let home = crate::run::try_home()?;
    resolve_in(&home, path).unwrap_or_else(|error| {
        tracing::warn!(
            path = %path.display(),
            "writer owner unresolved; running without a writer intent (containment not proven): {error}"
        );
        None
    })
}

#[cfg(windows)]
fn resolve_in(home: &Path, path: &Path) -> io::Result<Option<OwnedWriterScope>> {
    let path = normalized(path)?;
    let home = normalized(home)?;
    let runs = home.join("runs");
    let releases = home.join("release-local");
    for wt in path.ancestors() {
        let Some(root) = wt.parent() else { continue };
        let Some(tag) = root.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if (root.parent() == Some(&runs) && crate::run::is_run_id(tag))
            || (root.parent() == Some(&releases) && wt.file_name().is_some_and(|n| n == "wt"))
        {
            return Ok(Some(OwnedWriterScope {
                run_dir: root.into(),
                worktree: wt.into(),
            }));
        }
        if tag.len() != 4 || !tag.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        let entries = match std::fs::read_dir(&runs) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let mut matched = None;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str() else { continue };
            if !crate::run::is_run_id(id) || !crate::run::short_of(id).eq_ignore_ascii_case(tag) {
                continue;
            }
            // Do not migrate a historical run or load executable config just
            // to identify its checkout bay. No Git subprocess is safe here.
            #[derive(serde::Deserialize)]
            struct Record {
                id: String,
                config: Config,
            }
            #[derive(serde::Deserialize)]
            struct Config {
                graph: Graph,
            }
            #[derive(serde::Deserialize)]
            struct Graph {
                worktree_root: Option<PathBuf>,
            }
            let record: Record = serde_json::from_reader(io::BufReader::new(std::fs::File::open(
                entry.path().join("run.json"),
            )?))?;
            if record.id != id {
                return Err(io::Error::other("writer run identity mismatch"));
            }
            let bay = record
                .config
                .graph
                .worktree_root
                .unwrap_or_else(crate::run::default_worktree_root);
            if normalized(&bay.join(crate::run::short_of(id)))? == root {
                if matched.is_some() {
                    return Err(io::Error::other("ambiguous writer run identity"));
                }
                matched = Some(OwnedWriterScope {
                    run_dir: entry.path(),
                    worktree: wt.into(),
                });
            }
        }
        if matched.is_some() {
            return Ok(matched);
        }
    }
    Ok(None)
}

// A path can be removed and reused by another checkout in the same run. The
// on-volume directory identity is captured once, never rediscovered at finish.
#[cfg(windows)]
#[repr(C)]
#[derive(Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CheckoutId {
    volume: u64,
    file_id: [u8; 16],
}

#[cfg(windows)]
fn checkout_id(path: &Path) -> io::Result<Option<CheckoutId>> {
    use std::os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut std::ffi::c_void,
            class: i32,
            output: *mut std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    let handle = match std::fs::OpenOptions::new()
        .access_mode(0x80) // FILE_READ_ATTRIBUTES
        .custom_flags(0x02000000) // FILE_FLAG_BACKUP_SEMANTICS: open a directory
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut id = CheckoutId::default();
    // SAFETY: CheckoutId has the FILE_ID_INFO layout, and the handle is live.
    if unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            18, // FileIdInfo
            (&raw mut id).cast(),
            std::mem::size_of::<CheckoutId>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(id))
}

/// Record format of one operation. Version 1 had no containment field; it is
/// neither folded nor removed.
#[cfg(windows)]
const VERSION: u32 = 2;
#[cfg(windows)]
const SUMMARY: &str = "completed.json";
#[cfg(windows)]
const SUMMARY_LOCK: &str = "completed.lock";

/// Environment names under which Cargo (or a direct client) may hand
/// compilation to a compiler server that is not a descendant of the Job.
#[cfg(windows)]
const WRAPPER_ENV: [&str; 6] = [
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    "RUSTC",
    "CARGO_BUILD_RUSTC",
];

#[cfg(windows)]
fn wrapper_env(name: &str) -> bool {
    WRAPPER_ENV.iter().any(|k| name.eq_ignore_ascii_case(k))
        || name
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("SCCACHE_"))
}

/// Text that, on a command line or in a build script manifest, may select a
/// wrapper or override Cargo configuration at run time.
#[cfg(windows)]
const WRAPPER_TEXT: [&str; 6] = [
    "--config",
    "rustc-wrapper",
    "rustc-workspace-wrapper",
    "rustc_wrapper",
    "rustc_workspace_wrapper",
    "sccache",
];

/// Why a compiler service outside this Job might write the checkout's
/// outputs. Empty means none was found; anything undecidable is a reason.
/// Settings a command creates while it runs (a script exporting a wrapper)
/// are not visible here.
#[cfg(windows)]
pub(crate) fn unproven_reasons(
    command: &std::process::Command,
    worktree: &Path,
) -> std::collections::BTreeSet<String> {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    let mut reasons = BTreeSet::new();

    // Windows names are case-insensitive: fold before applying overrides.
    let mut env: BTreeMap<String, OsString> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?.to_ascii_uppercase(), v)))
        .collect();
    for (key, value) in command.get_envs() {
        let Some(key) = key.to_str() else { continue };
        let key = key.to_ascii_uppercase();
        match value {
            Some(value) => env.insert(key, value.to_owned()),
            None => env.remove(&key),
        };
    }
    for (key, value) in &env {
        // An empty wrapper variable disables the wrapper, also over config.
        if wrapper_env(key) && (key.starts_with("SCCACHE_") || !value.is_empty()) {
            reasons.insert(format!("environment sets {key}"));
        }
    }

    for arg in std::iter::once(command.get_program()).chain(command.get_args()) {
        let arg = arg.to_string_lossy().to_ascii_lowercase();
        for text in WRAPPER_TEXT.iter().filter(|t| arg.contains(*t)) {
            reasons.insert(format!("command line mentions {text}"));
        }
    }

    let mut dirs = BTreeSet::new();
    let cwd = match command.get_current_dir() {
        Some(dir) => std::path::absolute(dir),
        None => std::env::current_dir(),
    };
    match cwd {
        Ok(cwd) => dirs.extend(cwd.ancestors().map(Path::to_path_buf)),
        Err(e) => {
            reasons.insert(format!("working directory unresolved: {e}"));
        }
    }
    match std::path::absolute(worktree) {
        Ok(wt) => dirs.extend(wt.ancestors().map(Path::to_path_buf)),
        Err(e) => {
            reasons.insert(format!("checkout path unresolved: {e}"));
        }
    }
    let mut files: Vec<PathBuf> = dirs
        .iter()
        .flat_map(|dir| ["config", "config.toml"].map(|f| dir.join(".cargo").join(f)))
        .collect();
    let home = env
        .get("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            ["USERPROFILE", "HOME"]
                .iter()
                .find_map(|k| env.get(*k).filter(|v| !v.is_empty()))
                .map(|home| Path::new(home).join(".cargo"))
        });
    match home {
        Some(home) => files.extend(["config", "config.toml"].map(|f| home.join(f))),
        None => {
            reasons.insert("Cargo home unresolved".into());
        }
    }
    for file in &files {
        cargo_config(file, &mut reasons);
    }

    // cargo-make is how verification usually reaches Cargo; its task
    // environment is Cargo configuration in practice.
    let make = worktree.join("Makefile.toml");
    match std::fs::read_to_string(&make) {
        Ok(text) => {
            let text = text.to_ascii_lowercase();
            for t in WRAPPER_TEXT.iter().filter(|t| text.contains(*t)) {
                reasons.insert(format!("{} mentions {t}", make.display()));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            reasons.insert(format!("cannot read {}: {e}", make.display()));
        }
    }
    reasons
}

#[cfg(windows)]
fn cargo_config(file: &Path, reasons: &mut std::collections::BTreeSet<String>) {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            reasons.insert(format!("cannot read {}: {e}", file.display()));
            return;
        }
    };
    let table: toml::Table = match toml::from_str(&text) {
        Ok(table) => table,
        Err(_) => {
            reasons.insert(format!("cannot parse {}", file.display()));
            return;
        }
    };
    let mut hit = |what: &str| {
        reasons.insert(format!("{} sets {what}", file.display()));
    };
    if let Some(build) = table.get("build").and_then(toml::Value::as_table) {
        for key in ["rustc-wrapper", "rustc-workspace-wrapper", "rustc"] {
            if build.contains_key(key) {
                hit(&format!("build.{key}"));
            }
        }
    }
    if let Some(env) = table.get("env").and_then(toml::Value::as_table) {
        for key in env.keys().filter(|k| wrapper_env(k)) {
            hit(&format!("env.{key}"));
        }
    }
    if table.contains_key("include") {
        hit("include");
    }
    if let Some(alias) = table.get("alias").and_then(toml::Value::as_table)
        && alias.values().any(|v| v.to_string().contains("--config"))
    {
        hit("an alias with --config");
    }
}

#[cfg(windows)]
#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    version: u32,
    worktree: PathBuf,
    checkout_id: Option<CheckoutId>,
    state: String,
    containment: Containment,
    reasons: std::collections::BTreeSet<String>,
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Containment {
    Proven,
    NotProven,
}

/// Completed operations of one checkout identity. `not_proven` never reverts.
#[cfg(windows)]
#[derive(serde::Serialize, serde::Deserialize)]
struct Checkout {
    worktree: PathBuf,
    checkout_id: Option<CheckoutId>,
    containment: Containment,
    reasons: std::collections::BTreeSet<String>,
}

#[cfg(windows)]
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Summary {
    version: u32,
    checkouts: Vec<Checkout>,
}

#[cfg(windows)]
fn replace(tmp: tempfile::NamedTempFile, dst: &Path, overwrite: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
    }
    tmp.as_file().sync_all()?;
    let tmp = tmp.into_temp_path();
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (src, dst) = (wide(&tmp), wide(dst));
    // MOVEFILE_WRITE_THROUGH, plus REPLACE_EXISTING when asked.
    if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 8 | u32::from(overwrite)) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Exclusive for the store's completing writes and its compaction.
#[cfg(windows)]
fn lock_store(dir: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::io::AsRawHandle as _;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(SUMMARY_LOCK))?;
    crate::win_job::lock_file_mode(lock.as_raw_handle(), false, true)?;
    Ok(lock)
}

/// Fold every complete record into the summary, then delete exactly those.
/// A crash between the two leaves records the next fold absorbs again with
/// the same result; a failed summary write deletes nothing. The caller holds
/// [`lock_store`]: this opens every record, and replacing a file another
/// handle has open fails on Windows.
#[cfg(windows)]
fn compact(dir: &Path) -> io::Result<()> {
    let path = dir.join(SUMMARY);
    let mut summary: Summary = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Summary::default(),
        Err(e) => return Err(e),
    };
    if summary.version > 1 {
        return Err(io::Error::other(
            "writer intent summary has a newer version",
        ));
    }
    summary.version = 1;
    let mut folded = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json")
            || path.file_name() == Some(std::ffi::OsStr::new(SUMMARY))
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
            continue;
        };
        if record.version != VERSION || record.state != "complete" {
            continue;
        }
        match summary
            .checkouts
            .iter_mut()
            .find(|c| c.worktree == record.worktree && c.checkout_id == record.checkout_id)
        {
            Some(checkout) => {
                if record.containment == Containment::NotProven {
                    checkout.containment = Containment::NotProven;
                }
                checkout.reasons.extend(record.reasons);
            }
            None => summary.checkouts.push(Checkout {
                worktree: record.worktree,
                checkout_id: record.checkout_id,
                containment: record.containment,
                reasons: record.reasons,
            }),
        }
        folded.push(path);
    }
    if folded.is_empty() {
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(tmp.as_file_mut(), &summary)?;
    replace(tmp, &path, true)?;
    for path in folded {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) struct WriterIntent {
    path: PathBuf,
    worktree: PathBuf,
    checkout_id: Option<CheckoutId>,
    reasons: std::collections::BTreeSet<String>,
}

#[cfg(windows)]
impl WriterIntent {
    /// Publish before the command runs, with what its configuration allows
    /// a compiler service outside the Job to do.
    pub(crate) fn begin(
        scope: WriterScope<'_>,
        command: &std::process::Command,
    ) -> io::Result<Self> {
        let dir = scope.run_dir.join("writer-intents");
        // A launcher operation can precede the run's first save.
        std::fs::create_dir_all(&dir)?;
        use std::os::windows::fs::MetadataExt as _;
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other(
                "writer intent store is not a plain directory",
            ));
        }
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = crate::rng::SplitMix64::new(crate::rng::entropy()).uuid_v4();
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let worktree = normalized(scope.worktree)?;
        let intent = Self {
            path: dir.canonicalize()?.join(format!("{id}-{seq}.json")),
            checkout_id: checkout_id(&worktree)?,
            reasons: unproven_reasons(command, &worktree),
            worktree,
        };
        intent.publish(false)?;
        Ok(intent)
    }

    // Deliberately no Drop implementation: loss of the owner is not proof.
    pub(crate) fn complete(self) -> io::Result<()> {
        let dir = self.path.parent().unwrap();
        // Serialize the replacing write with other operations' compaction,
        // which opens this record while folding.
        let _lock = lock_store(dir)?;
        self.publish(true)?;
        // The complete record is already durable; compaction only bounds it.
        if let Err(error) = compact(dir) {
            tracing::warn!("writer intents left uncompacted: {error}");
        }
        Ok(())
    }

    fn publish(&self, complete: bool) -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        serde_json::to_writer(
            tmp.as_file_mut(),
            &Record {
                version: VERSION,
                worktree: self.worktree.clone(),
                checkout_id: self.checkout_id.clone(),
                state: if complete { "complete" } else { "pending" }.into(),
                containment: if self.reasons.is_empty() {
                    Containment::Proven
                } else {
                    Containment::NotProven
                },
                reasons: self.reasons.clone(),
            },
        )?;
        // REPLACE_EXISTING only when advancing this operation. A UUID
        // collision at begin must never overwrite an unfinished writer.
        replace(tmp, &self.path, complete)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn destination_before_creation_belongs_to_its_configured_bay_only() {
        let tmp = tempfile::tempdir().unwrap();
        let id = "20260101-120000-abcd";
        let bay = tmp.path().join("checkouts");
        let home = tmp.path().join("state");
        let dir = home.join("runs").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        // Deliberately not a current, loadable RunState.
        std::fs::write(
            dir.join("run.json"),
            serde_json::json!({
                "id": id, "config": { "graph": { "worktree_root": bay } }
            })
            .to_string(),
        )
        .unwrap();
        let checkout = bay.join("abcd").join("cand-A");
        let scope = resolve_in(&home, &checkout.join("nested"))
            .unwrap()
            .unwrap();
        assert_eq!(scope.run_dir, dir.canonicalize().unwrap());
        assert_eq!(scope.worktree, normalized(&checkout).unwrap());
        assert!(
            resolve_in(&home, &tmp.path().join("other/abcd/cand-A"))
                .unwrap()
                .is_none()
        );
    }
}
