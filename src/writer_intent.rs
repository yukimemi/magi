//! Windows writer evidence is local to the owning run, never to the checkout
//! (which need not exist yet). No evidence here authorizes reclamation.

use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct WriterScope<'a> {
    pub run_dir: &'a Path,
    pub worktree: &'a Path,
}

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
pub(crate) fn resolve(_: &Path) -> io::Result<Option<OwnedWriterScope>> {
    Ok(None)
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
#[cfg(windows)]
pub(crate) fn resolve(path: &Path) -> io::Result<Option<OwnedWriterScope>> {
    let Some(home) = crate::run::try_home() else {
        return Ok(None);
    };
    resolve_in(&home, path)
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
#[derive(Default, serde::Serialize)]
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

#[cfg(windows)]
pub(crate) struct WriterIntent {
    path: PathBuf,
    worktree: PathBuf,
    checkout_id: Option<CheckoutId>,
}

#[cfg(windows)]
impl WriterIntent {
    pub(crate) fn begin(scope: WriterScope<'_>) -> io::Result<Self> {
        let dir = scope.run_dir.join("writer-intents");
        match std::fs::create_dir(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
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
            worktree,
        };
        intent.publish(false)?;
        Ok(intent)
    }

    // Deliberately no Drop implementation: loss of the owner is not proof.
    pub(crate) fn complete(self) -> io::Result<()> {
        self.publish(true)
    }

    fn publish(&self, complete: bool) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt as _;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
        }
        #[derive(serde::Serialize)]
        struct Record<'a> {
            version: u32,
            worktree: &'a Path,
            checkout_id: &'a Option<CheckoutId>,
            state: &'static str,
        }
        let mut tmp = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        serde_json::to_writer(
            tmp.as_file_mut(),
            &Record {
                version: 1,
                worktree: &self.worktree,
                checkout_id: &self.checkout_id,
                state: if complete { "complete" } else { "pending" },
            },
        )?;
        tmp.as_file().sync_all()?;
        let tmp = tmp.into_temp_path();
        let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let (src, dst) = (wide(&tmp), wide(&self.path));
        // WRITE_THROUGH; REPLACE_EXISTING only when advancing this operation.
        // A UUID collision at begin must never overwrite an unfinished writer.
        if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 8 | u32::from(complete)) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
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
