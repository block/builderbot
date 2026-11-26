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
    /// stash create` shapes one: `git stash apply <commit>` in the worktree
    /// brings the changes back.
    pub commit: String,
    /// The ref that keeps it from being pruned.
    pub reference: String,
}

/// Keep `commit` under a ref of its own in [`kept_changes_namespace`], so
/// that `git gc` does not prune it once nothing else names it. `repo` is
/// the clone or any worktree of it.
///
/// The ref is `<namespace><seconds>-<commit>`: named by the commit, so
/// keeping one never replaces another, and by when it was kept, which is
/// what its lifetime is counted from. A commit the session has kept
/// already keeps the ref, and the time, it has.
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
