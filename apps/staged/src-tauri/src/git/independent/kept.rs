//! Commits Staged keeps under refs of their own: work it took out of a
//! worktree, or let go of, without knowing it is anywhere else.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::super::cli::{self, GitError};
use super::super::worktree::is_plain_id_segment;
use super::snapshot::resolve_commit;

/// Every session's kept refs are under here.
const KEPT_ROOT: &str = "refs/staged/kept/";

/// `refs/staged/kept/<session-id>/`, which holds the commits Staged took
/// out of a worktree for the session, or let go of, without knowing they
/// are anywhere else ([`keep_changes`]).
///
/// It is outside the snapshot's namespace on purpose: nothing that drops a
/// snapshot, for a session that landed or one that is gone, reaches it.
/// Each ref is somebody's work until they have looked. What lets go of one
/// is its age, and only once nothing points the user at it any more: see
/// [`list_kept_refs`] and `independent_cleanup::sweep_kept_refs_in`.
pub fn kept_changes_namespace(session_id: &str) -> Result<String, GitError> {
    if !is_plain_id_segment(session_id) {
        return Err(GitError::CommandFailed(format!(
            "session id cannot name a ref: {session_id:?}"
        )));
    }
    Ok(format!("{KEPT_ROOT}{session_id}/"))
}

/// A commit that [`keep_changes`] put under a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptChanges {
    /// The commit. One that holds uncommitted changes is shaped as `git
    /// stash create` shapes one. `git stash apply <commit>` reads it, but
    /// only into a worktree that has none of its files changed or
    /// untracked, so what a reader is told to run is `git restore` from it
    /// ([`list_kept_commit_files`]).
    pub commit: String,
    /// The ref that keeps it from being pruned.
    pub reference: String,
}

impl KeptChanges {
    /// The namespace the ref is in, `refs/staged/kept/<session-id>/`. It
    /// is what a text that someone reads later names, with the commit: the
    /// ref's own name changes when its time is counted again
    /// ([`restamp_kept_refs`]), and the commit and the namespace do not.
    pub fn namespace(&self) -> &str {
        self.reference
            .rfind('/')
            .map_or(self.reference.as_str(), |slash| &self.reference[..=slash])
    }
}

/// Keep `commit` under a ref of its own in [`kept_changes_namespace`], so
/// that `git gc` does not prune it once nothing else names it. `repo` is
/// the clone or any worktree of it.
///
/// The ref is `<namespace><seconds>-<commit>`: named by the commit, so
/// keeping one never replaces another, and by a time, which is what its
/// lifetime is counted from: when it was kept, until the session lands or
/// is deleted, which starts the count again ([`restamp_kept_refs`]). A
/// commit the session has kept already keeps the ref, and the time, it
/// has.
pub fn keep_changes(repo: &Path, session_id: &str, commit: &str) -> Result<KeptChanges, GitError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    keep_changes_at(repo, session_id, commit, now)
}

/// [`keep_changes`] with the time passed in, in seconds since the epoch.
pub(crate) fn keep_changes_at(
    repo: &Path,
    session_id: &str,
    commit: &str,
    kept_at: u64,
) -> Result<KeptChanges, GitError> {
    let namespace = kept_changes_namespace(session_id)?;
    let Some(commit) = resolve_commit(repo, commit)? else {
        return Err(GitError::CommandFailed(format!(
            "cannot keep {commit}: it is not a commit"
        )));
    };
    let already = list_refs_under(repo, &namespace)?
        .into_iter()
        .find(|(_, kept)| *kept == commit);
    if let Some((reference, commit)) = already {
        return Ok(KeptChanges { commit, reference });
    }
    let reference = format!("{namespace}{kept_at}-{commit}");
    cli::run(repo, &["update-ref", &reference, &commit])?;
    Ok(KeptChanges { commit, reference })
}

/// Count the lifetime of every commit kept for the session from now: give
/// each of its kept refs the current time in its name. Returns how many
/// were renamed. `repo` is the clone or any worktree of it.
///
/// For the moment nothing points anyone at the commits any more: the
/// session has landed, or it has been deleted. Until then the refs stay
/// whatever their age, and the row says where they are; from then on they
/// have their time, and that time has to start then. Counted from when a
/// commit was first kept, a session that sat failed for longer than the
/// lifetime and then landed would lose its kept commits at the next
/// launch, the moment its row stopped naming them.
pub fn restamp_kept_refs(repo: &Path, session_id: &str) -> Result<usize, GitError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    restamp_kept_refs_at(repo, session_id, now)
}

