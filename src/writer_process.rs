//! Short-lived launcher commands. Drain output concurrently, but never require
//! pipe EOF (a descendant can own the pipe) before stopping the writer Job.
use crate::writer_intent::WriterScope;
use std::io;
use std::process::{Command, ExitStatus, Output};

pub(crate) fn status(cmd: &mut Command, scope: Option<WriterScope<'_>>) -> io::Result<ExitStatus> {
    #[cfg(windows)]
    {
        let (mut child, job) = crate::win_job::WriterJob::spawn_sync(cmd, scope)?;
        let result = child.wait();
        job.finish();
        result
    }
    #[cfg(not(windows))]
    {
        let _ = scope;
        cmd.status()
    }
}

pub(crate) fn output(cmd: &mut Command, scope: Option<WriterScope<'_>>) -> io::Result<Output> {
    #[cfg(windows)]
    {
        use std::process::Stdio;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, job) = crate::win_job::WriterJob::spawn_sync(cmd, scope)?;
        collect(child, job)
    }
    #[cfg(not(windows))]
    {
        let _ = scope;
        cmd.output()
    }
}

#[cfg(windows)]
pub(crate) fn collect(
    mut child: std::process::Child,
    job: crate::win_job::WriterJob,
) -> io::Result<Output> {
    use std::io::Read;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    std::thread::scope(|s| {
        let drain = |pipe: &mut dyn Read| -> io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        // Keep the Job in the closure: unwinding or failing to start a
        // reader closes it before the scoped threads are joined.
        let job = job;
        let out = std::thread::Builder::new().spawn_scoped(s, move || drain(&mut stdout))?;
        let err = std::thread::Builder::new().spawn_scoped(s, move || drain(&mut stderr))?;
        let status = child.wait();
        job.finish();
        Ok(Output {
            status: status?,
            stdout: out.join().expect("stdout reader panicked")?,
            stderr: err.join().expect("stderr reader panicked")?,
        })
    })
}

pub(crate) async fn async_output(
    cmd: &mut tokio::process::Command,
    scope: Option<WriterScope<'_>>,
) -> io::Result<Output> {
    #[cfg(windows)]
    {
        use std::process::Stdio;
        // As Command::output: a captured command never reads our stdin.
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, job) = crate::win_job::WriterJob::spawn_async(cmd, scope)?;
        // Every launcher Git call awaits this. Keep the concurrent drain off
        // the caller's future so deep graph futures do not grow per call site.
        Box::pin(crate::proc::AsyncHelper::from_writer(child, job).wait_with_output()).await
    }
    #[cfg(not(windows))]
    {
        let _ = scope;
        cmd.output().await
    }
}
