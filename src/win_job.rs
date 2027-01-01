//! Windows process-tree containment and file locking (kernel32 job objects).
//!
//! Native job objects close the whole Windows process tree when their owner
//! exits, even involuntarily. The launch gate stays closed until assignment.

use std::ffi::c_void;

type Handle = *mut c_void;
// The creating thread is the temporary debugger. Windows kills its debuggee
// if it dies before detaching, including before we have the child's handle.
const GUARDED_SPAWN: u32 = 0x0800_0000 | 4 | 2; // NO_WINDOW | SUSPENDED | DEBUG_ONLY_THIS_PROCESS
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
    fn CreateJobObjectW(attributes: Handle, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, size: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn DebugActiveProcessStop(pid: u32) -> i32;
    fn TerminateJobObject(job: Handle, code: u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> Handle;
    fn ResumeThread(thread: Handle) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn WaitForSingleObject(object: Handle, millis: u32) -> u32;
    fn IsProcessInJob(process: Handle, job: Handle, result: *mut i32) -> i32;
    fn QueryInformationJobObject(
        job: Handle,
        class: i32,
        info: *mut c_void,
        size: u32,
        returned: *mut u32,
    ) -> i32;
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

fn api_error(api: &str) -> std::io::Error {
    let cause = std::io::Error::last_os_error();
    std::io::Error::new(cause.kind(), format!("{api}: {cause}"))
}

impl Containment {
    fn create() -> std::io::Result<Self> {
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if handle.is_null() {
                return Err(api_error("CreateJobObjectW"));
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
            {
                return Err(api_error("SetInformationJobObject"));
            }
            Ok(job)
        }
    }

    fn assign_and_resume(&self, handle: Handle, pid: u32) -> std::io::Result<()> {
        #[cfg(test)]
        BEFORE_ASSIGN.with(|hook| {
            if let Some(hook) = hook.take() {
                hook(pid);
            }
        });
        if unsafe { AssignProcessToJobObject(self.0, handle) } == 0 {
            return Err(api_error("AssignProcessToJobObject"));
        }
        // Transfer crash ownership to the Job before removing the debug
        // guard. Detaching does not remove the explicit CREATE_SUSPENDED.
        if unsafe { DebugActiveProcessStop(pid) } == 0 {
            return Err(api_error("DebugActiveProcessStop"));
        }
        Self::resume_suspended(pid)
            .map_err(|e| std::io::Error::new(e.kind(), format!("resume assigned process: {e}")))
    }

    fn resume_suspended(pid: u32) -> std::io::Result<()> {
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

    fn active(&self) -> std::io::Result<u32> {
        let mut info = Accounting::default();
        if unsafe {
            QueryInformationJobObject(
                self.0,
                1,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of::<Accounting>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            Err(api_error("query Job accounting"))
        } else {
            Ok(info.active)
        }
    }

    fn members(&self) -> std::io::Result<Vec<std::os::windows::io::OwnedHandle>> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        // Prevent a live member creating another between the snapshot and
        // termination. Preserve KILL_ON_JOB_CLOSE during this entire interval.
        let mut limits = ExtendedLimits::default();
        limits.basic.flags = 0x2000 | 8;
        if unsafe {
            SetInformationJobObject(
                self.0,
                9,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of::<ExtendedLimits>() as u32,
            )
        } == 0
        {
            return Err(api_error("seal writer Job"));
        }

        // JOBOBJECT_BASIC_PROCESS_ID_LIST: two DWORDs followed by ULONG_PTRs.
        let header = 8 / std::mem::size_of::<usize>();
        let mut buf = vec![0usize; header + 16];
        loop {
            if unsafe {
                QueryInformationJobObject(
                    self.0,
                    3,
                    buf.as_mut_ptr().cast(),
                    std::mem::size_of_val(buf.as_slice()) as u32,
                    std::ptr::null_mut(),
                )
            } != 0
            {
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(234) {
                return Err(error);
            } // ERROR_MORE_DATA
            buf.resize(buf.len() * 2, 0);
        }
        let count = unsafe { buf.as_ptr().cast::<u32>().add(1).read() } as usize;
        let mut members = Vec::with_capacity(count);
        for &pid in &buf[header..header + count] {
            // Query membership after opening: a PID could already be reused.
            let raw = unsafe { OpenProcess(0x0010_0400, 0, pid as u32) };
            if raw.is_null() {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(87) {
                    continue;
                } // already gone
                return Err(error);
            }
            let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
            let mut member = 0;
            if unsafe { IsProcessInJob(raw, self.0, &mut member) } == 0 {
                return Err(api_error("check writer Job membership"));
            }
            if member != 0 {
                members.push(handle);
            }
        }
        Ok(members)
    }

    fn stop_and_wait(&self) {
        use std::os::windows::io::AsRawHandle;
        if matches!(self.active(), Ok(0)) {
            return;
        }
        // TerminateJobObject removes processes from active accounting before
        // their handles necessarily signal. Keep the live members' handles so
        // leases cannot pass to the next writer during kernel I/O rundown.
        let members = loop {
            match self.members() {
                Ok(handles) => break handles,
                Err(e) => {
                    tracing::warn!("cannot snapshot writer Job; stopping and retrying: {e}");
                    unsafe {
                        TerminateJobObject(self.0, 1);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        };
        loop {
            // Failure is unknown, so retain the output leases and retry.
            unsafe {
                TerminateJobObject(self.0, 1);
                if matches!(self.active(), Ok(0))
                    && members
                        .iter()
                        .all(|h| WaitForSingleObject(h.as_raw_handle(), u32::MAX) == 0)
                {
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
/// One invocation, never the scheduler or a group of sibling seats.
pub(crate) struct WriterJob {
    job: Containment,
    intent: Option<crate::writer_intent::WriterIntent>,
    drained: bool,
}

impl WriterJob {
    fn compiler_environment(command: &mut std::process::Command) {
        // A PDB server accepts work from unrelated linkers by default. Its
        // endpoint must belong to the same Job as the files it writes.
        // Cargo compiler wrappers stay exactly as configured: the intent
        // records them as unproven instead (writer_intent::unproven_reasons).
        let endpoint = crate::rng::SplitMix64::new(crate::rng::entropy()).uuid_v4();
        command
            .env(crate::updater::NO_AUTOUPDATE_ENV, "1")
            .env("_MSPDBSRV_ENDPOINT_", endpoint)
            .env("MSBUILDDISABLENODEREUSE", "1")
            .env("DOTNET_CLI_USE_MSBUILD_SERVER", "0")
            .env("UseSharedCompilation", "false");
    }

    fn prepare(
        scope: Option<crate::writer_intent::WriterScope<'_>>,
        command: &std::process::Command,
    ) -> std::io::Result<Self> {
        Ok(Self {
            job: Containment::create()?,
            drained: false,
            intent: scope
                .map(|scope| crate::writer_intent::WriterIntent::begin(scope, command))
                .transpose()?,
        })
    }

    pub(crate) fn spawn_async(
        command: &mut tokio::process::Command,
        scope: Option<crate::writer_intent::WriterScope<'_>>,
    ) -> std::io::Result<(tokio::process::Child, Self)> {
        Self::compiler_environment(command.as_std_mut());
        let owner = Self::prepare(scope, command.as_std())?;
        match owner.start_async(command) {
            Ok(child) => Ok((child, owner)),
            Err(error) => {
                // Nothing ran: no process was created, or the suspended one
                // was killed and waited for. The intent can complete.
                owner.finish();
                Err(error)
            }
        }
    }

    fn start_async(
        &self,
        command: &mut tokio::process::Command,
    ) -> std::io::Result<tokio::process::Child> {
        let mut child = command.creation_flags(GUARDED_SPAWN).spawn()?;
        let handle = child
            .raw_handle()
            .expect("fresh child has a process handle");
        let pid = child.id().expect("fresh child has a PID");
        if let Err(error) = self.job.assign_and_resume(handle, pid) {
            let _ = child.start_kill();
            unsafe {
                DebugActiveProcessStop(pid);
                WaitForSingleObject(handle, u32::MAX);
            }
            return Err(error);
        }
        Ok(child)
    }

    pub(crate) fn spawn_sync(
        command: &mut std::process::Command,
        scope: Option<crate::writer_intent::WriterScope<'_>>,
    ) -> std::io::Result<(std::process::Child, Self)> {
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        Self::compiler_environment(command);
        let owner = Self::prepare(scope, command)?;
        let mut child = match command.creation_flags(GUARDED_SPAWN).spawn() {
            Ok(child) => child,
            Err(error) => {
                owner.finish();
                return Err(error);
            }
        };
        if let Err(error) = owner
            .job
            .assign_and_resume(child.as_raw_handle(), child.id())
        {
            let _ = child.kill();
            unsafe { DebugActiveProcessStop(child.id()) };
            let _ = child.wait();
            owner.finish();
            return Err(error);
        }
        Ok((child, owner))
    }

    pub(crate) fn finish(mut self) {
        self.job.stop_and_wait();
        self.drained = true;
        if let Some(intent) = self.intent.take()
            && let Err(error) = intent.complete()
        {
            tracing::error!("writer Job is empty but intent remains unfinished: {error}");
        }
    }
}

impl Drop for WriterJob {
    fn drop(&mut self) {
        // Error/unwind, including failure to launch a reader or cleanup
        // thread: do not return to a caller holding leases with live writers.
        // Leave the intent unfinished on this path.
        if !self.drained {
            self.job.stop_and_wait();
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

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_ASSIGN: std::cell::Cell<Option<fn(u32)>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seat_process::windows_tests::{helper, live_tool};

    #[tokio::test]
    async fn assignment_denial_never_executes_the_suspended_child() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let owner = WriterJob::prepare(None, &std::process::Command::new("unused")).unwrap();
        let limits = ExtendedLimits {
            basic: BasicLimits {
                flags: 0x2000 | 8, // KILL_ON_JOB_CLOSE | ACTIVE_PROCESS
                active_processes: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_ne!(
            unsafe {
                SetInformationJobObject(
                    owner.job.0,
                    9,
                    std::ptr::from_ref(&limits).cast(),
                    std::mem::size_of::<ExtendedLimits>() as u32,
                )
            },
            0,
            "{}",
            api_error("set Job active-process limit")
        );

        let mut member = owner.start_async(&mut helper(root, "tool").into()).unwrap();
        let _member = live_tool(root);
        let error = owner
            .start_async(&mut helper(root, "denied").into())
            .expect_err("Job accepted a second active process");
        assert!(
            error.to_string().contains("AssignProcessToJobObject"),
            "{error}"
        );
        assert!(!root.join("ran").exists(), "the rejected writer executed");
        assert!(
            member.try_wait().unwrap().is_none(),
            "assignment failure killed the existing writer"
        );
        owner.finish();
    }
}
