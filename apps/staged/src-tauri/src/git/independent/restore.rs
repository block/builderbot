//! Putting a worktree back to where an integration turn found it.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::super::cli::{self, GitError};
use super::super::refs::is_ancestor;
use super::capture::{capture, differing_paths, Captured};
use super::kept::{keep_changes, KeptChanges};
use super::operation::{operation_in_progress, GitOperation};
use super::snapshot::{
    discard_integration_snapshot, integration_snapshot_namespace, list_uncommitted_paths, parents,
    pinned_integration_snapshot, record_branch_left_at, PinnedSnapshot,
};

/// How long a restore keeps trying a git command that found the index
/// locked. An agent is killed as one process, so a git or test command it
/// started can hold `index.lock` for a moment after it.
const INDEX_LOCK_WAIT: Duration = Duration::from_secs(10);
const INDEX_LOCK_POLL: Duration = Duration::from_millis(100);

/// What the caller of a restore knows about the worktree since the
/// snapshot was taken. A restore resets the branch, so it has to know that
/// what it would take off the branch is the attempt's and nobody else's.
///
/// It says nothing about what is uncommitted there. The row that holds a
/// worktree keeps Staged's other sessions out of it, and nobody else: the
/// user, or an editor's tooling, can write there during a turn. So every
/// restore, whatever it knows, first records what is in the worktree and
/// keeps what is not the snapshot's under a ref ([`SetAside`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinceSnapshot {
    /// The caller has kept every other writer Staged starts out of the
    /// worktree since the snapshot was taken: it is the attempt's own run,
    /// or the recovery of a row that still holds the branch for it. What
    /// is on the branch past the tip is the attempt's.
    Held,
    /// The attempt ended and the worktree has been open to other work
    /// since. The branch is reset only where it is still at the commit the
    /// attempt is recorded to have left it at
    /// ([`PinnedSnapshot::branch_last_seen_at`]): anywhere else, something
    /// has landed or been taken off since, and a reset would undo it.
    Released,
    /// [`Self::Released`], from a caller that has nowhere to say what was
    /// set aside: a pass at launch, with no user asking for it. Where the
    /// worktree has uncommitted work that is not the snapshot's, it
    /// changes nothing at all ([`HeadLeftAlone::UncommittedWorkSince`])
    /// and leaves the restore to a caller that can say.
    ReleasedUnattended,
}

impl SinceSnapshot {
    /// Whether the worktree has been open to other work since the snapshot.
    fn released(self) -> bool {
        matches!(self, Self::Released | Self::ReleasedUnattended)
    }
}

/// What [`restore_worktree_to_snapshot`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// The session has no snapshot pinned, so the worktree is not owed a
    /// restore: none was taken, or an earlier restore finished. Nothing was
    /// touched.
    NothingPinned,
    /// The branch is back at the tip with the uncommitted changes it had
    /// when the snapshot was taken, and the snapshot is gone.
    Restored {
        /// The commit the branch is back at: `HEAD` when the snapshot was
        /// taken.
        tip: String,
        /// The operation that was in progress and has been ended.
        aborted: Option<GitOperation>,
        /// Where `HEAD` was before the restore. When that is not the tip,
        /// the commits up to it are no longer on the branch, and
        /// `set_aside` says which ref keeps them.
        head_before: String,
        /// The untracked files that had appeared since the snapshot and
        /// were removed, sorted. Each is in the commit `set_aside` names.
        removed_untracked: Vec<String>,
        /// What was in the worktree, was not the snapshot's, and is no
        /// longer there. `None` when there was nothing of the kind.
        set_aside: Option<SetAside>,
    },
    /// `HEAD` is not where the turn could have left it, so something else
    /// moved it and it was left alone: nothing was reset, re-applied or
    /// removed, and the snapshot stays pinned. The worktree needs attention.
    HeadLeftAlone {
        /// The commit the snapshot was taken at, where `HEAD` was not put.
        tip: String,
        /// The operation that was in progress and has been ended.
        aborted: Option<GitOperation>,
        /// Where `HEAD` is.
        head: String,
        why: HeadLeftAlone,
        /// What ending the operation in progress took out of the worktree.
        /// `None` when nothing was in progress: nothing was changed then.
        set_aside: Option<SetAside>,
    },
}

