//! Putting a worktree back to where an integration turn found it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::super::cli::{self, GitError};
use super::super::refs::is_ancestor;
use super::operation::{operation_in_progress, GitOperation};
use super::snapshot::{
    discard_integration_snapshot, integration_snapshot_namespace, keep_changes,
    list_uncommitted_paths, parents, pinned_integration_snapshot, record_branch_left_at,
    KeptChanges, PinnedSnapshot,
};

/// How long a restore keeps trying a git command that found the index
/// locked. An agent is killed as one process, so a git or test command it
/// started can hold `index.lock` for a moment after it.
const INDEX_LOCK_WAIT: Duration = Duration::from_secs(10);
const INDEX_LOCK_POLL: Duration = Duration::from_millis(100);

/// What the caller of a restore knows about the worktree since the
/// snapshot was taken. A restore resets the branch, so it has to know that
/// what it would take off the branch is the attempt's and nobody else's.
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
    ///
    /// The same goes for what is uncommitted there now. It may be the
    /// attempt's leftovers, another session's unfinished work, or the
    /// user's, and nothing tells them apart. So the tracked changes are
    /// set aside in a commit of their own before the reset
    /// ([`RestoreOutcome::Restored::set_aside`]), which the caller has to
    /// tell someone about, and no untracked file is removed.
    Released,
    /// [`Self::Released`], from a caller that has nowhere to say what was
    /// set aside: a pass at launch, with no user asking for it. Where
    /// there is something to set aside it resets nothing
    /// ([`HeadLeftAlone::UncommittedWorkSince`]) and leaves the restore to
    /// a caller that can say.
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
        /// the commits up to it are no longer on the branch; they stay
        /// reachable from the worktree's reflog.
        head_before: String,
        /// The untracked files that had appeared since the snapshot and
        /// were removed, sorted. Always empty for a restore that did not
        /// hold the worktree, which removes none.
        removed_untracked: Vec<String>,
        /// For a [`SinceSnapshot::Released`] restore: the uncommitted
        /// changes to tracked files that were in the worktree and were not
        /// the snapshot's. They are no longer there.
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
    },
}

/// Uncommitted changes a restore took out of the worktree before it reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetAside {
    /// The commit that holds them, which is the only place they are, and
    /// the ref that keeps it. It was made on the commit the branch was at,
    /// not on the tip, and holds the worktree's whole uncommitted state:
    /// the snapshot's own changes too, where they were still there.
    pub kept: KeptChanges,
    /// The tracked files that had uncommitted changes, sorted.
    pub paths: Vec<String>,
}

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
    /// has uncommitted changes to these tracked files that are not the
    /// snapshot's, and a reset would have to set them aside.
    UncommittedWorkSince { paths: Vec<String> },
}

/// Put `worktree` back to how [`snapshot_uncommitted_changes`] found it:
/// `branch` checked out at the snapshot's tip, with the uncommitted changes
/// the snapshot holds. For an integration turn that was stopped, failed,
/// was paused, or left something that did not pass validation.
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
/// 3. An operation in progress is ended with its `--abort`.
/// 4. If the worktree has `branch` checked out and `HEAD` descends from
///    the tip, `git reset --hard <tip>`. If not, `HEAD` is someone else's
///    doing and the restore stops here ([`RestoreOutcome::HeadLeftAlone`]).
///
///    A restore that did not hold the worktree first looks at what is
///    uncommitted there now, which the reset is about to discard and which
///    may be anyone's. Changes to tracked files that are not the
///    snapshot's are set aside: committed as `git stash create` commits
///    them, kept under a ref ([`keep_changes`]) and returned. Unmerged
///    files, which no commit can hold, are an error, and so is an
///    untracked file where the reset or step 6 would write one: it would
///    be overwritten, or stop the re-apply half way.
/// 5. For a restore that held the worktree, the untracked files that are
///    not in the snapshot's list are removed, each by its own path: the
///    turn made them. The ones in the list are kept: one the turn added to
///    the index, or committed, is taken out of the index before step 3 so
///    that it stays on disk, untracked as it was. A snapshot without a
///    list, which is one from before the list was pinned, leaves untracked
///    files alone, and a file that was untracked and that the turn had
///    added then goes with the reset, though git still has its content.
///
///    A restore that did not hold the worktree removes no untracked file.
///    One that appeared since may be the turn's, and may as well be the
///    work of whoever was in the worktree after it, and no commit holds
///    it.
/// 6. The snapshot's changes are re-applied with `git stash apply --index`.
///    They were taken at the tip, so they apply as they were, staged and
///    unstaged.
/// 7. The snapshot's refs are deleted.
///
/// An error leaves the snapshot pinned, so the restore can be run again
/// once whatever stopped it is out of the way. A command that finds the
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
/// reset of step 4 discards those changes anyway and the operation is then
/// forgotten with `--quit`. A rebase or `git am` that cannot be aborted is
/// an error.
///
/// Not restored: untracked files that were there before and were changed or
/// deleted since, which no snapshot holds, and ignored files.
///
/// [`snapshot_uncommitted_changes`]: super::snapshot_uncommitted_changes
pub fn restore_worktree_to_snapshot(
    worktree: &Path,
    branch: &str,
    session_id: &str,
    since: SinceSnapshot,
) -> Result<RestoreOutcome, GitError> {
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
) -> Result<RestoreOutcome, GitError> {
    let Some(pinned) = pinned_integration_snapshot(worktree, session_id)? else {
        return Ok(RestoreOutcome::NothingPinned);
    };

    if since.released() {
        let last_seen_at = pinned.branch_last_seen_at();
        if branch_commit(worktree, branch)?.as_deref() != Some(last_seen_at) {
            return Ok(RestoreOutcome::HeadLeftAlone {
                head: head_commit(worktree)?,
                why: HeadLeftAlone::MovedSinceAttempt {
                    last_seen_at: last_seen_at.to_string(),
                },
                tip: pinned.tip,
                aborted: None,
            });
        }
    }

    let outcome = restore_pinned(worktree, branch, session_id, pinned, since, lock_wait);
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
    outcome
}

