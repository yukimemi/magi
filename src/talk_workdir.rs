//! Where a chat turn runs once [`Talk::repo`] is gone.
//!
//! A chat opened in a linked worktree keeps that path as its identity: goal
//! observation, task/run membership and control scope all compare against
//! [`Talk::repo`], so it never changes here. Only the directory the CLI process
//! starts in falls back, to the same repository's main checkout. See
//! `docs/conventions/chat.md`, "A chat whose working directory was removed".

use std::path::{Path, PathBuf};

use crate::agent::SeatState;
use crate::queue::Queue;

use super::{SEAT, Talk};

/// The main checkout `repo` belongs to: `repo` itself for a normal checkout,
/// the checkout owning the shared `.git` for a linked worktree. `None` when
/// `repo` is no checkout (or is gone).
pub(super) fn checkout_of(repo: &Path) -> Option<PathBuf> {
    let main = crate::repos::main_checkout(repo)?;
    Some(main.canonicalize().unwrap_or(main))
}

/// The directory this turn's CLI runs in, or why there is none.
///
/// [`Talk::repo`] while it exists. Otherwise, in order: the recorded
/// [`Talk::checkout`], the fallback an earlier turn already moved to, the
/// repository of the chat's own task, and finally the single checkout under
/// `[repos] roots` whose `<owner>/<repo>` names a component of the missing path.
pub(super) fn resolve(
    talk: &Talk,
    queue: Option<&Queue>,
    roots: &[PathBuf],
) -> Result<PathBuf, String> {
    if talk.repo.is_dir() {
        return Ok(talk.repo.clone());
    }
    let mut tried = Vec::new();
    match talk.checkout.as_deref() {
        Some(dir) if dir.is_dir() => return Ok(dir.to_path_buf()),
        Some(dir) => tried.push(format!("recorded checkout {} is gone too", dir.display())),
        None => tried.push("no checkout was recorded".to_owned()),
    }
    if let Some(dir) = talk.workdir.as_deref().filter(|dir| dir.is_dir()) {
        return Ok(dir.to_path_buf());
    }
    match task_repo(talk, queue) {
        Ok(dir) => return Ok(dir),
        Err(why) => tried.push(why),
    }
    match by_roots(&talk.repo, roots) {
        Ok(dir) => return Ok(dir),
        Err(why) => tried.push(why),
    }
    Err(format!(
        "working directory {} no longer exists and no fallback was found ({}); \
         restore it or start a new chat",
        talk.repo.display(),
        tried.join("; ")
    ))
}

/// The repository of the task this chat belongs to: the task named by a
/// `task-<id>` chat, else the one repository every task this chat filed or
/// owns (`Task::chat`) still has on disk.
fn task_repo(talk: &Talk, queue: Option<&Queue>) -> Result<PathBuf, String> {
    let Some(queue) = queue else {
        return Err("no task queue to consult".to_owned());
    };
    if let Some(task) = talk
        .id
        .strip_prefix("task-")
        .and_then(|id| queue.get(id).ok())
        && task.repo.is_dir()
    {
        return Ok(task.repo);
    }
    let mut repos: Vec<PathBuf> = super::tasks_of(queue, &talk.id)
        .into_iter()
        .map(|task| task.repo)
        .filter(|repo| repo.is_dir())
        .collect();
    repos.sort();
    repos.dedup();
    match repos.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err("no task of this chat names an existing repository".to_owned()),
        many => Err(format!(
            "this chat's tasks name {} different repositories",
            many.len()
        )),
    }
}

/// The single `[repos] roots` checkout named `<owner>/<repo>` by two adjacent
/// components of `missing`, deepest first (a renri worktree is
/// `<wt>/<owner>/<repo>/<branch>`). The first pair with any match decides; more
/// than one match there is refused rather than guessed.
fn by_roots(missing: &Path, roots: &[PathBuf]) -> Result<PathBuf, String> {
    if roots.is_empty() {
        return Err("[repos] roots is empty".to_owned());
    }
    let found = crate::repos::scan(roots);
    for dir in missing.ancestors() {
        let (Some(name), Some(owner)) = (
            dir.file_name().and_then(|n| n.to_str()),
            dir.parent()
                .and_then(Path::file_name)
                .and_then(|n| n.to_str()),
        ) else {
            continue;
        };
        let wanted = format!("{owner}/{name}");
        let mut hits = found.iter().filter(|repo| repo.name == wanted);
        match (hits.next(), hits.next()) {
            (None, _) => {}
            (Some(only), None) => return Ok(only.path.clone()),
            (Some(_), Some(_)) => {
                return Err(format!(
                    "`{wanted}` matches more than one checkout under [repos] roots"
                ));
            }
        }
    }
    Err("no checkout under [repos] roots matches the missing path".to_owned())
}