/// What a restore took out of a worktree, each part under a ref of the
/// session's kept refs ([`keep_changes`]) before the restore changed
/// anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetAside {
    /// The commit holding everything uncommitted that was in the worktree
    /// (the index, the tracked files as they were on disk and the
    /// untracked files that had appeared since the snapshot), and the ref
    /// that keeps it. `None` when what was uncommitted was the snapshot's
    /// own, which the restore puts back.
    ///
    /// It is shaped as a stash is, untracked files included (`untracked`,
    /// `deleted`). It was made on the commit
    /// `HEAD` was at, which is its first parent, so it also keeps the
    /// commits that were on the branch then. It holds the worktree's whole
    /// uncommitted state: the snapshot's own changes too, where they were
    /// still there.
    pub changes: Option<KeptChanges>,
    /// The paths whose uncommitted state was not the snapshot's, sorted:
    /// tracked files, unmerged files and new untracked files. Empty when
    /// `changes` is `None`.
    pub paths: Vec<String>,
    /// The ones of `paths` that git did not track, sorted. `changes` has
    /// them in its third parent, not in its own tree.
    pub untracked: Vec<String>,
    /// The ones of `paths` that were not on disk, sorted: tracked files
    /// that had been deleted. `changes` has no file for them, in its tree
    /// or its third parent, so nothing can be taken from it at these
    /// paths, and a git command that names one of them there fails.
    pub deleted: Vec<String>,
    /// Commits that are no longer on the branch and that `changes` does
    /// not reach, each the last of its line: where `HEAD` was, for a
    /// worktree with nothing uncommitted to keep, and where the branch
    /// was under a rebase that was aborted.
    pub commits: Vec<KeptChanges>,
}

impl SetAside {
    fn is_empty(&self) -> bool {
        self.changes.is_none() && self.commits.is_empty()
    }

    /// Every commit that was kept.
    fn kept(&self) -> impl Iterator<Item = &KeptChanges> {
        self.changes.iter().chain(&self.commits)
    }
}

/// A restore that failed part way.
#[derive(Debug)]
pub struct RestoreFailed {
    pub error: GitError,
    /// What the restore had kept by then. The failure may have come after
    /// the worktree was changed, so this may be the only place that work
    /// is now: whoever reports the failure has to name it. Boxed to keep
    /// the error small.
    pub set_aside: Option<Box<SetAside>>,
}

impl std::fmt::Display for RestoreFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for RestoreFailed {}

/// Why a restore did not reset `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadLeftAlone {
    /// The worktree no longer has the branch checked out: `HEAD` is on
    /// `checked_out`, or detached when that is `None`. A reset here would
    /// move the wrong thing.
    NotOnBranch { checked_out: Option<String> },
    /// The branch no longer descends from the tip. It was rewound or
    /// rewritten, by a reset to origin for one, and stays where it was put.
    DoesNotDescendFromTip,
    /// For a [`SinceSnapshot::Released`] restore: the branch is not at
    /// `last_seen_at`, where the attempt left it, so it has moved since
    /// and what is on it now is not the attempt's to take off. Nothing at
    /// all was touched, an operation in progress included.
    MovedSinceAttempt { last_seen_at: String },
    /// For a [`SinceSnapshot::ReleasedUnattended`] restore: the worktree
    /// has uncommitted work at these paths that is not the snapshot's, and
    /// a reset would have to set it aside. Nothing at all was touched, an
    /// operation in progress included.
    UncommittedWorkSince { paths: Vec<String> },
}

