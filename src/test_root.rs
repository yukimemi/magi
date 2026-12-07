//! An owned per-run temporary root for the test suite, and its reclamation.
//!
//! Test fixtures keep their directories in the system temp directory and rely
//! on destructors to remove them. A killed test process never runs one, and a
//! destructor that does run can fail quietly on Windows, so the directories
//! piled up by the thousand. Instead one **root per test run** lives inside a
//! dedicated namespace directory (`<system temp>/mt`):
//!
//! ```text
//! <namespace>/<slot>/owner.json   who owns the run: pid and process start time
//! <namespace>/<slot>/tmp/         the root: TMP / TEMP / TMPDIR for every test process
//! <namespace>/<slot>/monitor/     a private copy of the monitor executable
//! ```
//!
//! `examples/test_root.rs` is the entry point. The nextest setup script
//! (`.config/nextest.toml`) runs its `setup` command once per run, before any
//! test starts: it reclaims slots whose owner is *proven* dead, creates this
//! run's slot owned by the nextest process, starts a detached monitor and
//! exports the root as `TMP`, `TEMP`, `TMPDIR` and [`ENV_ROOT`] through
//! `NEXTEST_ENV`. nextest has no end-of-run hook, so the monitor waits for the
//! owner to die and then removes the root; a root it cannot remove is reported
//! and left for the next run's sweep.
//!
//! Every function here takes the namespace explicitly. Nothing outside it is
//! examined or removed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Set (next to `TMP`) for the processes of a run that has an owned root.
pub const ENV_ROOT: &str = "MAGI_TEST_ROOT";

const OWNER_FILE: &str = "owner.json";
/// Pre-opened diagnostic stream of the detached monitor.
pub const FAILED_FILE: &str = "remove-failed.txt";
/// Directory name of the root inside a slot.
pub const ROOT_DIR: &str = "tmp";
/// Directory name of the monitor copy inside a slot.
pub const MONITOR_DIR: &str = "monitor";
/// An owner record is a few dozen bytes; anything larger is corrupt.
const OWNER_LIMIT: u64 = 4096;

/// The namespace under the *system* temp directory. Short on purpose:
/// fixtures nest git worktrees and cargo targets inside the root, and Windows
/// paths are limited to 260 characters by many tools.
#[must_use]
pub fn default_namespace() -> PathBuf {
    std::env::temp_dir().join("mt")
}

/// Process identity: pid *and* start time, because a pid alone is reused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    /// Process id.
    pub pid: u32,
    /// Platform-specific process creation time.
    pub started: String,
}

impl Owner {
    /// The identity of `pid`, or `None` when the platform cannot say.
    #[must_use]
    pub fn of(pid: u32) -> Option<Self> {
        process_start(pid)
            .ok()
            .flatten()
            .map(|started| Self { pid, started })
    }

    /// The identity of this process.
    #[must_use]
    pub fn current() -> Option<Self> {
        Self::of(std::process::id())
    }
}

#[cfg(windows)]
fn process_start(pid: u32) -> io::Result<Option<String>> {
    use std::ffi::c_void;
    type Handle = *mut c_void;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetProcessTimes(
            h: Handle,
            c: *mut FileTime,
            e: *mut FileTime,
            k: *mut FileTime,
            u: *mut FileTime,
        ) -> i32;
        fn WaitForSingleObject(h: Handle, millis: u32) -> u32;
        fn CloseHandle(h: Handle) -> i32;
    }
    let h = unsafe { OpenProcess(0x101000, 0, pid) };
    if h.is_null() {
        let error = io::Error::last_os_error();
        return if pid != 0 && error.raw_os_error() == Some(87) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let result = (|| {
        match unsafe { WaitForSingleObject(h, 0) } {
            0 => return Ok(None),
            258 => (),
            _ => return Err(io::Error::last_os_error()),
        }
        let (mut c, mut e, mut k, mut u) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        if unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(format!(
            "ft:{}",
            (u64::from(c.high) << 32) | u64::from(c.low)
        )))
    })();
    unsafe { CloseHandle(h) };
    result
}

