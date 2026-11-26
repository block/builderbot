//! Deleting a commit on a branch that has independent commit sessions.
//!
//! [`delete_commit`](super::delete_commit) was written for sessions that
//! hold their branch from start to finish. Two things it took for granted
//! stop being true once a commit session implements beside the branch's
//! other work and lands afterwards:
//!
//! - **A commit row's `created_at` is about when the commit landed.** It
//!   is when the session started. For an independent session the two are
//!   as far apart as the implementation and the wait for the branch, and
//!   other commits land, and are reviewed, in between
//!   ([`reviewed_after_landing`]).
//! - **Nothing else is writing in the branch's worktree.** A session that
//!   is landing its commits is ([`ensure_no_integration_is_landing`]).
//!
//! Nothing here is stored: the rule reads the phase off the session's row
//! and the two timestamps a commit row already has.

use crate::store::{Commit, IndependentPhase, Review, SessionStatus, Store};

/// Whether `commit` is the commit of an independent commit session: one
/// that implemented beside the branch's other work and landed afterwards.
/// A commit whose session is gone, or cannot be read, counts as a serial
/// session's, which is the rule every commit had before.
pub(super) fn commit_of_independent_session(store: &Store, commit: &Commit) -> bool {
    commit
        .session_id
        .as_deref()
        .and_then(|session_id| store.get_session(session_id).ok().flatten())
        .is_some_and(|session| session.independent_phase.is_some())
}

/// For the commit of an independent session: whether `review`, created
/// since the session started, was made after the commit landed.
///
/// The row of such a commit is created when its session starts, and the
/// session then implements for as long as it takes and waits its turn on
/// the branch's queue. Other commits land in that time, by design, and
/// are reviewed. Those reviews say nothing about this commit and stay.
///
/// What tells them apart is on the two rows already:
///
/// - `updated_at` of the commit row is when its SHA was last written,
///   which is the landing. For a session that was continued and landed
///   again it is the later landing, the one whose commit the row names.
/// - A review names the commit it was made at. One made at this commit
///   was made with it on the branch, whenever that was: a rebase writes
///   the SHA again, and moves `updated_at` with it, but carries the
///   reviews of the old SHA over to the new one.
pub(super) fn reviewed_after_landing(review: &Review, commit: &Commit, sha: &str) -> bool {
    review.created_at >= commit.updated_at || review.commit_sha == sha
}

/// Refuse to take a commit off a local branch while an independent commit
/// session is landing on it.
///
/// A `running` row in the integrating phase has the branch's worktree: its
/// agent is cherry-picking there, on top of a snapshot pinned at the tip.
/// A reset under it moves the branch below that tip, so the turn fails its
/// check and the worktree is left needing attention. Where the commit is
/// an earlier landing of the same session, the delete would also take the
/// row from under its run.
///
/// The caller holds the branch's launch lock, which a claim takes to start
/// a landing, so none starts between this and the reset.
pub(super) fn ensure_no_integration_is_landing(
    store: &Store,
    branch_id: &str,
) -> Result<(), String> {
    let landing = store
        .get_unlanded_independent_sessions_for_branch(branch_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .any(|session| {
            session.status == SessionStatus::Running
                && session.independent_phase == Some(IndependentPhase::Integrating)
        });
    if landing {
        return Err(
            "A session is landing its commits on this branch right now. Wait for it to \
             finish, or stop it, then delete the commit."
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