/// Put `worktree` back to how [`snapshot_uncommitted_changes`] found it:
/// `branch` checked out at the snapshot's tip, with the uncommitted changes
/// the snapshot holds. For an integration turn that was stopped, failed,
/// was paused, or left something that did not pass validation.
///
/// The rule every restore keeps: **nothing in the worktree is reset,
/// aborted away or deleted unless a ref holds it first.** Whatever the
/// caller knows about who else Staged let in ([`SinceSnapshot`]), the user
/// or an editor may have written there since the snapshot, and nothing
/// tells their work from what the turn left.
///
/// In order:
///
/// 1. Without a pinned snapshot, nothing is done
///    ([`RestoreOutcome::NothingPinned`]). The snapshot is pinned from
///    before the turn until a restore completes, so a second restore, or
///    one after a crash that came just after the first, finds none and
///    leaves alone whatever has been done to the worktree since. The tip
///    and the list of untracked files are read from the snapshot, so they
///    are the ones the changes were taken with whatever else has been
///    recorded, and a restore after a crash has them too.
/// 2. A restore that did not hold the worktree ([`SinceSnapshot::Released`])
///    goes no further unless `branch` is at the commit the attempt left it
///    at ([`HeadLeftAlone::MovedSinceAttempt`]).
/// 3. With no operation in progress, a `HEAD` that is not the restore's to
///    reset is known already: the worktree is off `branch`, or the branch
///    no longer descends from the tip. The restore stops there, having
///    changed nothing ([`RestoreOutcome::HeadLeftAlone`]).
/// 4. **The capture.** What is in the worktree now is read, changing
///    nothing: the index, the tracked files as they are on disk, and the
///    untracked files that are not in the snapshot's list. Unmerged files
///    are read as they are on disk. Where any of it is not the snapshot's
///    own uncommitted state, all of it goes in one commit, made on `HEAD`
///    and shaped as a stash, which is kept under a ref of the session's
///    ([`keep_changes`]) and reported ([`SetAside`]). Where it is, and
///    `HEAD` is past the tip, `HEAD` is kept instead: the reset takes
///    those commits off the branch.
///
///    A capture that fails is the end of the restore, with the worktree
///    exactly as it was. So is an untracked repository nested where the
///    restore would write, which no commit can hold. And a restore from a
///    caller with nobody to tell ([`SinceSnapshot::ReleasedUnattended`])
///    ends here, untouched, if there is uncommitted work to set aside
///    ([`HeadLeftAlone::UncommittedWorkSince`]).
/// 5. The files that were untracked when the snapshot was taken and have
///    been added to the index since, by a `git add -A` for one, are taken
///    out of it again, so that they stay on disk through what follows.
/// 6. An operation in progress is ended with its `--abort`. If `HEAD` is
///    then not the restore's to reset (step 3), the restore stops, and
///    reports what the capture kept.
/// 7. The untracked files the capture took are removed, each by its own
///    path, and never one that was not captured: a file that appears after
///    the capture stays. The ones in the snapshot's list are kept. A
///    snapshot without a list, which is one from before the list was
///    pinned, has every untracked file left alone, and a file that was
///    untracked and that the turn had added then goes with the reset,
///    though the captured commit has its content. A nested repository is
///    left where it is.
/// 8. `git reset --hard <tip>`.
/// 9. The snapshot's changes are re-applied with `git stash apply --index`.
///    They were taken at the tip, so they apply as they were, staged and
///    unstaged.
/// 10. The snapshot's refs are deleted.
///
/// An error leaves the snapshot pinned, so the restore can be run again
/// once whatever stopped it is out of the way, and carries what had been
/// kept by then ([`RestoreFailed::set_aside`]). A command that finds the
/// index locked is tried again for a bounded time.
///
/// A restore that got past step 2 and did not finish records where it
/// leaves the branch, beside the snapshot. That is what a later
/// [`SinceSnapshot::Released`] restore compares the branch with, so a
/// restore that could not be done can be tried again for as long as
/// nothing else has moved the branch, and not after.
///
/// `--abort` is refused by git when it would overwrite changes made since
/// the operation stopped, a conflict half resolved for one. For a
/// cherry-pick, revert or merge, which leave `HEAD` on the branch, the
/// reset of step 8 discards those changes anyway and the operation is then
/// forgotten with `--quit`. A rebase or `git am` that cannot be aborted is
/// an error.
///
/// Not restored: untracked files that were there before and were changed or
/// deleted since, which no snapshot holds, and ignored files. Neither is
/// touched.
///
/// [`snapshot_uncommitted_changes`]: super::snapshot_uncommitted_changes
pub fn restore_worktree_to_snapshot(
    worktree: &Path,
    branch: &str,
    session_id: &str,
    since: SinceSnapshot,
) -> Result<RestoreOutcome, RestoreFailed> {
    restore_with(worktree, branch, session_id, since, INDEX_LOCK_WAIT)
}