#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> io::Result<Option<String>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && crate::proc::pid_status(pid) == Some(false) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let ticks: u64 = stat
        .rsplit_once(')')
        .and_then(|(_, tail)| tail.split_whitespace().nth(19))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::other("invalid process stat"))?;
    Ok(Some(format!("ticks:{ticks}")))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn process_start(pid: u32) -> io::Result<Option<String>> {
    match crate::proc::pid_status(pid) {
        Some(false) => Ok(None),
        Some(true) => crate::proc::process_started_at(pid)
            .map(Some)
            .ok_or_else(|| io::Error::other("unknown process start")),
        None => Err(io::Error::other("unknown process status")),
    }
}

/// What is known about an owner. Only [`Liveness::Dead`] allows reclaiming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The recorded process is running.
    Alive,
    /// No such process, or the pid now belongs to another process.
    Dead,
    /// The platform could not say.
    Unknown,
}

/// A pid with no process, or a pid held by a process that started at another
/// moment (the pid was reused), is dead. A query that fails is unknown.
#[must_use]
pub fn liveness(owner: &Owner) -> Liveness {
    let prefix = if cfg!(windows) {
        "ft:"
    } else if cfg!(target_os = "linux") {
        "ticks:"
    } else {
        ""
    };
    if owner.pid == 0
        || !owner
            .started
            .strip_prefix(prefix)
            .is_some_and(|s| s.parse::<u64>().is_ok())
    {
        return Liveness::Unknown;
    }
    match process_start(owner.pid) {
        Ok(None) => Liveness::Dead,
        Ok(Some(started)) if started == owner.started => Liveness::Alive,
        Ok(Some(_)) => Liveness::Dead,
        Err(_) => Liveness::Unknown,
    }
}

/// A run's slot: the directory holding the owner record, and the root inside.
#[derive(Debug, Clone)]
pub struct Run {
    /// The directory holding the owner record.
    pub slot: PathBuf,
    /// The temp root inside the slot.
    pub root: PathBuf,
}

/// Create a slot for `owner` in `namespace`. The slot is staged with its
/// owner record and root already inside and published by one rename, so a
/// slot another run can see always has a record.
pub fn create_run(namespace: &Path, owner: &Owner) -> io::Result<Run> {
    fs::create_dir_all(namespace)?;
    refuse_link(namespace)?;
    let record = serde_json::to_vec(owner).map_err(io::Error::other)?;
    for _ in 0..64 {
        let id = format!("{:08x}", crate::rng::entropy() as u32);
        let staged = namespace.join(format!(".s{id}"));
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(&staged) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        let slot = namespace.join(format!("r{id}"));
        let staged_ok = (|| {
            fs::create_dir(staged.join(ROOT_DIR))?;
            fs::write(staged.join(OWNER_FILE), &record)?;
            fs::rename(&staged, &slot)
        })();
        if let Err(e) = staged_ok {
            let _ = remove_tree(&staged);
            if slot.exists() {
                continue;
            }
            return Err(e);
        }
        let root = slot.join(ROOT_DIR);
        return Ok(Run { slot, root });
    }
    Err(io::Error::other("no free slot name"))
}

fn refuse_link(path: &Path) -> io::Result<()> {
    let md = fs::symlink_metadata(path)?;
    if is_link(&md) || !md.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a plain directory",
            path.display()
        )));
    }
    Ok(())
}

