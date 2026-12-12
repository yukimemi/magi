//! Entry point of the owned per-run test root (see `magi::test_root`).
//!
//! `setup` is the nextest setup script (`.config/nextest.toml`): it runs once
//! per run, before any test, and never fails the run - when it cannot own a
//! root it says so on stderr and the tests keep the ambient temp directory.
//! `monitor <slot>` is what `setup` starts, detached, from a private copy of
//! this executable: it removes the run's root after the owner has exited.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use magi::test_root::{self, Owner};

fn main() {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some("setup"), None) => setup(),
        (Some("monitor"), Some(slot)) => {
            if let Err(e) = test_root::monitor(Path::new(&slot)) {
                eprintln!("test root: {slot}: {e}");
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("usage: test_root setup | monitor <slot>");
            std::process::exit(2);
        }
    }
}

fn setup() {
    let namespace = test_root::default_namespace();
    let _ = std::fs::create_dir_all(&namespace);
    for line in test_root::sweep(&namespace).lines() {
        eprintln!("{line}");
    }
    match own_a_root(&namespace) {
        Ok(root) => {
            eprintln!("test root: {} (removed when the run ends)", root.display());
            if let Err(e) = export(&root) {
                eprintln!(
                    "test root: cannot write NEXTEST_ENV ({e}); tests use the ambient temp directory"
                );
            }
        }
        Err(e) => eprintln!("test root: not owned ({e}); tests use the ambient temp directory"),
    }
}

fn own_a_root(namespace: &Path) -> Result<PathBuf, String> {
    let owner = nextest_ancestor().ok_or("no nextest process among the ancestors")?;
    let run = test_root::create_run(namespace, &owner).map_err(|e| format!("create: {e}"))?;
    let started = (|| -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let dir = run.slot.join(test_root::MONITOR_DIR);
        std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
        let copy = dir.join(exe.file_name().ok_or("executable has no name")?);
        std::fs::copy(&exe, &copy).map_err(|e| format!("copy monitor: {e}"))?;
        spawn_detached(&copy, &run.slot, namespace).map_err(|e| format!("start monitor: {e}"))
    })();
    if let Err(e) = started {
        let _ = test_root::remove_tree(&run.slot);
        return Err(e);
    }
    Ok(run.root)
}

/// The identity of the nearest ancestor that is nextest: `cargo run` may sit
/// between this process and it.
fn nextest_ancestor() -> Option<Owner> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let mut system = System::new().ok()?;
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let mut at = system.process(Pid::from_u32(std::process::id()))?.parent();
    for _ in 0..8 {
        let process = system.process(at?)?;
        let name = process.name().to_string_lossy().to_lowercase();
        if name.starts_with("cargo-nextest") || name.starts_with("nextest") {
            return Owner::of(process.pid().as_u32());
        }
        at = process.parent();
    }
    None
}

/// Start the monitor without nextest's stdio pipes (nextest waits for them to
/// close) and, on Windows, outside nextest's job object and console.
fn spawn_detached(exe: &Path, slot: &Path, cwd: &Path) -> std::io::Result<()> {
    let diagnostics = std::fs::File::create(slot.join(test_root::FAILED_FILE))?;
    let build = || {
        let mut command = Command::new(exe);
        command
            .arg("monitor")
            .arg(slot)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(diagnostics.try_clone()?);
        Ok::<_, std::io::Error>(command)
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let flags = DETACHED_PROCESS | NEW_PROCESS_GROUP;
        // A job that forbids breakaway refuses the flag; the monitor then
        // lives only as long as the job allows and the next sweep covers it.
        if build()?
            .creation_flags(flags | BREAKAWAY_FROM_JOB)
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
        build()?.creation_flags(flags).spawn().map(drop)
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        build()?.process_group(0).spawn().map(drop)
    }
}

fn export(root: &Path) -> std::io::Result<()> {
    let Some(file) = std::env::var_os("NEXTEST_ENV") else {
        return Err(std::io::Error::other("NEXTEST_ENV is not set"));
    };
    let root = root.to_string_lossy();
    let mut out = std::fs::OpenOptions::new().append(true).open(file)?;
    for key in ["TMP", "TEMP", "TMPDIR", test_root::ENV_ROOT] {
        writeln!(out, "{key}={root}")?;
    }
    Ok(())
}