/// [`restore_worktree_to_snapshot`] with the wait on a locked index passed
/// in.
pub(super) fn restore_with(
    worktree: &Path,
    branch: &str,
    session_id: &str,
    since: SinceSnapshot,
    lock_wait: Duration,
) -> Result<RestoreOutcome, RestoreFailed> {
    let before_anything = |error| RestoreFailed {
        error,
        set_aside: None,
    };
    let Some(pinned) =
        pinned_integration_snapshot(worktree, session_id).map_err(before_anything)?
    else {
        return Ok(RestoreOutcome::NothingPinned);
    };

    if since.released() {
        let last_seen_at = pinned.branch_last_seen_at();
        let branch_at = branch_commit(worktree, branch).map_err(before_anything)?;
        if branch_at.as_deref() != Some(last_seen_at) {
            return Ok(RestoreOutcome::HeadLeftAlone {
                head: head_commit(worktree).map_err(before_anything)?,
                why: HeadLeftAlone::MovedSinceAttempt {
                    last_seen_at: last_seen_at.to_string(),
                },
                tip: pinned.tip,
                aborted: None,
                set_aside: None,
            });
        }
    }

    let mut set_aside = SetAside::default();
    let outcome = restore_pinned(
        worktree,
        branch,
        session_id,
        pinned,
        since,
        lock_wait,
        &mut set_aside,
    );
    if !matches!(outcome, Ok(RestoreOutcome::Restored { .. })) {
        // The restore is still owed, and the caller is about to give the
        // worktree up. Where the branch is now is what a later restore
        // compares with to tell that nothing has landed since. If this
        // cannot be written, that restore compares with an older record or
        // with the tip, and errs towards leaving the branch alone.
        if let Err(error) = record_branch_left_at(worktree, branch, session_id) {
            log::warn!(
                "Session {session_id}: could not record where its unfinished restore left \
                 {branch}: {error}"
            );
        }
    }
    let set_aside = (!set_aside.is_empty()).then_some(set_aside);
    match outcome {
        Ok(RestoreOutcome::Restored {
            tip,
            aborted,
            head_before,
            removed_untracked,
            ..
        }) => Ok(RestoreOutcome::Restored {
            tip,
            aborted,
            head_before,
            removed_untracked,
            set_aside,
        }),
        Ok(RestoreOutcome::HeadLeftAlone {
            tip,
            aborted,
            head,
            why,
            ..
        }) => Ok(RestoreOutcome::HeadLeftAlone {
            tip,
            aborted,
            head,
            why,
            set_aside,
        }),
        Ok(RestoreOutcome::NothingPinned) => Ok(RestoreOutcome::NothingPinned),
        Err(error) => Err(RestoreFailed {
            error,
            set_aside: set_aside.map(Box::new),
        }),
    }
}

