//! A worktree's uncommitted changes: listing them, and recording them
//! before an integration turn so that [`restore_worktree_to_snapshot`] can
//! put them back.
//!
//! [`restore_worktree_to_snapshot`]: super::restore_worktree_to_snapshot

use std::collections::HashSet;
use std::path::Path;

use super::super::cli::{self, GitError};
use super::super::status_parse::is_conflicted_status;
use super::super::worktree::is_plain_id_segment;

/// The refs a session's snapshot is pinned under, both inside
/// `refs/staged/integration/<session-id>/`:
///
/// - `tip`: the commit `HEAD` was at. Always written, and the one that says
///   a snapshot is pinned.
/// - `changes`: the commit holding the uncommitted changes to tracked
///   files, when there were any.
///
/// They are refs of the clone, shared by its worktrees, and outside
/// `refs/heads` and `refs/stash`: the stash list belongs to every worktree
/// of the clone and is never used.
struct SnapshotRefs {
    tip: String,
    changes: String,
}

impl SnapshotRefs {
    fn of(session_id: &str) -> Result<Self, GitError> {
        let namespace = integration_snapshot_namespace(session_id)?;
        Ok(Self {
            tip: format!("{namespace}tip"),
            changes: format!("{namespace}changes"),
        })
    }
}

/// `refs/staged/integration/<session-id>/`, which holds the refs of the
/// session's snapshot and nothing else.
pub fn integration_snapshot_namespace(session_id: &str) -> Result<String, GitError> {
    if !is_plain_id_segment(session_id) {
        return Err(GitError::CommandFailed(format!(
            "session id cannot name a ref: {session_id:?}"
        )));
    }
    Ok(format!("refs/staged/integration/{session_id}/"))
}

/// The paths of a worktree's uncommitted changes, each list sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UncommittedPaths {
    /// Tracked files with staged or unstaged changes, files newly added to
    /// the index among them. A rename is both of its paths.
    pub tracked: Vec<String>,
    /// The ones of `tracked` whose change is in the index, wholly or in
    /// part. `git cherry-pick` refuses to start while there are any,
    /// whatever files they are.
    pub staged: Vec<String>,
    /// Files git does not track and is not told to ignore.
    pub untracked: Vec<String>,
    /// Files left unmerged by a conflict.
    pub conflicted: Vec<String>,
}

impl UncommittedPaths {
    pub fn is_empty(&self) -> bool {
        self.tracked.is_empty() && self.untracked.is_empty() && self.conflicted.is_empty()
    }

    /// Every path, sorted.
    pub fn all(&self) -> Vec<String> {
        let mut all: Vec<String> = [&self.tracked, &self.untracked, &self.conflicted]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        all.sort();
        all.dedup();
        all
    }

    /// The uncommitted paths that changes to `changed` would collide with,
    /// sorted: the same path, or one inside the other, as a file is where
    /// the other side has a directory.
    ///
    /// Untracked files count. Git refuses to apply a commit that would
    /// write over one.
    pub fn overlapping(&self, changed: &[String]) -> Vec<String> {
        let changed_paths: HashSet<&str> = changed.iter().map(String::as_str).collect();
        let changed_dirs: HashSet<&str> = changed.iter().flat_map(|path| parents(path)).collect();
        self.all()
            .into_iter()
            .filter(|path| {
                changed_paths.contains(path.as_str())
                    || changed_dirs.contains(path.as_str())
                    || parents(path).any(|dir| changed_paths.contains(dir))
            })
            .collect()
    }
}

/// The directories `path` is inside, nearest first.
fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/').map(|(at, _)| &path[..at])
}

/// List the paths of `worktree`'s uncommitted changes. Changes nothing
/// beyond what `git status` does, which refreshes the index.
pub fn list_uncommitted_paths(worktree: &Path) -> Result<UncommittedPaths, GitError> {
    let output = cli::run(
        worktree,
        &[
            "status",
            "--porcelain=1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ],
    )?;
    Ok(parse_uncommitted_paths(&output))
}

fn parse_uncommitted_paths(status: &str) -> UncommittedPaths {
    let mut paths = UncommittedPaths::default();
    let mut records = status.split('\0').filter(|record| !record.is_empty());
    while let Some(record) = records.next() {
        let mut codes = record.chars();
        let x = codes.next().unwrap_or(' ');
        let y = codes.next().unwrap_or(' ');
        let Some(path) = record.get(3..).filter(|path| !path.is_empty()) else {
            continue;
        };
        let path = path.to_string();
        if x == '?' && y == '?' {
            paths.untracked.push(path);
        } else if x == '!' && y == '!' {
            // Ignored: only listed on request, and no change either way.
        } else if is_conflicted_status(x, y) {
            paths.conflicted.push(path);
        } else {
            // Renames are asked not to be paired up. Should one be all the
            // same, its other path is the next record.
            let staged = x != ' ';
            if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
                if let Some(original) = records.next() {
                    if staged {
                        paths.staged.push(original.to_string());
                    }
                    paths.tracked.push(original.to_string());
                }
            }
            if staged {
                paths.staged.push(path.clone());
            }
            paths.tracked.push(path);
        }
    }
    for list in [
        &mut paths.tracked,
        &mut paths.staged,
        &mut paths.untracked,
        &mut paths.conflicted,
    ] {
        list.sort();
        list.dedup();
    }
    paths
}