/// [`restamp_kept_refs`] with the time passed in, in seconds since the
/// epoch.
///
/// A ref whose name already gives that time or a later one is left as it
/// is, and so is one whose name gives no time, which is never old. The new
/// ref is written before the old one is deleted, so the commit is named
/// throughout.
pub(crate) fn restamp_kept_refs_at(
    repo: &Path,
    session_id: &str,
    at: u64,
) -> Result<usize, GitError> {
    let namespace = kept_changes_namespace(session_id)?;
    let mut renamed = 0;
    for (reference, commit) in list_refs_under(repo, &namespace)? {
        let kept_at = reference
            .strip_prefix(&namespace)
            .and_then(|name| name.split_once('-'))
            .and_then(|(seconds, _)| seconds.parse::<u64>().ok());
        if !kept_at.is_some_and(|kept_at| kept_at < at) {
            continue;
        }
        let restamped = format!("{namespace}{at}-{commit}");
        cli::run(repo, &["update-ref", &restamped, &commit])?;
        cli::run(repo, &["update-ref", "-d", &reference, &commit])?;
        renamed += 1;
    }
    Ok(renamed)
}

/// The files a kept commit holds, by where in it each one is. The commit
/// has the shape of a stash: its own tree is the tracked files as they
/// were on disk, and its third parent, when it has one, the files git did
/// not track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeptFiles {
    /// Files git tracked, as they were on disk: in the commit's own tree.
    pub tracked: Vec<String>,
    /// Files git did not track: in the tree of the commit's third parent.
    pub untracked: Vec<String>,
    /// Tracked files that were not on disk. The commit has no file for
    /// them, and a git command that names one of them there fails.
    pub deleted: Vec<String>,
}

/// Everything `commit` holds that its first parent does not, read from the
/// commit itself: for one that holds a worktree's whole uncommitted state
/// and nothing else, which is what a snapshot's changes and a side
/// worktree's leftovers are. `repo` is the clone or any worktree of it.
pub fn list_kept_commit_files(repo: &Path, commit: &str) -> Result<KeptFiles, GitError> {
    let list = |args: &[&str]| -> Result<Vec<String>, GitError> {
        Ok(cli::run(repo, args)?
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect())
    };
    let (parent, third_parent) = (format!("{commit}^1"), format!("{commit}^3"));
    let changed = |filter: &str| {
        list(&[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            filter,
            &parent,
            commit,
        ])
    };
    // The commit and its parents, on one line.
    let parents = cli::run(repo, &["rev-list", "--parents", "-n", "1", commit])?;
    let untracked = if parents.split_whitespace().count() > 3 {
        list(&[
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            "--full-tree",
            &third_parent,
        ])?
    } else {
        Vec::new()
    };
    Ok(KeptFiles {
        tracked: changed("--diff-filter=d")?,
        untracked,
        deleted: changed("--diff-filter=D")?,
    })
}

/// The commits kept for a session under [`kept_changes_namespace`], sorted.
pub fn list_kept_changes(repo: &Path, session_id: &str) -> Result<Vec<String>, GitError> {
    let namespace = kept_changes_namespace(session_id)?;
    let mut commits: Vec<String> = list_refs_under(repo, &namespace)?
        .into_iter()
        .map(|(_, commit)| commit)
        .collect();
    commits.sort();
    commits.dedup();
    Ok(commits)
}

/// One ref of [`kept_changes_namespace`], as [`list_kept_refs`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptRef {
    /// The session it was kept for.
    pub session_id: String,
    pub reference: String,
    pub commit: String,
    /// When it was kept, in seconds since the epoch, as its name says.
    /// `None` for a name that says nothing, which nothing should take for
    /// an old one.
    pub kept_at: Option<u64>,
}

/// Every kept ref in `repo`, the clone or any worktree of it, sorted by
/// name.
pub fn list_kept_refs(repo: &Path) -> Result<Vec<KeptRef>, GitError> {
    let mut kept: Vec<KeptRef> = list_refs_under(repo, KEPT_ROOT)?
        .into_iter()
        .filter_map(|(reference, commit)| {
            let (session_id, name) = reference.strip_prefix(KEPT_ROOT)?.split_once('/')?;
            if !is_plain_id_segment(session_id) {
                return None;
            }
            let kept_at = name
                .split_once('-')
                .and_then(|(seconds, _)| seconds.parse().ok());
            Some(KeptRef {
                session_id: session_id.to_string(),
                kept_at,
                reference,
                commit,
            })
        })
        .collect();
    kept.sort_by(|a, b| a.reference.cmp(&b.reference));
    Ok(kept)
}

/// Delete a kept ref, if it still names the commit it was listed with.
pub fn delete_kept_ref(repo: &Path, kept: &KeptRef) -> Result<(), GitError> {
    cli::run(repo, &["update-ref", "-d", &kept.reference, &kept.commit])?;
    Ok(())
}

/// The refs under `prefix`, each with the object it names.
fn list_refs_under(repo: &Path, prefix: &str) -> Result<Vec<(String, String)>, GitError> {
    // Reads ref names only: nothing here needs the login shell's env.
    let output = cli::run_lite(
        repo,
        &["for-each-ref", "--format=%(refname) %(objectname)", prefix],
    )?;
    Ok(output
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(reference, commit)| (reference.to_string(), commit.to_string()))
        .collect())
}