/// The restore proper, of a snapshot the caller may put back.
fn restore_pinned(
    worktree: &Path,
    branch: &str,
    session_id: &str,
    pinned: PinnedSnapshot,
    since: SinceSnapshot,
    lock_wait: Duration,
) -> Result<RestoreOutcome, GitError> {
    let untracked_before = pinned.untracked.as_deref();
    let tip = pinned.tip;

    // Read before the abort, which rewinds a cherry-pick's own commits.
    let head_at_start = head_commit(worktree)?;
    // And before anything is undone: the abort and the reset both take a
    // file off the disk along with its place in the index.
    if let Some(before) = untracked_before {
        untrack_again(worktree, before, lock_wait)?;
    }
    let in_progress = operation_in_progress(worktree)?;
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
    let checked_out = checked_out_branch(worktree)?;
    let left_alone = if checked_out.as_deref() != Some(branch) {
        Some(HeadLeftAlone::NotOnBranch { checked_out })
    } else if !is_ancestor(worktree, &tip, &head)? {
        Some(HeadLeftAlone::DoesNotDescendFromTip)
    } else {
        None
    };
    if let Some(why) = left_alone {
        return match (in_progress, abort_refused) {
            (Some(operation), Some(error)) => Err(GitError::CommandFailed(format!(
                "cannot abort the {operation} in progress, and HEAD is not where the \
                 integration left it, so it was not reset: {error}"
            ))),
            _ => Ok(RestoreOutcome::HeadLeftAlone {
                tip,
                aborted: in_progress,
                head,
                why,
            }),
        };
    }

    // What is uncommitted here now goes with the reset. A restore that held
    // the worktree knows it is the turn's. One that did not sets it aside.
    let mut set_aside = None;
    if since.released() {
        let present = present_changes(
            worktree,
            session_id,
            &tip,
            pinned.changes.as_deref(),
            &head,
            lock_wait,
        )?;
        if let Some(present) = present {
            if since == SinceSnapshot::ReleasedUnattended {
                return Ok(RestoreOutcome::HeadLeftAlone {
                    tip,
                    aborted: in_progress,
                    head,
                    why: HeadLeftAlone::UncommittedWorkSince {
                        paths: present.paths,
                    },
                });
            }
            set_aside = Some(SetAside {
                kept: keep_changes(worktree, session_id, &present.commit)?,
                paths: present.paths,
            });
        }
    }

    run_past_index_lock(worktree, &["reset", "--hard", &tip], lock_wait)?;
    if abort_refused.is_some() {
        // The reset took the stopped pick's own marks with it. What is left
        // is the rest of a sequence, if there was one.
        if let Some(operation) = operation_in_progress(worktree)? {
            run_past_index_lock(worktree, &operation.quit_args(), lock_wait)?;
        }
    }

    // Before the snapshot goes back on: a file it adds to the index may
    // have been left behind as an untracked one, which would be in its way.
    // Only the turn's are removed, and only a restore that held the
    // worktree knows which those are; the other has checked that none is
    // in the way.
    let removed_untracked = match untracked_before {
        Some(before) if !since.released() => remove_untracked_not_in(worktree, before)?,
        _ => Vec::new(),
    };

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
        tip,
        aborted: in_progress,
        head_before,
        removed_untracked,
        set_aside,
    })
}

