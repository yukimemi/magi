//! Durable, supervised jobs started by a standing chat. Results use the same
//! draft/turn delivery as task completion notices; jobs never run twice.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::proc::Quiet as _;
use crate::talk::{self, Talks};

/// Default and maximum job durations, in seconds.
pub const DEFAULT_TIMEOUT: u64 = 900;
/// Long jobs should be filed as tasks instead.
pub const MAX_TIMEOUT: u64 = 3600;
/// Reservations count against this global limit too.
pub const MAX_CONCURRENT: usize = 4;
/// Maximum retained output, shared by stdout and stderr.
pub const OUTPUT_CAP: usize = 8192;

#[derive(Debug, Serialize, Deserialize)]
struct Job {
    id: String,
    talk: String,
    cwd: PathBuf,
    command: Vec<String>,
    timeout: u64,
    supervisor: Option<(u32, String)>,
    child: Option<(u32, String)>,
    result: Option<String>,
    tail: String,
    delivered: bool,
}

fn root(home: &Path) -> PathBuf {
    home.join("chat-watches")
}

struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        unlock_file(&self.0);
    }
}

fn open_lock(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?)
}

fn lock(path: &Path) -> Result<Lock> {
    let file = open_lock(path)?;
    lock_file(&file, false)?;
    Ok(Lock(file))
}

fn try_lock(path: &Path) -> Result<Option<Lock>> {
    let file = open_lock(path)?;
    if lock_file(&file, true)? {
        Ok(Some(Lock(file)))
    } else {
        Ok(None)
    }
}

#[cfg(unix)]
fn lock_file(file: &File, immediate: bool) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    loop {
        if unsafe {
            libc::flock(
                file.as_raw_fd(),
                libc::LOCK_EX | if immediate { libc::LOCK_NB } else { 0 },
            )
        } == 0
        {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        match error.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock if immediate => return Ok(false),
            _ => return Err(error),
        }
    }
}

#[cfg(unix)]
fn unlock_file(file: &File) {
    use std::os::fd::AsRawFd;
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

#[cfg(windows)]
fn lock_file(file: &File, immediate: bool) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    windows::lock_file(file.as_raw_handle(), immediate)
}

#[cfg(windows)]
fn unlock_file(file: &File) {
    use std::os::windows::io::AsRawHandle;
    windows::unlock_file(file.as_raw_handle());
}

fn load(dir: &Path) -> Result<Job> {
    Ok(serde_json::from_slice(&std::fs::read(
        dir.join("job.json"),
    )?)?)
}

fn save(dir: &Path, job: &Job) -> Result<()> {
    let tmp = dir.join("job.tmp");
    std::fs::write(&tmp, serde_json::to_vec(job)?)?;
    std::fs::rename(tmp, dir.join("job.json"))?;
    Ok(())
}

fn directories(home: &Path) -> Result<Vec<PathBuf>> {
    Ok(std::fs::read_dir(root(home))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && !p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        })
        .collect())
}

/// Successful startup acknowledgements, not merely reserved jobs.
pub(crate) fn registered_ids(
    home: &Path,
    talk: &str,
) -> Result<std::collections::BTreeSet<String>> {
    let entries = match std::fs::read_dir(root(home)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e.into()),
    };
    let mut ids = std::collections::BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let dir = entry.path();
        let job = load(&dir)?;
        if job.talk == talk
            && job.supervisor.is_some()
            && (job.child.is_some() || job.result.is_some())
        {
            ids.insert(job.id);
        }
    }
    Ok(ids)
}

/// Only the standing chat's own environment chooses the destination.
pub fn authorize(talks: &Talks, run: &str, node: &str) -> Result<String> {
    if node != crate::queue::CHAT_NODE || run.trim().is_empty() {
        bail!("talk watch requires MAGI_NODE=chat and MAGI_RUN from a standing chat");
    }
    let t = talks.get(run)?;
    if t.id != run || !t.status.open() {
        bail!("talk watch requires the exact id of an open conversation");
    }
    Ok(t.id)
}