/// What [`snapshot_uncommitted_changes`] found in a worktree and recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSnapshot {
    /// The commit `HEAD` was at.
    pub tip: String,
    /// The tracked files that had staged or unstaged changes. Their
    /// content, and the index's, is in the pinned snapshot.
    pub tracked_paths: Vec<String>,
    /// The untracked files that were there. They are not in the snapshot
    /// and stay where they are. The list is what tells them from files
    /// that appear later, and it is only held here, in memory.
    pub untracked_paths: Vec<String>,
}

impl WorktreeSnapshot {
    /// Every path that had an uncommitted change, sorted.
    pub fn uncommitted_paths(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .tracked_paths
            .iter()
            .chain(&self.untracked_paths)
            .cloned()
            .collect();
        all.sort();
        all.dedup();
        all
    }
}

/// Record `worktree`'s uncommitted state under the session's refs before
/// something else is let loose in it. The worktree is left exactly as it
/// is.
///
/// Two refs are pinned inside [`integration_snapshot_namespace`]: `tip`, at
/// `HEAD`, and, when tracked files have staged or unstaged changes,
/// `changes`, at a commit holding them. That commit is what `git stash
/// create` writes, which touches neither the files nor the stash list.
///
/// The `tip` ref is there whether or not the worktree was clean. It stands
/// for a worktree that [`restore_worktree_to_snapshot`] has yet to put
/// back, or that [`discard_integration_snapshot`] has yet to let go of, and
/// it is where a restore reads the tip from. Both refs survive a crash,
/// which the returned lists do not.
///
/// Refused, with nothing pinned, when the session already has a snapshot
/// (the worktree is owed a restore first), and when the worktree has
/// unmerged files, which no snapshot can hold.
///
/// [`restore_worktree_to_snapshot`]: super::restore_worktree_to_snapshot
pub fn snapshot_uncommitted_changes(
    worktree: &Path,
    session_id: &str,
) -> Result<WorktreeSnapshot, GitError> {
    let refs = SnapshotRefs::of(session_id)?;
    if pinned_integration_snapshot(worktree, session_id)?.is_some() {
        return Err(GitError::CommandFailed(format!(
            "a snapshot of an earlier integration is still pinned at {}",
            refs.tip
        )));
    }
    let tip = cli::run(worktree, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let tip = tip.trim().to_string();
    let paths = list_uncommitted_paths(worktree)?;
    if !paths.conflicted.is_empty() {
        return Err(GitError::CommandFailed(format!(
            "the worktree has unmerged files: {}",
            paths.conflicted.join(", ")
        )));
    }

    let changes = if paths.tracked.is_empty() {
        None
    } else {
        let message =
            format!("Staged: uncommitted changes before integrating session {session_id}");
        let stash = cli::run(worktree, &["stash", "create", &message])?;
        // Nothing when git sees nothing to stash, as for changes that are
        // all inside a submodule, which a reset leaves alone as well.
        Some(stash.trim().to_string()).filter(|stash| !stash.is_empty())
    };
    // The changes first and the tip last: without a tip nothing is pinned,
    // so a write that got only half way leaves nothing a restore would act
    // on. For the same reason a `changes` ref found here is a leftover.
    match &changes {
        Some(changes) => cli::run(worktree, &["update-ref", &refs.changes, changes])?,
        None => cli::run(worktree, &["update-ref", "-d", &refs.changes])?,
    };
    // The all-zero old value makes this a create: it fails if the ref has
    // appeared since the check above.
    let no_ref = "0".repeat(tip.len());
    cli::run(worktree, &["update-ref", &refs.tip, &tip, &no_ref])?;

    Ok(WorktreeSnapshot {
        tip,
        tracked_paths: paths.tracked,
        untracked_paths: paths.untracked,
    })
}

/// A session's snapshot as its refs hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedSnapshot {
    /// The commit `HEAD` was at when the snapshot was taken.
    pub tip: String,
    /// The commit holding the uncommitted changes to tracked files, or
    /// `None` when there were none.
    pub changes: Option<String>,
}