/// The restore proper, of a snapshot the caller may put back. What it
/// keeps goes in `set_aside` as it is kept, so that an error has it too;
/// the outcomes it returns leave theirs for the caller to fill in.
fn restore_pinned(
    worktree: &Path,
    branch: &str,
    session_id: &str,
    pinned: PinnedSnapshot,
    since: SinceSnapshot,
    lock_wait: Duration,
    set_aside: &mut SetAside,
) -> Result<RestoreOutcome, GitError> {
    let untracked_before = pinned.untracked.as_deref();
    let tip = pinned.tip.as_str();

    let in_progress = operation_in_progress(worktree)?;
    // Read before the abort, which rewinds a cherry-pick's own commits.
    let head_at_start = head_commit(worktree)?;
    if in_progress.is_none() {
        // Nothing below moves `HEAD` before the reset, so this is the
        // answer, and it comes before anything is touched.
        if let Some(why) = head_left_alone(worktree, branch, tip, &head_at_start)? {
            return Ok(RestoreOutcome::HeadLeftAlone {
                tip: pinned.tip,
                aborted: None,
                head: head_at_start,
                why,
                set_aside: None,
            });
        }
    }

    // What is here now, before the first thing that changes any of it.
    let captured = capture(worktree, untracked_before)?;
    let in_the_way = untracked_in_the_way(
        worktree,
        &captured.nested_repositories,
        tip,
        pinned.changes.as_deref(),
    )?;
    if !in_the_way.is_empty() {
        return Err(GitError::CommandFailed(format!(
            "a repository nested in the worktree is where the restore would write, and no \
             commit can hold one, so nothing was changed: {}. Move it out of the way",
            in_the_way.join(", ")
        )));
    }
    let paths = paths_not_the_snapshots(worktree, &captured, &pinned)?;
    if !paths.is_empty() {
        if since == SinceSnapshot::ReleasedUnattended {
            return Ok(RestoreOutcome::HeadLeftAlone {
                tip: pinned.tip,
                aborted: None,
                head: head_at_start,
                why: HeadLeftAlone::UncommittedWorkSince { paths },
                set_aside: None,
            });
        }
        let message = format!(
            "Staged: what was in the worktree when it was restored for session {session_id}"
        );
        // Where in the commit each path is, for whoever says how to get
        // the work back: read before the commit is kept, so that a failure
        // here still comes before anything is changed.
        let untracked: HashSet<&str> = captured.untracked.iter().map(String::as_str).collect();
        let on_disk = captured.tracked_files(worktree)?;
        let (kept, _) = captured.keep(worktree, session_id, &message)?;
        set_aside.changes = Some(kept);
        set_aside.untracked = paths
            .iter()
            .filter(|path| untracked.contains(path.as_str()))
            .cloned()
            .collect();
        set_aside.deleted = paths
            .iter()
            .filter(|path| !untracked.contains(path.as_str()) && !on_disk.contains(*path))
            .cloned()
            .collect();
        set_aside.paths = paths;
    } else if captured.head != tip {
        // Nothing uncommitted to keep, and the commits `HEAD` is on are
        // about to come off the branch, or go with a rebase's abort.
        set_aside
            .commits
            .push(keep_changes(worktree, session_id, &captured.head)?);
    }

    // From here on the worktree is changed, and what was in it is kept.

    // Before anything is undone: the abort and the reset both take a file
    // off the disk along with its place in the index.
    if let Some(before) = untracked_before {
        untrack_again(worktree, before, lock_wait)?;
    }
    let mut abort_refused = None;
    if let Some(operation) = in_progress {
        if let Err(error) = run_past_index_lock(worktree, &operation.abort_args(), lock_wait) {
            if !operation.keeps_head_on_branch() {
                return Err(GitError::CommandFailed(format!(
                    "cannot abort the {operation} in progress: {error}"
                )));
            }
            abort_refused = Some(error);
        }
    }

    let head = head_commit(worktree)?;
    if let Some(why) = head_left_alone(worktree, branch, tip, &head)? {
        return match (in_progress, abort_refused) {
            (Some(operation), Some(error)) => Err(GitError::CommandFailed(format!(
                "cannot abort the {operation} in progress, and HEAD is not where the \
                 integration left it, so it was not reset: {error}"
            ))),
            _ => Ok(RestoreOutcome::HeadLeftAlone {
                tip: pinned.tip,
                aborted: in_progress,
                head,
                why,
                set_aside: None,
            }),
        };
    }

    // Where the abort put the branch back, which under a rebase is not
    // where `HEAD` was. The reset takes what is past the tip off it.
    if head != tip {
        let mut held = false;
        for kept in set_aside.kept() {
            held = held || is_ancestor(worktree, &head, &kept.commit)?;
        }
        if !held {
            set_aside
                .commits
                .push(keep_changes(worktree, session_id, &head)?);
        }
    }

    // The captured untracked files, and no others: one that has appeared
    // since the capture is in no commit. Before the reset, which may put a
    // tracked file where one of them is.
    let removed_untracked = remove_untracked(worktree, &captured.untracked)?;

    run_past_index_lock(worktree, &["reset", "--hard", tip], lock_wait)?;
    if abort_refused.is_some() {
        // The reset took the stopped pick's own marks with it. What is left
        // is the rest of a sequence, if there was one.
        if let Some(operation) = operation_in_progress(worktree)? {
            run_past_index_lock(worktree, &operation.quit_args(), lock_wait)?;
        }
    }

    if let Some(changes) = &pinned.changes {
        run_past_index_lock(
            worktree,
            &["stash", "apply", "--index", "--quiet", changes],
            lock_wait,
        )
        .map_err(|error| {
            let namespace = integration_snapshot_namespace(session_id).unwrap_or_default();
            GitError::CommandFailed(format!(
                "cannot re-apply the uncommitted changes kept at {namespace}changes: {error}"
            ))
        })?;
    }

    discard_integration_snapshot(worktree, session_id)?;
    // While a rebase runs `HEAD` is on commits of its own making, and the
    // branch is where the abort has just put `HEAD` back.
    let head_before = match in_progress {
        Some(operation) if !operation.keeps_head_on_branch() => head,
        _ => head_at_start,
    };
    Ok(RestoreOutcome::Restored {
        tip: pinned.tip,
        aborted: in_progress,
        head_before,
        removed_untracked,
        set_aside: None,
    })
}

