//! A mark that a session's commits are on its branch, written before
//! anything else records the landing.
//!
//! Recording a landing takes two writes that nothing makes one: the
//! snapshot of the branch's worktree is let go, and then the session's row
//! says it has landed. A crash or a failed write between them leaves the
//! commits on the branch and a row that says they are not. Git can often
//! tell from the commits themselves ([`range_landed_at`]), but not when a
//! pick was resolved by hand, which makes a different change from its
//! original, nor for a merge or an empty commit. The mark says it for
//! every landing, and git stays the record of it.
//!
//! [`range_landed_at`]: super::range_landed_at

use std::path::Path;

use super::super::cli::{self, GitError};
use super::super::worktree::is_plain_id_segment;
use super::snapshot::resolve_commit;

/// Every session's marks are under here.
const LANDED_ROOT: &str = "refs/staged/landed/";

/// `refs/staged/landed/<session-id>/`.
fn landing_mark_namespace(session_id: &str) -> Result<String, GitError> {
    if !is_plain_id_segment(session_id) {
        return Err(GitError::CommandFailed(format!(
            "session id cannot name a ref: {session_id:?}"
        )));
    }
    Ok(format!("{LANDED_ROOT}{session_id}/"))
}

/// `refs/staged/landed/<session-id>/<side-head>`: named by the last of the
/// session's own commits, so a mark only ever speaks for the range it was
/// written for. A session that is continued after it landed has new
/// commits and a new head, and a mark left over from its earlier landing
/// says nothing about them.
fn landing_mark(session_id: &str, side_head: &str) -> Result<String, GitError> {
    let namespace = landing_mark_namespace(session_id)?;
    if side_head.is_empty() || !side_head.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(GitError::CommandFailed(format!(
            "not a commit id to name a ref by: {side_head:?}"
        )));
    }
    Ok(format!("{namespace}{side_head}"))
}

/// Mark that the session's commits, the last of which is `side_head` in
/// its own worktree, are on the branch at `landed_at`. `repo` is the clone
/// or any worktree of it.
pub fn mark_landing(
    repo: &Path,
    session_id: &str,
    side_head: &str,
    landed_at: &str,
) -> Result<(), GitError> {
    let mark = landing_mark(session_id, side_head)?;
    cli::run(repo, &["update-ref", &mark, landed_at])?;
    Ok(())
}

/// The commit the session's range ending at `side_head` was marked as
/// landed at, or `None` when it has no mark. Whether that commit is still
/// on the branch is for the caller to ask.
pub fn marked_landing(
    repo: &Path,
    session_id: &str,
    side_head: &str,
) -> Result<Option<String>, GitError> {
    resolve_commit(repo, &landing_mark(session_id, side_head)?)
}

/// Delete every landing mark of the session: its landing is recorded, or
/// its commits came back off the branch, or the session is gone. Marks
/// that are not there are fine.
pub fn discard_landing_marks(repo: &Path, session_id: &str) -> Result<(), GitError> {
    let namespace = landing_mark_namespace(session_id)?;
    let marks = cli::run_lite(repo, &["for-each-ref", "--format=%(refname)", &namespace])?;
    for mark in marks.lines().filter(|mark| !mark.is_empty()) {
        cli::run(repo, &["update-ref", "-d", mark])?;
    }
    Ok(())
}

/// The sessions that have a landing mark in `repo`, sorted.
pub fn list_landing_marks(repo: &Path) -> Result<Vec<String>, GitError> {
    let output = cli::run_lite(repo, &["for-each-ref", "--format=%(refname)", LANDED_ROOT])?;
    let mut sessions: Vec<String> = output
        .lines()
        .filter_map(|name| name.strip_prefix(LANDED_ROOT)?.split_once('/'))
        .map(|(session_id, _)| session_id)
        .filter(|session_id| is_plain_id_segment(session_id))
        .map(str::to_string)
        .collect();
    sessions.sort();
    sessions.dedup();
    Ok(sessions)
}