/// The snapshot the session has pinned, or `None` when it has none: none
/// was taken, a restore completed, or it was discarded. `repo` is the clone
/// or any worktree of it.
pub fn pinned_integration_snapshot(
    repo: &Path,
    session_id: &str,
) -> Result<Option<PinnedSnapshot>, GitError> {
    let refs = SnapshotRefs::of(session_id)?;
    let Some(tip) = resolve_commit(repo, &refs.tip)? else {
        return Ok(None);
    };
    let changes = resolve_commit(repo, &refs.changes)?;
    if let Some(changes) = &changes {
        // What `git stash create` writes has the commit it was made on as
        // its first parent.
        let made_on = resolve_commit(repo, &format!("{changes}^1"))?;
        if made_on.as_deref() != Some(tip.as_str()) {
            return Err(GitError::CommandFailed(format!(
                "the changes pinned at {} were not taken at the tip pinned at {}",
                refs.changes, refs.tip
            )));
        }
    }
    Ok(Some(PinnedSnapshot { tip, changes }))
}

/// Delete the session's snapshot refs: after an integration that landed,
/// whose worktree needs nothing put back, and when the session goes. Refs
/// that are not there are fine. `repo` is the clone or any worktree of it.
pub fn discard_integration_snapshot(repo: &Path, session_id: &str) -> Result<(), GitError> {
    let refs = SnapshotRefs::of(session_id)?;
    // The tip first: once it is gone the snapshot is, whatever becomes of
    // the other.
    cli::run(repo, &["update-ref", "-d", &refs.tip])?;
    cli::run(repo, &["update-ref", "-d", &refs.changes])?;
    Ok(())
}

/// The commit `revision` names, or `None` when it names nothing.
fn resolve_commit(repo: &Path, revision: &str) -> Result<Option<String>, GitError> {
    let commit = format!("{revision}^{{commit}}");
    let output = cli::run_output(repo, &["rev-parse", "--verify", "--quiet", &commit])?;
    match output.code {
        Some(0) => Ok(Some(output.stdout.trim().to_string())),
        Some(1) => Ok(None),
        _ => Err(GitError::CommandFailed(output.stderr)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    #[test]
    fn sorts_status_records_into_tracked_untracked_and_conflicted() {
        let paths = parse_uncommitted_paths(concat!(
            " M unstaged.txt\0",
            "M  staged.txt\0",
            "MM both.txt\0",
            "A  added.txt\0",
            " D deleted.txt\0",
            "?? new/file.txt\0",
            "UU conflicted.txt\0",
            "!! ignored.log\0",
        ));

        assert_eq!(
            paths.tracked,
            strings(&[
                "added.txt",
                "both.txt",
                "deleted.txt",
                "staged.txt",
                "unstaged.txt"
            ])
        );
        assert_eq!(
            paths.staged,
            strings(&["added.txt", "both.txt", "staged.txt"])
        );
        assert_eq!(paths.untracked, strings(&["new/file.txt"]));
        assert_eq!(paths.conflicted, strings(&["conflicted.txt"]));
    }

    /// `--no-renames` keeps git from pairing them, but a record that names
    /// two paths all the same must not shift the ones after it.
    #[test]
    fn takes_both_paths_of_a_rename_record() {
        let paths = parse_uncommitted_paths("R  new name.txt\0old name.txt\0 M after.txt\0");

        assert_eq!(
            paths.tracked,
            strings(&["after.txt", "new name.txt", "old name.txt"])
        );
        assert_eq!(paths.staged, strings(&["new name.txt", "old name.txt"]));
        assert!(paths.untracked.is_empty());
    }

    #[test]
    fn overlap_is_the_same_path_or_one_inside_the_other() {
        let uncommitted = UncommittedPaths {
            tracked: strings(&["src/a.rs", "docs", "README.md"]),
            untracked: strings(&["notes.txt", "gen/out/x.bin", "src/b.rs"]),
            ..Default::default()
        };

        assert_eq!(
            uncommitted.overlapping(&strings(&[
                "src/a.rs",      // the same tracked file
                "notes.txt",     // the same untracked file
                "docs/guide.md", // inside what is a file here
                "gen",           // a file where a directory is here
                "src/c.rs",      // a sibling: no overlap
                "READ",          // a prefix of a name, not of a path
            ])),
            strings(&["docs", "gen/out/x.bin", "notes.txt", "src/a.rs"])
        );
        assert!(uncommitted.overlapping(&[]).is_empty());
        assert!(UncommittedPaths::default()
            .overlapping(&strings(&["src/a.rs"]))
            .is_empty());
    }
}