/// Why `head`, where the worktree is, is not the restore's to reset, if it
/// is not.
fn head_left_alone(
    worktree: &Path,
    branch: &str,
    tip: &str,
    head: &str,
) -> Result<Option<HeadLeftAlone>, GitError> {
    let checked_out = checked_out_branch(worktree)?;
    Ok(if checked_out.as_deref() != Some(branch) {
        Some(HeadLeftAlone::NotOnBranch { checked_out })
    } else if !is_ancestor(worktree, tip, head)? {
        Some(HeadLeftAlone::DoesNotDescendFromTip)
    } else {
        None
    })
}

/// The paths at which what is uncommitted in the worktree now is not what
/// the snapshot holds, sorted: the work a reset would discard and the
/// re-apply would not bring back.
///
/// An index entry counts when it differs from `HEAD`, which makes it
/// uncommitted, and from the snapshot's index, which makes it not the
/// snapshot's own; a file likewise, against the snapshot's files. So what
/// the snapshot had staged and is now only unstaged holds nothing to lose,
/// and neither does a file the snapshot had changed that is back as `HEAD`
/// has it. An untracked file counts unless the snapshot has that very
/// file, which is how what it had staged as new looks once unstaged.
/// Unmerged files always count.
fn paths_not_the_snapshots(
    worktree: &Path,
    captured: &Captured,
    pinned: &PinnedSnapshot,
) -> Result<Vec<String>, GitError> {
    // What `git stash create` wrote for the snapshot: the commit's own
    // tree is the files, and its second parent's the index. Without one,
    // both were the tip.
    let (snapshot_files, snapshot_index) = match &pinned.changes {
        Some(changes) => (changes.clone(), format!("{changes}^2")),
        None => (pinned.tip.clone(), pinned.tip.clone()),
    };
    let not_in_both = |tree: &str, snapshot: &str| -> Result<BTreeSet<String>, GitError> {
        let uncommitted = differing_paths(worktree, &captured.head, tree)?;
        let not_the_snapshots = differing_paths(worktree, snapshot, tree)?;
        Ok(uncommitted
            .intersection(&not_the_snapshots)
            .cloned()
            .collect())
    };
    let mut paths = not_in_both(&captured.index_tree, &snapshot_index)?;
    paths.extend(not_in_both(&captured.files_tree, &snapshot_files)?);
    paths.extend(captured.conflicted.iter().cloned());
    paths.extend(captured.untracked_not_as_in(worktree, &snapshot_files)?);
    Ok(paths.into_iter().collect())
}

/// The ones of `untracked` that are at a path the restore writes: a file
/// of the tip, which the reset checks out, or of the snapshot's changes,
/// files or index, which the re-apply does. A file where either has a
/// directory, or inside what either has as a file, counts.
fn untracked_in_the_way(
    worktree: &Path,
    untracked: &[String],
    tip: &str,
    snapshot_changes: Option<&str>,
) -> Result<Vec<String>, GitError> {
    if untracked.is_empty() {
        return Ok(Vec::new());
    }
    let mut trees = vec![tip.to_string()];
    if let Some(changes) = snapshot_changes {
        trees.push(changes.to_string());
        trees.push(format!("{changes}^2"));
    }
    // Named from the top of the worktree, as `git status` names its paths.
    let mut written = HashSet::new();
    for tree in &trees {
        let listed = cli::run(
            worktree,
            &["ls-tree", "-r", "-z", "--name-only", "--full-tree", tree],
        )?;
        written.extend(
            listed
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_string),
        );
    }
    let written_dirs: HashSet<&str> = written.iter().flat_map(|path| parents(path)).collect();
    Ok(untracked
        .iter()
        .filter(|path| {
            // A repository nested in this one is listed as its directory.
            let path = path.trim_end_matches('/');
            written.contains(path)
                || written_dirs.contains(path)
                || parents(path).any(|dir| written.contains(dir))
        })
        .cloned()
        .collect())
}