/// Reserve a slot and detach a supervisor. Return only after it has recorded
/// startup (including an executable spawn failure, which is reported normally).
pub fn start(
    home: &Path,
    talks: &Talks,
    run: &str,
    node: &str,
    command: Vec<String>,
    timeout: u64,
) -> Result<String> {
    let talk = authorize(talks, run, node)?;
    if command.is_empty() || !(1..=MAX_TIMEOUT).contains(&timeout) {
        bail!("watch needs a command and a timeout between 1 and {MAX_TIMEOUT} seconds");
    }
    std::fs::create_dir_all(root(home))?;
    let _store = lock(&root(home).join("store.lock"))?;
    let active = directories(home)?
        .iter()
        .try_fold(0, |n, dir| -> Result<usize> {
            Ok(n + usize::from(load(dir)?.result.is_none()))
        })?;
    if active >= MAX_CONCURRENT {
        bail!("at most {MAX_CONCURRENT} chat watches may run concurrently");
    }
    let id = crate::rng::SplitMix64::new(crate::rng::entropy()).uuid_v4();
    let dir = root(home).join(&id);
    let staging = root(home).join(format!(".new-{id}"));
    std::fs::create_dir(&staging)?;
    let mut job = Job {
        id: id.clone(),
        talk,
        cwd: std::env::current_dir()?,
        command,
        timeout,
        supervisor: None,
        child: None,
        result: None,
        tail: String::new(),
        delivered: false,
    };
    save(&staging, &job)?;
    std::fs::rename(&staging, &dir)?;
    let mut cmd = Command::new(crate::updater::current_exe()?);
    cmd.arg("talk")
        .arg("watch-run")
        .arg(home)
        .arg(&id)
        .env_remove("MAGI_RUN")
        .env_remove("MAGI_NODE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::chat_control::bridge::clear_std_environment(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A separate session also survives the calling agent's group cleanup.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: no console to inherit,
        // and the calling agent's terminal must not end supervision.
        cmd.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    let mut supervisor = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            job.result = Some(format!("supervisor startup failed: {e}"));
            save(&dir, &job)?;
            return Err(e.into());
        }
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let fresh = load(&dir)?;
        if fresh.supervisor.is_some() && (fresh.child.is_some() || fresh.result.is_some()) {
            // Reap while the calling process is alive; after it exits the
            // detached supervisor is reparented and reaped by the platform.
            std::thread::spawn(move || {
                let _ = supervisor.wait();
            });
            return Ok(id);
        }
        if supervisor.try_wait()?.is_some() || Instant::now() >= deadline {
            let _ = supervisor.kill();
            let _ = supervisor.wait();
            bail!(
                "watch supervisor did not acknowledge startup; its durable reservation will be reconciled"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn identity(pid: u32) -> Result<(u32, String)> {
    Ok((
        pid,
        crate::proc::process_started_at(pid).context("cannot identify watch process")?,
    ))
}

fn append_tail(tail: &mut Vec<u8>, bytes: &[u8]) {
    tail.extend_from_slice(bytes);
    if tail.len() > OUTPUT_CAP {
        tail.drain(..tail.len() - OUTPUT_CAP);
    }
}

fn reader(
    mut pipe: impl Pipe + Send + 'static,
    tail: Arc<Mutex<Vec<u8>>>,
    stopped: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0; 4096];
        if pipe.nonblocking().is_err() {
            return;
        }
        let mut final_budget = None;
        loop {
            // Drain buffered output after exit, but even an escaped process
            // continuously writing to an inherited pipe cannot keep us here.
            if stopped.load(Ordering::Acquire) {
                let remaining = final_budget.get_or_insert(OUTPUT_CAP * 16);
                if *remaining == 0 {
                    break;
                }
            }
            match pipe.read_available(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    append_tail(
                        &mut tail.lock().unwrap_or_else(|e| e.into_inner()),
                        &chunk[..n],
                    );
                    if let Some(remaining) = final_budget.as_mut() {
                        *remaining = remaining.saturating_sub(n);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    })
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // Every watch child gets its own group, so this also closes pipes
        // inherited by its descendants after the direct child exits.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

// The internal wrapper has a separate, bounded launch phase. Its process
// startup and identity checks must not consume the watched command's budget.
fn watch_timeout(
    startup_deadline: Instant,
    execution_deadline: &mut Option<Instant>,
    executing: bool,
    timeout: u64,
    now: Instant,
) -> Option<String> {
    if executing && execution_deadline.is_none() {
        *execution_deadline = Some(now + Duration::from_secs(timeout));
    }
    match *execution_deadline {
        Some(deadline) if now >= deadline => Some(format!(
            "timed out after {timeout} second{}",
            if timeout == 1 { "" } else { "s" }
        )),
        None if now >= startup_deadline => {
            Some("startup failed: watch wrapper did not start the command".to_owned())
        }
        _ => None,
    }
}

/// Internal supervisor entry point. The per-job OS lock is a durable lease:
/// released on process death, without age-based guesses or restarting the job.
pub fn supervise(home: &Path, id: &str) -> Result<()> {
    if id.contains(['/', '\\']) || id == "." || id == ".." {
        bail!("invalid watch id");
    }
    let dir = root(home).join(id);
    let _lease = lock(&dir.join("lease.lock"))?;
    let mut job = load(&dir)?;
    if job.result.is_some() || job.supervisor.is_some() {
        return Ok(());
    }
    job.supervisor = Some(identity(std::process::id())?);
    save(&dir, &job)?;
    let mut cmd = Command::new(crate::updater::current_exe()?);
    cmd.arg("talk")
        .arg("watch-exec")
        .arg(home)
        .arg(id)
        .current_dir(&job.cwd)
        .env_remove("MAGI_RUN")
        .env_remove("MAGI_NODE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.quiet();
    crate::chat_control::bridge::clear_std_environment(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            job.result = Some(format!("startup failed: {e}"));
            save(&dir, &job)?;
            return Ok(());
        }
    };
    #[cfg(windows)]
    let containment = match windows::Containment::assign(&child) {
        Ok(c) => c,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.into());
        }
    };
    // If identity or persistence fails, do not leave an untracked process.
    let registered = identity(child.id()).and_then(|pid| {
        job.child = Some(pid);
        save(&dir, &job)
    });
    if let Err(e) = registered {
        kill_group(child.id());
        #[cfg(windows)]
        drop(containment);
        let _ = child.wait();
        return Err(e);
    }
    // Publish armed only after the atomic child registration (and containment).
    // A supervisor crash in the spawn/save gap leaves an inert wrapper, not
    // an untracked command. It exits when it detects the supervisor is gone.
    std::fs::write(dir.join("armed"), b"ready")?;
    let tail = Arc::new(Mutex::new(Vec::new()));
    let stopped = Arc::new(AtomicBool::new(false));
    let out = reader(
        child.stdout.take().context("missing stdout")?,
        tail.clone(),
        stopped.clone(),
    );
    let err = reader(
        child.stderr.take().context("missing stderr")?,
        tail.clone(),
        stopped.clone(),
    );
    let startup_deadline = Instant::now() + Duration::from_secs(10);
    let mut execution_deadline = None;
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    break status.code().map_or_else(
                        || format!("terminated by signal {}", status.signal().unwrap_or(0)),
                        |code| format!("exited with status {code}"),
                    );
                }
                #[cfg(not(unix))]
                break status.code().map_or_else(
                    || "terminated without an exit code".to_owned(),
                    |code| format!("exited with status {code}"),
                );
            }
            Err(e) => break format!("result unknown: {e}"),
            Ok(None) => {
                let executing = execution_deadline.is_some() || dir.join("executing").is_file();
                if let Some(result) = watch_timeout(
                    startup_deadline,
                    &mut execution_deadline,
                    executing,
                    job.timeout,
                    Instant::now(),
                ) {
                    break result;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    kill_group(child.id());
    #[cfg(windows)]
    drop(containment);
    let _ = child.wait();
    stopped.store(true, Ordering::Release);
    let _ = out.join();
    let _ = err.join();
    job.tail =
        String::from_utf8_lossy(&tail.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    job.result = Some(match std::fs::read_to_string(dir.join("spawn-error")) {
        Ok(error) => format!("startup failed: {error}"),
        Err(_) => outcome,
    });
    save(&dir, &job)
}

/// Reconcile completed or abandoned watches and queue each notice once. Lock
/// order is watch store, job lease, talk store. Transient errors are retried.
pub fn sweep(home: &Path, talks: &Talks) {
    if !root(home).exists() {
        return;
    }
    let sweep = || -> Result<()> {
        let _store = lock(&root(home).join("store.lock"))?;
        for dir in directories(home)? {
            let Some(_lease) = try_lock(&dir.join("lease.lock"))? else {
                continue;
            };
            let result = reconcile(&dir, talks);
            if let Err(e) = result {
                tracing::warn!("watch completion not queued: {e:#}");
            }
        }
        Ok(())
    };
    if let Err(e) = sweep() {
        tracing::warn!("watch sweep: {e:#}");
    }
}

fn reconcile(dir: &Path, talks: &Talks) -> Result<()> {
    let mut job = load(dir)?;
    if job.delivered {
        return Ok(());
    }
    if job.result.is_none() {
        if let Some((pid, started)) = &job.child {
            match (
                crate::proc::pid_status(*pid),
                crate::proc::process_started_at(*pid),
            ) {
                (Some(false), _) => kill_group(*pid),
                (Some(true), Some(current)) if current == *started => kill_group(*pid),
                (Some(true), Some(_)) => {} // PID reused: never kill it.
                _ => return Ok(()),         // Uncertain identity retains the slot.
            }
        }
        job.result =
            Some("result unknown: supervisor was lost; job will not be restarted".to_owned());
        save(dir, &job)?;
    }
    // Listing omits unreadable records, so it cannot prove deletion. Only
    // a missing path settles delivery; read/parse/permission errors retry.
    let gone = || {
        matches!(
            std::fs::symlink_metadata(talks.path_of(&job.talk)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    };
    let mut t = match talks.get(&job.talk) {
        Ok(t) if t.status.open() => t,
        Ok(_) => {
            job.delivered = true;
            return save(dir, &job);
        }
        Err(_) if gone() => {
            job.delivered = true;
            return save(dir, &job);
        }
        Err(e) => return Err(e),
    };
    let (text, display) = crate::prompt::chat_watch_report(
        &job.id,
        job.result.as_deref().unwrap_or("unknown"),
        &job.tail,
    );
    if let Err(e) = talk::queue_notice(
        &mut t,
        talks,
        &text,
        &format!("watch:{}:finished", job.id),
        &|_| false,
        crate::chat_control::standing::Event::Watch { id: job.id.clone() },
        display,
    ) {
        match talks.get(&job.talk) {
            Ok(t) if !t.status.open() => {}
            Err(_) if gone() => {}
            _ => return Err(e),
        }
    }
    job.delivered = true;
    save(dir, &job)
}

fn launch_snapshot(
    dir: &Path,
    load_job: impl FnOnce(&Path) -> Result<Job>,
    pid_status: impl FnOnce(u32) -> Option<bool>,
    started_at: impl FnOnce(u32) -> Option<String>,
) -> Result<Option<Job>> {
    // The supervisor saves the child identity before publishing armed.
    // Observe the marker first so authorization uses a single post-arm
    // snapshot. Publication during the load must wait for the next probe.
    let armed = dir.join("armed").exists();
    let job = load_job(dir)?;
    let (pid, started) = job.supervisor.as_ref().context("missing supervisor")?;
    if job.result.is_some()
        || pid_status(*pid) == Some(false)
        || started_at(*pid).is_some_and(|s| s != *started)
    {
        bail!("watch supervisor was lost before launch");
    }
    if !armed {
        return Ok(None);
    }
    if job.child.as_ref() != Some(&identity(std::process::id())?) {
        bail!("watch launch belongs to a different process");
    }
    Ok(Some(job))
}

/// The launch gate prevents commands from starting before their identity is
/// durable. This internal entry point cannot execute a job from another PID.
pub fn execute(home: &Path, id: &str) -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;
    if id.contains(['/', '\\']) || id == "." || id == ".." {
        bail!("invalid watch id");
    }
    let dir = root(home).join(id);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(job) = launch_snapshot(
            &dir,
            load,
            crate::proc::pid_status,
            crate::proc::process_started_at,
        )? {
            let mut command = Command::new(&job.command[0]);
            command
                .args(&job.command[1..])
                .current_dir(&job.cwd)
                .env_remove("MAGI_RUN")
                .env_remove("MAGI_NODE");
            crate::chat_control::bridge::clear_std_environment(&mut command);
            command.quiet();
            // Signal only after authorization and command construction. The
            // supervisor starts the command timeout at this execution boundary.
            std::fs::write(dir.join("executing"), b"ready")?;
            #[cfg(unix)]
            let error = command.exec();
            #[cfg(windows)]
            let error = match command.status() {
                Ok(status) => std::process::exit(status.code().unwrap_or(1)),
                Err(error) => error,
            };
            std::fs::write(dir.join("spawn-error"), error.to_string())?;
            return Err(error.into());
        }
        if Instant::now() >= deadline {
            bail!("watch launch was not armed");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

trait Pipe: Read {
    fn nonblocking(&self) -> std::io::Result<()>;
    fn read_available(&mut self, bytes: &mut [u8]) -> std::io::Result<usize>;
}

#[cfg(unix)]
impl<T: Read + std::os::fd::AsRawFd> Pipe for T {
    fn nonblocking(&self) -> std::io::Result<()> {
        let fd = self.as_raw_fd();
        // Do not let escaped descendants keep the supervisor waiting on pipes.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
    fn read_available(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.read(bytes)
    }
}

#[cfg(windows)]
impl<T: Read + std::os::windows::io::AsRawHandle> Pipe for T {
    fn nonblocking(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn read_available(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let available = windows::available(self.as_raw_handle())?;
        if available == 0 {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        let count = bytes.len().min(available as usize);
        self.read(&mut bytes[..count])
    }
}

// Native job objects close the whole Windows process tree when a supervisor
// exits, even involuntarily. The launch gate stays closed until assignment.
#[cfg(windows)]
pub(crate) mod windows {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    type Handle = *mut c_void;
    #[repr(C)]
    #[derive(Default)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }
    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        process_time: i64,
        job_time: i64,
        flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_processes: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io: [u64; 6],
        process_memory: usize,
        job_memory: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ThreadEntry {
        size: u32,
        usage: u32,
        id: u32,
        owner: u32,
        base_priority: i32,
        delta_priority: i32,
        flags: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Accounting {
        times: [i64; 4],
        faults: u32,
        total: u32,
        active: u32,
        terminated: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LockFileEx(
            file: Handle,
            flags: u32,
            reserved: u32,
            bytes: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            file: Handle,
            reserved: u32,
            bytes: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn CreateJobObjectW(attributes: Handle, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, size: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
        fn OpenThread(access: u32, inherit: i32, id: u32) -> Handle;
        fn ResumeThread(thread: Handle) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn IsProcessInJob(process: Handle, job: Handle, result: *mut i32) -> i32;
        fn QueryInformationJobObject(
            job: Handle,
            class: i32,
            info: *mut c_void,
            size: u32,
            returned: *mut u32,
        ) -> i32;
        fn PeekNamedPipe(
            pipe: Handle,
            buffer: Handle,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            left: *mut u32,
        ) -> i32;
    }
    pub fn lock_file(file: Handle, immediate: bool) -> std::io::Result<bool> {
        lock_file_mode(file, immediate, true)
    }
    pub(crate) fn lock_file_mode(
        file: Handle,
        immediate: bool,
        exclusive: bool,
    ) -> std::io::Result<bool> {
        let mut overlapped = Overlapped::default();
        let flags = (if exclusive { 2 } else { 0 }) | u32::from(immediate);
        if unsafe { LockFileEx(file, flags, 0, 1, 0, &mut overlapped) } != 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        if immediate && error.raw_os_error() == Some(33) {
            return Ok(false);
        }
        Err(error)
    }
    pub fn unlock_file(file: Handle) {
        let mut overlapped = Overlapped::default();
        unsafe {
            UnlockFileEx(file, 0, 1, 0, &mut overlapped);
        }
    }
    /// Detach from the console and request breakaway only when the host allows
    /// it. An external ancestor job can still contain and terminate workers.
    pub(crate) fn detached_flags() -> std::io::Result<u32> {
        let mut in_job = 0;
        if unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if in_job == 0 {
            return Ok(0x0000_0008 | 0x0000_0200);
        }
        let mut limits = BasicLimits::default();
        if unsafe {
            QueryInformationJobObject(
                std::ptr::null_mut(),
                2,
                std::ptr::from_mut(&mut limits).cast(),
                std::mem::size_of::<BasicLimits>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let detached = 0x0000_0008 | 0x0000_0200;
        if limits.flags & 0x1000 != 0 {
            return Ok(detached);
        } // SILENT_BREAKAWAY_OK
        if limits.flags & 0x0800 != 0 {
            return Ok(detached | 0x0100_0000);
        } // BREAKAWAY_OK
        // Inheriting an external job does not tie a child to this launcher's
        // lifetime. Do not reject nested launches or bypass that job's limits.
        Ok(detached)
    }

    pub struct Containment(Handle);
    // Jobs have no thread affinity; the owned handle moves to the cleanup thread.
    unsafe impl Send for Containment {}
    impl Containment {
        pub fn assign(child: &std::process::Child) -> std::io::Result<Self> {
            Self::assign_handle(child.as_raw_handle())
        }

        pub(crate) fn assign_handle(process: Handle) -> std::io::Result<Self> {
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if handle.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let job = Self(handle);
                let mut limits = ExtendedLimits::default();
                limits.basic.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                if SetInformationJobObject(
                    handle,
                    9,
                    std::ptr::from_ref(&limits).cast(),
                    std::mem::size_of::<ExtendedLimits>() as u32,
                ) == 0
                    || AssignProcessToJobObject(handle, process) == 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(job)
            }
        }

        pub(crate) fn resume_suspended(&self, pid: u32) -> std::io::Result<()> {
            use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
            // The suspended process cannot yet create additional threads.
            unsafe {
                let snapshot = CreateToolhelp32Snapshot(4, 0); // TH32CS_SNAPTHREAD
                if snapshot as isize == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let snapshot = OwnedHandle::from_raw_handle(snapshot);
                let mut entry = ThreadEntry {
                    size: std::mem::size_of::<ThreadEntry>() as u32,
                    ..ThreadEntry::default()
                };
                let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
                while found != 0 {
                    if entry.owner == pid {
                        let thread = OpenThread(2, 0, entry.id); // THREAD_SUSPEND_RESUME
                        if thread.is_null() {
                            return Err(std::io::Error::last_os_error());
                        }
                        let thread = OwnedHandle::from_raw_handle(thread);
                        return match ResumeThread(thread.as_raw_handle()) {
                            1 => Ok(()),
                            u32::MAX => Err(std::io::Error::last_os_error()),
                            _ => Err(std::io::Error::other("unexpected process suspend count")),
                        };
                    }
                    entry.size = std::mem::size_of::<ThreadEntry>() as u32;
                    found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
                }
            }
            Err(std::io::Error::other("primary thread not found"))
        }

        pub(crate) fn stop_and_wait(&self) {
            let mut info = Accounting::default();
            loop {
                // Failure is unknown, so retain the output leases and retry.
                unsafe {
                    TerminateJobObject(self.0, 1);
                    if QueryInformationJobObject(
                        self.0,
                        1,
                        std::ptr::from_mut(&mut info).cast(),
                        std::mem::size_of::<Accounting>() as u32,
                        std::ptr::null_mut(),
                    ) != 0
                        && info.active == 0
                    {
                        return;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
    impl Drop for Containment {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    pub fn available(pipe: Handle) -> std::io::Result<u32> {
        let mut available = 0;
        if unsafe {
            PeekNamedPipe(
                pipe,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(available)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch_job() -> Job {
        let current = identity(std::process::id()).unwrap();
        Job {
            id: "watch-id".into(),
            talk: "chat".into(),
            cwd: PathBuf::from("."),
            command: vec!["test".into()],
            timeout: 1,
            supervisor: Some((42, "supervisor-start".into())),
            child: Some(current),
            result: None,
            tail: String::new(),
            delivered: false,
        }
    }

    #[test]
    fn launch_defers_registration_published_during_load() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let registered = launch_job();
        let mut pending = launch_job();
        pending.child = None;
        save(dir, &pending).unwrap();
        assert!(
            launch_snapshot(
                dir,
                load,
                |_| Some(true),
                |_| Some("supervisor-start".into())
            )
            .unwrap()
            .is_none()
        );

        assert!(
            launch_snapshot(
                dir,
                |dir| {
                    let snapshot = load(dir)?;
                    assert!(snapshot.child.is_none());
                    save(dir, &registered)?;
                    std::fs::write(dir.join("armed"), b"ready")?;
                    Ok(snapshot)
                },
                |_| Some(true),
                |_| Some("supervisor-start".into()),
            )
            .unwrap()
            .is_none()
        );
        let job = launch_snapshot(
            dir,
            load,
            |_| Some(true),
            |_| Some("supervisor-start".into()),
        )
        .unwrap()
        .expect("registered wrapper authorized on the next probe");
        assert_eq!(job.child, registered.child);
    }

    #[test]
    fn armed_launch_rejects_wrong_child_and_lost_supervisor() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("armed"), b"ready").unwrap();
        for (case, status, started, expected) in [
            (
                "wrong pid",
                Some(true),
                Some("supervisor-start"),
                "watch launch belongs to a different process",
            ),
            (
                "wrong creation",
                Some(true),
                Some("supervisor-start"),
                "watch launch belongs to a different process",
            ),
            (
                "missing child",
                Some(true),
                Some("supervisor-start"),
                "watch launch belongs to a different process",
            ),
            (
                "missing supervisor",
                Some(true),
                Some("supervisor-start"),
                "missing supervisor",
            ),
            (
                "dead supervisor",
                Some(false),
                None,
                "watch supervisor was lost before launch",
            ),
            (
                "reused supervisor",
                Some(true),
                Some("other"),
                "watch supervisor was lost before launch",
            ),
            (
                "finished",
                Some(true),
                Some("supervisor-start"),
                "watch supervisor was lost before launch",
            ),
        ] {
            let mut job = launch_job();
            match case {
                "wrong pid" => job.child.as_mut().unwrap().0 ^= 1,
                "wrong creation" => job.child.as_mut().unwrap().1.push('x'),
                "missing child" => job.child = None,
                "missing supervisor" => job.supervisor = None,
                "finished" => job.result = Some("finished".into()),
                _ => {}
            }
            save(dir, &job).unwrap();
            let error =
                launch_snapshot(dir, load, |_| status, |_| started.map(str::to_owned)).unwrap_err();
            assert_eq!(error.to_string(), expected, "{case}");
        }
        save(dir, &launch_job()).unwrap();
        assert!(
            launch_snapshot(dir, load, |_| None, |_| None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn later_report_watch_evidence_requires_successful_registration() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert!(registered_ids(home, "chat").unwrap().is_empty());
        let dir = root(home).join("watch-id");
        std::fs::create_dir_all(&dir).unwrap();
        let mut job = Job {
            id: "watch-id".into(),
            talk: "chat".into(),
            cwd: PathBuf::from("."),
            command: vec!["test".into()],
            timeout: 1,
            supervisor: None,
            child: None,
            result: Some("supervisor startup failed".into()),
            tail: String::new(),
            delivered: false,
        };
        save(&dir, &job).unwrap();
        assert!(registered_ids(home, "chat").unwrap().is_empty());
        job.supervisor = Some((1, "identity".into()));
        save(&dir, &job).unwrap();
        // The same supervisor + child/result condition acknowledged by start().
        assert_eq!(
            registered_ids(home, "chat").unwrap(),
            ["watch-id".into()].into()
        );
        assert!(registered_ids(home, "another-chat").unwrap().is_empty());
        job.result = None;
        save(&dir, &job).unwrap();
        assert!(registered_ids(home, "chat").unwrap().is_empty());
        job.child = Some((2, "child".into()));
        save(&dir, &job).unwrap();
        assert_eq!(
            registered_ids(home, "chat").unwrap(),
            ["watch-id".into()].into()
        );
        std::fs::write(dir.join("job.json"), "{").unwrap();
        assert!(registered_ids(home, "chat").is_err());
    }

    struct EndlessOutput;
    impl Read for EndlessOutput {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            bytes.fill(b'x');
            Ok(bytes.len())
        }
    }
    impl Pipe for EndlessOutput {
        fn nonblocking(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn read_available(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            self.read(bytes)
        }
    }

    #[test]
    fn wrapper_startup_does_not_spend_the_command_timeout() {
        let start = Instant::now();
        let startup = start + Duration::from_secs(10);
        let mut execution = None;
        let ready = start + Duration::from_secs(9);
        assert_eq!(
            watch_timeout(startup, &mut execution, false, 1, ready),
            None
        );
        assert_eq!(watch_timeout(startup, &mut execution, true, 1, ready), None);
        assert_eq!(
            watch_timeout(
                startup,
                &mut execution,
                true,
                1,
                ready + Duration::from_millis(999)
            ),
            None
        );
        assert_eq!(
            watch_timeout(
                startup,
                &mut execution,
                false,
                1,
                ready + Duration::from_secs(1)
            ),
            Some("timed out after 1 second".into())
        );
    }

    #[test]
    fn an_unstarted_wrapper_has_a_bounded_startup_failure() {
        let deadline = Instant::now();
        let mut execution = None;
        assert_eq!(
            watch_timeout(deadline, &mut execution, false, 1, deadline),
            Some("startup failed: watch wrapper did not start the command".into())
        );
        assert!(execution.is_none());
    }

    #[test]
    fn stopped_readers_finish_even_if_an_inherited_pipe_never_stops_writing() {
        let tail = Arc::new(Mutex::new(Vec::new()));
        reader(EndlessOutput, tail.clone(), Arc::new(AtomicBool::new(true)))
            .join()
            .expect("reader finished");
        assert_eq!(tail.lock().expect("tail").len(), OUTPUT_CAP);
    }
}