fn cleanup_lease(namespace: &Path) -> io::Result<fs::File> {
    refuse_link(namespace)?;
    let path = namespace.join("cleanup.lock");
    match fs::symlink_metadata(&path) {
        Ok(md) if md.is_file() && !is_link(&md) => (),
        Ok(_) => return Err(io::Error::other("invalid cleanup lock")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0).custom_flags(0x00200000);
        loop {
            match options.open(&path) {
                Err(e) if e.raw_os_error() == Some(32) => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                result => return result,
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let file = options.custom_flags(libc::O_NOFOLLOW).open(path)?;
        // SAFETY: the descriptor is owned by file until the lease is dropped.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }
}

/// What a sweep did.
#[derive(Debug, Default)]
pub struct Report {
    /// Slots removed.
    pub reclaimed: Vec<PathBuf>,
    /// Slots left alone, and why.
    pub kept: Vec<(PathBuf, String)>,
    /// Slots whose removal failed; they stay for the next sweep.
    pub failed: Vec<(PathBuf, String)>,
    /// Diagnostic notes left by monitors, whether or not reclamation succeeded.
    pub earlier_failures: Vec<(PathBuf, String)>,
}

impl Report {
    /// One line per notable outcome, for the setup script's stderr.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.reclaimed.is_empty() {
            out.push(format!(
                "test root: reclaimed {} root(s) of finished runs",
                self.reclaimed.len()
            ));
        }
        for (p, note) in &self.earlier_failures {
            out.push(format!(
                "test root: {} could not be removed at the end of its run: {}",
                p.display(),
                note.trim()
            ));
        }
        for (p, why) in &self.failed {
            out.push(format!(
                "test root: could not remove {}: {why}; left for the next run",
                p.display()
            ));
        }
        out
    }
}

/// Remove every slot in `namespace` whose owner is proven dead.
///
/// Left alone: owner alive or unknown, record missing, unreadable or corrupt,
/// anything that is not a plain directory (a link is never entered), and any
/// slot with a live process inside it. A namespace that is itself a link, or
/// is missing, is not swept.
pub fn sweep(namespace: &Path) -> Report {
    sweep_with(namespace, process_paths)
}

fn sweep_with(namespace: &Path, inspect: impl Fn() -> ProcessPaths) -> Report {
    let mut report = Report::default();
    match fs::symlink_metadata(namespace) {
        Ok(md) if md.is_dir() && !is_link(&md) => {}
        _ => return report,
    }
    let _lease = match cleanup_lease(namespace) {
        Ok(lease) => lease,
        Err(e) => {
            report.failed.push((namespace.to_path_buf(), e.to_string()));
            return report;
        }
    };
    let Ok(entries) = fs::read_dir(namespace) else {
        return report;
    };
    let mut inside = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(md) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !md.is_dir() || is_link(&md) {
            continue;
        }
        let pending = match monitor_diagnostic(&path) {
            Ok(note) if note.trim().is_empty() => true,
            Ok(note) => {
                report.earlier_failures.push((path.clone(), note));
                false
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                report
                    .earlier_failures
                    .push((path.clone(), format!("diagnostic unreadable: {e}")));
                false
            }
        };
        let owner = match read_owner(&path) {
            Ok(owner) => owner,
            Err(why) => {
                report.kept.push((path, why));
                continue;
            }
        };
        match liveness(&owner) {
            Liveness::Dead => {}
            Liveness::Alive => {
                report.kept.push((path, "its owner is alive".into()));
                continue;
            }
            Liveness::Unknown => {
                report
                    .kept
                    .push((path, "its owner could not be probed".into()));
                continue;
            }
        }
        if pending && path.join(ROOT_DIR).exists() {
            report
                .earlier_failures
                .push((path.clone(), "monitor has not confirmed cleanup".into()));
        }
        let table = inside.get_or_insert_with(&inspect);
        if let Some(why) = table.occupant(&path, &owner) {
            report.failed.push((path.clone(), why.clone()));
            report.kept.push((path, why));
            continue;
        }
        match remove_slot(&path) {
            Ok(()) => {
                report.reclaimed.push(path);
            }
            Err(e) => report.failed.push((path, e.to_string())),
        }
    }
    report
}

fn monitor_diagnostic(slot: &Path) -> io::Result<String> {
    let path = slot.join(FAILED_FILE);
    let md = fs::symlink_metadata(&path)?;
    if !md.is_file() || is_link(&md) || md.len() > OWNER_LIMIT {
        return Err(io::Error::other("invalid monitor diagnostic"));
    }
    fs::read_to_string(path)
}