/// Uncommitted changes to tracked files that a reset is about to discard.
struct PresentChanges {
    /// The commit `git stash create` made of them. Nothing names it yet.
    commit: String,
    /// The files, sorted.
    paths: Vec<String>,
}

/// What a restore that did not hold `worktree` has to set aside before it
/// resets: the uncommitted changes to tracked files there now, unless they
/// are the very ones the snapshot holds, which the restore puts back. Reads
/// only, and writes the commit's objects.
///
/// An error where the reset cannot be made safe:
///
/// - unmerged files, which `git stash create` cannot commit;
/// - an untracked file at a path the reset or the re-apply writes. A reset
///   writes over such a file without a word, and `git stash apply` stops
///   at one. It is not removed to make way, as a restore that held the
///   worktree would: nothing says it is the turn's.
fn present_changes(
    worktree: &Path,
    session_id: &str,
    tip: &str,
    snapshot_changes: Option<&str>,
    head: &str,
    lock_wait: Duration,
) -> Result<Option<PresentChanges>, GitError> {
    let now = list_uncommitted_paths(worktree)?;
    if !now.conflicted.is_empty() {
        return Err(GitError::CommandFailed(format!(
            "the worktree has unmerged files that cannot be set aside before it is reset: {}. \
             Resolve them, or abort what left them",
            now.conflicted.join(", ")
        )));
    }
    let in_the_way = untracked_in_the_way(worktree, &now.untracked, tip, snapshot_changes)?;
    if !in_the_way.is_empty() {
        return Err(GitError::CommandFailed(format!(
            "untracked files are where the restore would write, and were left as they are: \
             {}. Move them out of the way",
            in_the_way.join(", ")
        )));
    }
    if now.tracked.is_empty() {
        return Ok(None);
    }
    let message = format!(
        "Staged: uncommitted changes set aside before restoring the worktree for session \
         {session_id}"
    );
    // It refreshes the index, so it waits for the lock like the reset.
    let commit = run_past_index_lock(worktree, &["stash", "create", &message], lock_wait)?;
    let commit = commit.trim().to_string();
    if commit.is_empty() {
        // Nothing git can stash, as for changes inside a submodule, which
        // the reset leaves alone as well.
        return Ok(None);
    }
    if let Some(snapshot_changes) = snapshot_changes {
        if head == tip && same_changes(worktree, &commit, snapshot_changes)? {
            return Ok(None);
        }
    }
    Ok(Some(PresentChanges {
        commit,
        paths: now.tracked,
    }))
}

/// Whether two commits written by `git stash create` on the same `HEAD`
/// hold the same files and the same index.
fn same_changes(worktree: &Path, a: &str, b: &str) -> Result<bool, GitError> {
    // The commit's own tree is the files, and its second parent's the index.
    let trees_of = |commit: &str| {
        cli::run(
            worktree,
            &[
                "rev-parse",
                &format!("{commit}^{{tree}}"),
                &format!("{commit}^2^{{tree}}"),
            ],
        )
    };
    Ok(trees_of(a)? == trees_of(b)?)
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

/// Remove the untracked files of `worktree` that are not in `before`, and
/// the directories that leaves empty. Returns what was removed, sorted.
fn remove_untracked_not_in(worktree: &Path, before: &[String]) -> Result<Vec<String>, GitError> {
    let before: HashSet<&str> = before.iter().map(String::as_str).collect();
    let appeared: Vec<String> = list_uncommitted_paths(worktree)?
        .untracked
        .into_iter()
        .filter(|path| !before.contains(path.as_str()))
        .collect();
    if appeared.is_empty() {
        return Ok(appeared);
    }
    // `git status` names paths from the top of the worktree, wherever in
    // it `worktree` points.
    let top = cli::run(worktree, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(top.trim());
    for path in &appeared {
        remove_untracked(&top, path).map_err(|e| {
            GitError::CommandFailed(format!("cannot remove the untracked {path}: {e}"))
        })?;
    }
    Ok(appeared)
}

fn remove_untracked(top: &Path, path: &str) -> std::io::Result<()> {
    let target = top.join(path);
    // A trailing slash is how git lists a repository nested in this one:
    // as the one directory, whatever is in it.
    let removed = if path.ends_with('/') {
        std::fs::remove_dir_all(&target)
    } else {
        std::fs::remove_file(&target)
    };
    match removed {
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