/// The commit `branch` is at, or `None` when the clone has no such branch.
fn branch_commit(worktree: &Path, branch: &str) -> Result<Option<String>, GitError> {
    let commit = format!("refs/heads/{branch}^{{commit}}");
    let output = cli::run_output(worktree, &["rev-parse", "--verify", "--quiet", &commit])?;
    match output.code {
        Some(0) => Ok(Some(output.stdout.trim().to_string())),
        Some(1) => Ok(None),
        _ => Err(GitError::CommandFailed(output.stderr)),
    }
}

pub(super) fn head_commit(worktree: &Path) -> Result<String, GitError> {
    let head = cli::run(worktree, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    Ok(head.trim().to_string())
}

/// The branch `worktree` has checked out, or `None` on a detached `HEAD`.
pub(super) fn checked_out_branch(worktree: &Path) -> Result<Option<String>, GitError> {
    let output = cli::run_output(worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    match output.code {
        Some(0) => Ok(Some(output.stdout.trim().to_string())),
        Some(1) => Ok(None),
        _ => Err(GitError::CommandFailed(output.stderr)),
    }
}

/// Take out of the index the files of `before`, untracked when the
/// snapshot was taken, that have been added to it since, by a `git add
/// -A` for one, committed or not. The files stay where they are, and with
/// no place in the index they are untracked files to the reset, which
/// leaves those alone, where it deletes a file it sees as added since the
/// tip.
fn untrack_again(worktree: &Path, before: &[String], lock_wait: Duration) -> Result<(), GitError> {
    if before.is_empty() {
        return Ok(());
    }
    let untracked: HashSet<String> = list_uncommitted_paths(worktree)?
        .untracked
        .into_iter()
        .collect();
    let tracked_since: Vec<&str> = before
        .iter()
        .filter(|path| !untracked.contains(*path))
        .map(String::as_str)
        .collect();
    // In batches, to stay inside what one command line can carry.
    for paths in tracked_since.chunks(UNTRACK_BATCH) {
        // Forced past git's refusal to drop staged content it has nowhere
        // else; the file on disk is that content. A path the turn deleted
        // matches nothing, which is fine.
        let mut args = vec![
            "--literal-pathspecs",
            "rm",
            "--cached",
            "-r",
            "-f",
            "-q",
            "--ignore-unmatch",
            "--",
        ];
        args.extend(paths);
        run_past_index_lock(worktree, &args, lock_wait)?;
    }
    Ok(())
}

const UNTRACK_BATCH: usize = 200;

/// Remove `captured`, untracked files of `worktree` that a capture has
/// taken, and the directories that leaves empty. Returns what was removed,
/// which is all of them: one that is gone already counts.
fn remove_untracked(worktree: &Path, captured: &[String]) -> Result<Vec<String>, GitError> {
    if captured.is_empty() {
        return Ok(Vec::new());
    }
    // `git status` names paths from the top of the worktree, wherever in
    // it `worktree` points.
    let top = cli::run(worktree, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(top.trim());
    for path in captured {
        remove_untracked_file(&top, path).map_err(|e| {
            GitError::CommandFailed(format!("cannot remove the untracked {path}: {e}"))
        })?;
    }
    Ok(captured.to_vec())
}

fn remove_untracked_file(top: &Path, path: &str) -> std::io::Result<()> {
    let target = top.join(path);
    match std::fs::remove_file(&target) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    // Git does not list empty directories, so one left behind would not
    // show, but it was not there before either. `remove_dir` only removes
    // an empty one, which ends the walk at the first that still has
    // something in it.
    let mut dir = target.parent();
    while let Some(parent) = dir {
        if parent == top || !parent.starts_with(top) || std::fs::remove_dir(parent).is_err() {
            break;
        }
        dir = parent.parent();
    }
    Ok(())
}

/// Run a git command that takes the index lock, trying again for up to
/// `wait` while another git process holds it.
fn run_past_index_lock(worktree: &Path, args: &[&str], wait: Duration) -> Result<String, GitError> {
    let deadline = Instant::now() + wait;
    loop {
        match cli::run(worktree, args) {
            Err(error) if is_index_locked(&error) && Instant::now() < deadline => {
                std::thread::sleep(INDEX_LOCK_POLL);
            }
            result => return result,
        }
    }
}

/// Git's "Unable to create '<git dir>/index.lock': File exists.", in the
/// `LC_ALL=C` wording `cli` pins.
fn is_index_locked(error: &GitError) -> bool {
    matches!(error, GitError::CommandFailed(message) if message.contains("index.lock"))
}