/// Note a change of working directory on `talk`: the owner-visible note on the
/// turn it changes, `None` otherwise.
///
/// A moved turn starts a fresh CLI session (normal fresh briefing plus the
/// transcript): some CLIs key their sessions by directory and cannot resume
/// one from elsewhere, and the old session's paths are wrong anyway.
pub(super) fn settle(talk: &mut Talk, dir: &Path) -> Option<String> {
    if talk.workdir.as_deref().unwrap_or(&talk.repo) == dir {
        return None;
    }
    let note = if dir == talk.repo {
        format!(
            "working directory {} is back; running there again",
            talk.repo.display()
        )
    } else {
        format!(
            "working directory {} is gone; running in {}",
            talk.repo.display(),
            dir.display()
        )
    };
    talk.workdir = (dir != talk.repo).then(|| dir.to_path_buf());
    talk.seat = SeatState::new(SEAT, &talk.agent, crate::rng::entropy());
    Some(note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{Source, Task};

    fn talk(id: &str, repo: PathBuf) -> Talk {
        super::super::seeded_for_test(id, repo)
    }

    #[test]
    fn an_existing_repo_is_used_as_is() {
        let tmp = tempfile::tempdir().unwrap();
        let mut t = talk("20260101-000000-0001", tmp.path().to_owned());
        t.checkout = Some(tmp.path().join("elsewhere"));
        assert_eq!(resolve(&t, None, &[]), Ok(tmp.path().to_owned()));
        assert_eq!(settle(&mut t, tmp.path()), None);
        assert_eq!(t.workdir, None);
    }

    #[test]
    fn a_missing_worktree_runs_in_its_recorded_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path().join("main");
        std::fs::create_dir(&checkout).unwrap();
        let mut t = talk("20260101-000000-0002", tmp.path().join("gone"));
        t.checkout = Some(checkout.clone());
        assert_eq!(resolve(&t, None, &[]), Ok(checkout.clone()));
    }

    #[test]
    fn a_legacy_task_chat_falls_back_to_its_task_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = Queue::at(tmp.path().join("queue"));
        let repo = tmp.path().join("canonical");
        std::fs::create_dir(&repo).unwrap();
        let mut task = Task::new("x".into(), "x".into(), repo.clone(), Source::Human);
        queue.put(&mut task).unwrap();
        let t = talk(&format!("task-{}", task.id), tmp.path().join("gone"));
        assert_eq!(resolve(&t, Some(&queue), &[]), Ok(repo.clone()));

        // A chat that filed the task finds it through `tasks_of`.
        let mut filed = Task::new(
            "y".into(),
            "y".into(),
            repo.clone(),
            Source::Agent {
                run: "20260101-000000-0003".into(),
                node: crate::queue::CHAT_NODE.into(),
            },
        );
        queue.put(&mut filed).unwrap();
        let t = talk("20260101-000000-0003", tmp.path().join("gone"));
        assert_eq!(resolve(&t, Some(&queue), &[]), Ok(repo));
    }

    #[test]
    fn roots_resolve_the_owner_and_repo_named_by_the_worktree_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("src");
        let canonical = root.join("github.com/yukimemi/omp-term.nvim");
        std::fs::create_dir_all(canonical.join(".git")).unwrap();
        let gone = tmp
            .path()
            .join("wt/yukimemi/omp-term.nvim/fix-switch-from-prompt");
        let t = talk("20260101-000000-0004", gone);
        let got = resolve(&t, None, std::slice::from_ref(&root)).unwrap();
        assert_eq!(got, canonical.canonicalize().unwrap());

        // Two hosts holding the same owner/repo are refused, not guessed.
        std::fs::create_dir_all(root.join("gitlab.com/yukimemi/omp-term.nvim/.git")).unwrap();
        let err = resolve(&t, None, &[root]).unwrap_err();
        assert!(err.contains("more than one checkout"), "{err}");
    }

    #[test]
    fn nothing_resolvable_names_the_missing_path_and_what_was_tried() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("gone");
        let mut t = talk("20260101-000000-0005", gone.clone());
        t.checkout = Some(tmp.path().join("also-gone"));
        let err = resolve(&t, None, &[]).unwrap_err();
        assert!(err.contains(&gone.display().to_string()), "{err}");
        assert!(err.contains("also-gone"), "{err}");
        assert!(err.contains("no task queue"), "{err}");
        assert!(err.contains("[repos] roots"), "{err}");
    }

    #[test]
    fn settling_resets_the_session_once_and_keeps_the_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("gone");
        let mut t = talk("20260101-000000-0006", gone.clone());
        t.seat.turns = 3;
        let note = settle(&mut t, tmp.path()).expect("moved");
        assert!(note.contains("is gone; running in"), "{note}");
        assert_eq!(t.seat.turns, 0);
        assert_eq!(t.repo, gone);
        assert_eq!(t.workdir.as_deref(), Some(tmp.path()));
        t.seat.turns = 1;
        assert_eq!(settle(&mut t, tmp.path()), None);
        assert_eq!(t.seat.turns, 1);
    }

    #[test]
    fn a_linked_worktree_records_its_main_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir_all(main.join(".git/worktrees/wt")).unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/wt").display()),
        )
        .unwrap();
        let main = main.canonicalize().unwrap();
        assert_eq!(checkout_of(&wt), Some(main.clone()));
        assert_eq!(checkout_of(&main), Some(main));
        assert_eq!(checkout_of(&tmp.path().join("gone")), None);
    }
}