fn read_owner(slot: &Path) -> Result<Owner, String> {
    let file = slot.join(OWNER_FILE);
    let md = fs::symlink_metadata(&file).map_err(|e| format!("owner record unreadable: {e}"))?;
    if !md.is_file() || is_link(&md) || md.len() > OWNER_LIMIT {
        return Err("owner record is not a plain small file".into());
    }
    let bytes = fs::read(&file).map_err(|e| format!("owner record unreadable: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("owner record is corrupt: {e}"))
}

/// Remove a slot, the owner record last: a slot whose removal stops half way
/// still names its (dead) owner and is reclaimed by the next sweep.
fn remove_slot(slot: &Path) -> io::Result<()> {
    let mut first = None;
    for entry in fs::read_dir(extended(slot))? {
        let entry = entry?;
        if entry.file_name() == OWNER_FILE {
            continue;
        }
        if let Err(e) = remove_tree(&entry.path()) {
            first.get_or_insert(e);
        }
    }
    if let Some(e) = first {
        return Err(e);
    }
    remove_tree(&slot.join(OWNER_FILE))?;
    remove_tree(slot)
}

/// End-of-run removal of a slot's root, as the monitor does it.
///
/// Waits (up to `patience`) for processes still inside the root and retries a
/// failing removal. The caller reports any error; the owner record stays,
/// so the slot remains reclaimable.
pub fn remove_root(slot: &Path, patience: Duration) -> io::Result<()> {
    remove_root_with(slot, patience, process_paths)
}

fn remove_root_with(
    slot: &Path,
    patience: Duration,
    inspect: impl Fn() -> ProcessPaths,
) -> io::Result<()> {
    let root = slot.join(ROOT_DIR);
    let owner = read_owner(slot).map_err(io::Error::other)?;
    let deadline = Instant::now() + patience;
    loop {
        let occupied = inspect().occupant(&root, &owner);
        let attempt = match occupied {
            Some(why) => Err(io::Error::other(why)),
            None => remove_tree(&root),
        };
        match attempt {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// Block until `owner` is dead. `Unknown` for longer than `give_up` returns
/// `false`: the root is then left for a sweep that can prove the death.
#[must_use]
pub fn wait_for_death(owner: &Owner, poll: Duration, give_up: Duration) -> bool {
    let mut unknown_since = None;
    loop {
        match liveness(owner) {
            Liveness::Dead => return true,
            Liveness::Alive => unknown_since = None,
            Liveness::Unknown => {
                let since = *unknown_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= give_up {
                    return false;
                }
            }
        }
        std::thread::sleep(poll);
    }
}

/// The monitor's whole job: wait for the owner, then remove the root.
/// Returns the removal error to report, if any.
pub fn monitor(slot: &Path) -> io::Result<()> {
    monitor_with(slot, process_paths)
}

fn monitor_with(slot: &Path, inspect: impl Fn() -> ProcessPaths) -> io::Result<()> {
    let owner = read_owner(slot).map_err(io::Error::other)?;
    if !wait_for_death(&owner, Duration::from_secs(1), Duration::from_secs(600)) {
        return Err(io::Error::other(
            "the owner could not be probed; root left for the next run",
        ));
    }
    let namespace = slot
        .parent()
        .ok_or_else(|| io::Error::other("missing namespace"))?;
    let _lease = cleanup_lease(namespace)?;
    if !slot.exists() {
        return Ok(());
    }
    remove_root_with(slot, Duration::from_secs(60), inspect)?;
    // Unix can delete the running monitor copy; Windows cannot, and leaves the
    // slot (with its owner record) for the next sweep.
    #[cfg(unix)]
    remove_slot(slot)?;
    Ok(())
}

/// Process paths and arguments that may refer to the root.
struct ProcessPaths {
    paths: Vec<PathBuf>,
    references: Vec<String>,
    inspection_error: Option<String>,
    #[cfg(target_os = "linux")]
    inaccessible: Vec<(Option<u64>, String)>,
}

fn process_paths() -> ProcessPaths {
    process_paths_with(None)
}

fn process_paths_with(pids: Option<&[u32]>) -> ProcessPaths {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut system = match System::new() {
        Ok(system) => system,
        Err(e) => {
            return ProcessPaths {
                paths: Vec::new(),
                references: Vec::new(),
                inspection_error: Some(format!("cannot initialize process inspection: {e}")),
                #[cfg(target_os = "linux")]
                inaccessible: Vec::new(),
            };
        }
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cwd(UpdateKind::Always)
            .with_exe(UpdateKind::Always)
            .with_environ(UpdateKind::Always)
            .with_cmd(UpdateKind::Always),
    );
    let mut paths = Vec::new();
    let mut references = Vec::new();
    #[cfg(target_os = "linux")]
    let mut inaccessible = Vec::new();
    #[cfg(target_os = "linux")]
    let inspection_error = linux_open_paths(&mut paths, pids, &mut inaccessible)
        .err()
        .map(|e| e.to_string());
    #[cfg(target_os = "macos")]
    let inspection_error = macos_open_paths(&mut paths).err().map(|e| e.to_string());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let inspection_error = None;
    for process in system.processes().values() {
        if pids.is_some_and(|pids| !pids.contains(&process.pid().as_u32())) {
            continue;
        }
        if process.pid().as_u32() == std::process::id() {
            continue;
        }
        paths.extend(process.cwd().map(Path::to_path_buf));
        paths.extend(process.exe().map(Path::to_path_buf));
        references.extend(process.environ().iter().chain(process.cmd()).map(|s| {
            let text = s.to_string_lossy();
            if cfg!(windows) {
                text.to_lowercase()
            } else {
                text.into_owned()
            }
        }));
    }
    ProcessPaths {
        paths,
        references,
        inspection_error,
        #[cfg(target_os = "linux")]
        inaccessible,
    }
}

#[cfg(target_os = "linux")]
fn linux_open_paths(
    paths: &mut Vec<PathBuf>,
    pids: Option<&[u32]>,
    inaccessible: &mut Vec<(Option<u64>, String)>,
) -> io::Result<()> {
    // SAFETY: geteuid has no arguments or memory requirements.
    let uid = unsafe { libc::geteuid() };
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() || pids.is_some_and(|pids| !pids.contains(&pid)) {
            continue;
        }
        let proc = entry.path();
        let mut inspect = || -> io::Result<()> {
            let status = fs::read_to_string(proc.join("status"))?;
            let users = status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .ok_or_else(|| io::Error::other("missing process uid"))?;
            // The filesystem UID governs access to the private slot, not
            // the real UID retained by a privileged launcher such as sudo.
            let fsuid = users
                .split_whitespace()
                .nth(3)
                .and_then(|user| user.parse::<u32>().ok())
                .ok_or_else(|| io::Error::other("missing filesystem uid"))?;
            if fsuid != uid {
                return Ok(());
            }
            for fd in fs::read_dir(proc.join("fd"))? {
                let fd = fd?;
                match fs::read_link(fd.path()) {
                    Ok(path) => paths.push(path),
                    // This descriptor closed while we enumerated it.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            // A mapped file can remain in use after its descriptor closes.
            let maps = fs::read_to_string(proc.join("maps"))?;
            paths.extend(maps.lines().filter_map(|line| {
                let name = line.get(line.find('/')?..)?;
                Some(PathBuf::from(name))
            }));
            Ok(())
        };
        if let Err(e) = inspect()
            && crate::proc::pid_status(pid) != Some(false)
        {
            let started = process_start(pid)
                .ok()
                .flatten()
                .and_then(|s| s.strip_prefix("ticks:")?.parse().ok());
            inaccessible.push((
                started,
                format!("cannot inspect open files of pid {pid}: {e}"),
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_open_paths(paths: &mut Vec<PathBuf>) -> io::Result<()> {
    // SAFETY: geteuid has no arguments or memory requirements.
    let uid = unsafe { libc::geteuid() }.to_string();
    let output = std::process::Command::new("lsof")
        .args(["-nP", "-u", &uid, "-F0n"])
        .output()?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(io::Error::other(format!(
            "lsof inspection failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    use std::os::unix::ffi::OsStrExt;
    paths.extend(output.stdout.split(|&b| b == 0).filter_map(|field| {
        let name = field.strip_prefix(b"n")?;
        name.starts_with(b"/")
            .then(|| PathBuf::from(std::ffi::OsStr::from_bytes(name)))
    }));
    Ok(())
}

impl ProcessPaths {
    fn occupant(&self, dir: &Path, _owner: &Owner) -> Option<String> {
        match fs::symlink_metadata(dir) {
            Ok(md) if is_link(&md) => return Some("cleanup path is a link".into()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("cannot inspect cleanup path: {e}")),
        }
        let original = comparable(dir);
        let resolved = match fs::canonicalize(dir) {
            Ok(path) => comparable(&path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("cannot resolve cleanup path: {e}")),
        };
        if self.paths.iter().any(|p| {
            let p = comparable(p);
            p.starts_with(&original) || p.starts_with(&resolved)
        }) || self.references.iter().any(|s| {
            s.contains(original.to_string_lossy().as_ref())
                || s.contains(resolved.to_string_lossy().as_ref())
        }) {
            return Some("a live process is inside it".to_owned());
        }
        #[cfg(target_os = "linux")]
        {
            // Only processes born during or after the run can be its
            // descendants. Keep unknown identities and newer inaccessible
            // processes; older unrelated host services cannot be fixtures.
            let owner_started = _owner
                .started
                .strip_prefix("ticks:")
                .and_then(|s| s.parse::<u64>().ok());
            if let Some((_, why)) = self.inaccessible.iter().find(
                |(started, _)| !matches!((*started, owner_started), (Some(p), Some(o)) if p < o),
            ) {
                return Some(format!("open-file inspection incomplete: {why}"));
            }
        }
        self.inspection_error
            .as_ref()
            .map(|e| format!("open-file inspection incomplete: {e}"))
    }
}

fn comparable(path: &Path) -> PathBuf {
    if cfg!(windows) {
        let text = path.to_string_lossy();
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        PathBuf::from(text.to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/// A symlink, a junction or any other reparse point: never entered.
fn is_link(md: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        md.file_type().is_symlink() || md.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        md.file_type().is_symlink()
    }
}

/// The `\\?\` form of an absolute Windows path, which lifts the 260-character
/// limit. Other platforms, and paths that cannot be converted, pass through.
#[must_use]
pub fn extended(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        let Ok(absolute) = std::path::absolute(path) else {
            return path.to_path_buf();
        };
        let clean: PathBuf = absolute.components().collect();
        let Some(text) = clean.to_str() else {
            return absolute;
        };
        if text.starts_with(r"\\?\") {
            return clean;
        }
        let mut out = OsString::new();
        match text.strip_prefix(r"\\") {
            Some(unc) => {
                out.push(r"\\?\UNC\");
                out.push(unc);
            }
            None => {
                out.push(r"\\?\");
                out.push(text);
            }
        }
        PathBuf::from(out)
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Remove `path` and everything below it.
///
/// A link (symlink, junction, any reparse point) is removed itself and never
/// followed. Read-only files and directories are made writable first, paths
/// past 260 characters use the extended form, and a missing path is success.
/// Every entry is attempted; the first error is returned.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    remove_node(&extended(path))
}

fn remove_node(path: &Path) -> io::Result<()> {
    let md = match fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if is_link(&md) {
        // A directory link needs `remove_dir`, a file link `remove_file`;
        // neither touches the target.
        return fs::remove_file(path).or_else(|_| fs::remove_dir(path));
    }
    if !md.is_dir() {
        return retry_writable(path, &md, || fs::remove_file(path));
    }
    make_writable(path, &md);
    let mut first = None;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if let Err(e) = remove_node(&entry.path()) {
            first.get_or_insert(e);
        }
    }
    if let Some(e) = first {
        return Err(e);
    }
    retry_writable(path, &md, || fs::remove_dir(path))
}

fn retry_writable(
    path: &Path,
    md: &fs::Metadata,
    op: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    match op() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_writable(path, md);
            op()
        }
        other => other,
    }
}

fn make_writable(path: &Path, md: &fs::Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = md.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
        }
    }
    #[cfg(not(unix))]
    {
        let mut permissions = md.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
        }
    }
}

/// Which case this process is in: it has an owned root, or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ownership {
    /// The owned root.
    Owned(PathBuf),
    /// Why there is no owned root.
    Ambient(&'static str),
}

/// Whether this process's temp directory is the root of an owned run.
#[must_use]
pub fn ownership() -> Ownership {
    let Some(root) = std::env::var_os(ENV_ROOT).map(PathBuf::from) else {
        return Ownership::Ambient(
            "not started by the nextest setup script (plain `cargo test`, or nextest without \
             `.config/nextest.toml`)",
        );
    };
    if comparable(&root) != comparable(&std::env::temp_dir()) {
        return Ownership::Ambient("TMP/TEMP/TMPDIR do not point at the owned root");
    }
    if !root.is_dir() {
        return Ownership::Ambient("the owned root no longer exists");
    }
    Ownership::Owned(root)
}

/// Say once per process, on stderr, that the temp directory is the ambient
/// one and fixtures rely on their own cleanup. Silent for an owned root.
pub fn note_if_ambient(who: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if let Ownership::Ambient(why) = ownership() {
        ONCE.call_once(|| {
            eprintln!(
                "{who}: temp directories are in the ambient temp directory ({why}); \
                 leftovers from a killed run are not reclaimed"
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    fn sleeper(cwd: Option<&Path>) -> Child {
        sleeper_for(cwd, 120)
    }

    fn sleeper_for(cwd: Option<&Path>, seconds: u32) -> Child {
        let mut command = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", &(seconds + 1).to_string(), "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg(seconds.to_string());
            c
        };
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn dead_owner() -> Owner {
        let mut child = sleeper(None);
        let owner = Owner::of(child.id()).expect("child identity");
        child.kill().unwrap();
        child.wait().unwrap();
        owner
    }

    fn make_link(link: &Path, target: &Path) {
        #[cfg(windows)]
        {
            let out = Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(out.status.success(), "mklink: {out:?}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    // Private namespace tests control every potential occupant. Inspect
    // those real child processes, not unrelated host daemons whose open
    // files may be inaccessible. Production always scans without a filter.
    fn private_paths(pids: &[u32]) -> ProcessPaths {
        #[cfg(target_os = "linux")]
        return process_paths_with(Some(pids));
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pids;
            process_paths()
        }
    }

    #[test]
    fn finishing_a_run_removes_its_root_and_names_nothing_else() {
        let ns = tempfile::tempdir().unwrap();
        let mut owner = sleeper_for(None, 2);
        let run = create_run(ns.path(), &Owner::of(owner.id()).unwrap()).unwrap();
        fs::write(run.root.join("fixture"), b"x").unwrap();
        std::thread::scope(|scope| {
            let pid = owner.id();
            let slot = &run.slot;
            let watcher = scope.spawn(move || monitor_with(slot, || private_paths(&[pid])));
            assert!(owner.wait().unwrap().success());
            watcher.join().unwrap().unwrap();
        });
        assert!(!run.root.exists());
    }

    #[test]
    fn a_killed_owner_is_reclaimed_and_a_live_or_reused_one_is_not() {
        let ns = tempfile::tempdir().unwrap();
        let me = Owner::current().unwrap();
        let alive = create_run(ns.path(), &me).unwrap();
        let reused = create_run(
            ns.path(),
            &Owner {
                pid: me.pid,
                started: format!("{}0", me.started),
            },
        )
        .unwrap();
        let killed = create_run(ns.path(), &dead_owner()).unwrap();
        fs::write(killed.root.join("leftover"), b"x").unwrap();
        let report = sweep_with(ns.path(), || private_paths(&[]));
        assert!(!killed.slot.exists(), "{report:?}");
        assert!(alive.slot.exists(), "{report:?}");
        assert!(
            !reused.slot.exists(),
            "same pid, other start time: {report:?}"
        );
        assert_eq!(report.reclaimed.len(), 2);
    }

    #[test]
    fn a_missing_or_corrupt_record_leaves_the_root_alone() {
        let ns = tempfile::tempdir().unwrap();
        let me = Owner::current().unwrap();
        let missing = create_run(ns.path(), &me).unwrap();
        fs::remove_file(missing.slot.join(OWNER_FILE)).unwrap();
        let corrupt = create_run(ns.path(), &me).unwrap();
        fs::write(corrupt.slot.join(OWNER_FILE), b"{not json").unwrap();
        let huge = create_run(ns.path(), &me).unwrap();
        fs::write(huge.slot.join(OWNER_FILE), vec![b' '; 10_000]).unwrap();
        let unrelated = ns.path().join("somebody-elses-directory");
        fs::create_dir(&unrelated).unwrap();
        sweep(ns.path());
        for slot in [&missing.slot, &corrupt.slot, &huge.slot, &unrelated] {
            assert!(slot.exists(), "{}", slot.display());
        }
    }

    #[test]
    fn a_slot_with_a_live_process_inside_is_left() {
        let ns = tempfile::tempdir().unwrap();
        let run = create_run(ns.path(), &dead_owner()).unwrap();
        let mut inside = sleeper(Some(&run.root));
        std::thread::sleep(Duration::from_millis(500));
        let report = sweep_with(ns.path(), || private_paths(&[inside.id()]));
        inside.kill().unwrap();
        inside.wait().unwrap();
        assert!(run.slot.exists(), "{report:?}");
        assert_eq!(report.kept.len(), 1);
        assert!(
            remove_root_with(&run.slot, Duration::from_secs(5), || private_paths(&[
                inside.id()
            ]))
            .is_ok()
        );
    }

    #[test]
    fn monitor_diagnostics_are_reported_even_when_the_slot_is_kept() {
        let ns = tempfile::tempdir().unwrap();
        let run = create_run(ns.path(), &dead_owner()).unwrap();
        let diagnostic = run.slot.join(FAILED_FILE);
        fs::write(&diagnostic, b"").unwrap();
        let mut child = sleeper(Some(&run.root));
        std::thread::sleep(Duration::from_millis(500));
        let pending = sweep_with(ns.path(), || private_paths(&[child.id()]));
        fs::write(&diagnostic, b"cleanup lease failed").unwrap();
        let failed = sweep_with(ns.path(), || private_paths(&[child.id()]));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(run.root.exists());
        assert!(
            pending
                .lines()
                .iter()
                .any(|line| line.contains("not confirmed"))
        );
        assert!(
            failed
                .lines()
                .iter()
                .any(|line| line.contains("cleanup lease failed"))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_process_with_only_an_open_file_prevents_removal() {
        let ns = tempfile::tempdir().unwrap();
        let real = ns.path().join("real");
        fs::create_dir(&real).unwrap();
        let alias = ns.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let run = create_run(&alias.join("namespace"), &dead_owner()).unwrap();
        let file = run.root.join("held");
        fs::write(&file, b"x").unwrap();
        let mut child = Command::new("sleep")
            .arg("120")
            .stdin(fs::File::open(&file).unwrap())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let report = sweep_with(&alias.join("namespace"), || private_paths(&[child.id()]));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(file.exists(), "{report:?}");
        assert_eq!(report.kept.len(), 1);
        assert_eq!(report.kept[0].1, "a live process is inside it");
        assert!(
            remove_root_with(&run.slot, Duration::ZERO, || private_paths(&[child.id()])).is_ok()
        );
    }

    #[test]
    fn incomplete_open_file_inspection_is_not_evidence_of_absence() {
        let ns = tempfile::tempdir().unwrap();
        let run = create_run(ns.path(), &dead_owner()).unwrap();
        let inspect = || ProcessPaths {
            paths: Vec::new(),
            references: Vec::new(),
            inspection_error: Some("permission denied".into()),
            #[cfg(target_os = "linux")]
            inaccessible: Vec::new(),
        };
        let report = sweep_with(ns.path(), inspect);
        assert_eq!(report.kept.len(), 1);
        assert!(report.kept[0].1.contains("permission denied"));
        assert!(
            report
                .lines()
                .iter()
                .any(|line| line.contains("permission denied"))
        );
        assert!(remove_root_with(&run.slot, Duration::ZERO, inspect).is_err());
        assert!(run.root.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inaccessible_processes_only_block_runs_they_could_belong_to() {
        let ns = tempfile::tempdir().unwrap();
        let owner = dead_owner();
        let started: u64 = owner
            .started
            .strip_prefix("ticks:")
            .unwrap()
            .parse()
            .unwrap();
        let run = create_run(ns.path(), &owner).unwrap();
        let table = |started| ProcessPaths {
            paths: Vec::new(),
            references: Vec::new(),
            inspection_error: None,
            inaccessible: vec![(started, "permission denied".into())],
        };
        assert!(table(Some(started)).occupant(&run.root, &owner).is_some());
        assert!(table(None).occupant(&run.root, &owner).is_some());
        let report = sweep_with(ns.path(), || table(Some(started - 1)));
        assert_eq!(report.reclaimed, vec![run.slot]);
    }

    #[test]
    fn removal_handles_readonly_long_and_non_ascii_without_following_a_link() {
        let ns = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("sentinel");
        fs::write(&sentinel, b"keep").unwrap();
        let run = create_run(ns.path(), &dead_owner()).unwrap();

        let mut deep = run.root.clone();
        for i in 0..6 {
            deep.push(format!("{i}{}", "d".repeat(60)));
        }
        fs::create_dir_all(extended(&deep)).unwrap();
        assert!(deep.as_os_str().len() > 300);
        let readonly = deep.join("objects-ro");
        fs::write(extended(&readonly), b"x").unwrap();
        let mut permissions = fs::metadata(extended(&readonly)).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        {
            permissions.set_readonly(true);
        }
        fs::set_permissions(extended(&readonly), permissions).unwrap();
        fs::write(extended(&deep.join("日本語-ファイル.txt")), b"x").unwrap();
        make_link(&run.root.join("escape"), outside.path());

        let report = sweep_with(ns.path(), || private_paths(&[]));
        assert!(report.failed.is_empty(), "{report:?}");
        assert!(!run.slot.exists(), "{report:?}");
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    }

    #[test]
    fn a_linked_namespace_is_never_swept() {
        let outside = tempfile::tempdir().unwrap();
        let victim = create_run(outside.path(), &dead_owner()).unwrap();
        let home = tempfile::tempdir().unwrap();
        let link = home.path().join("ns");
        make_link(&link, outside.path());
        let report = sweep(&link);
        assert!(victim.slot.exists(), "{report:?}");
        assert!(create_run(&link, &Owner::current().unwrap()).is_err());
    }
}
