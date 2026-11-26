//! The helpers on a clone with two linked worktrees, as Staged has them:
//! the branch's own (the main worktree) and a session's detached side
//! worktree. What [`restore_worktree_to_snapshot`] does is in
//! `restore_tests`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;
use crate::git::{
    create_detached_worktree, fast_forward_to_ref, get_head_sha, is_ancestor,
    remove_worktree_keeping_branch, strip_git_env,
};
use crate::test_utils::{run_git_in, TempDir, TempGitRepo};

pub(crate) const SESSION: &str = "5b6270eb-c40a-412a-a5c5-d13c1e2f2ab6";
pub(crate) const BRANCH: &str = "feature";

/// A clone, the branch's worktree with [`BRANCH`] checked out, and a side
/// worktree detached at the commit the branch was at when it was made.
pub(crate) struct Fixture {
    pub(crate) clone: TempGitRepo,
    root: TempDir,
    /// The branch's worktree.
    pub(crate) main: PathBuf,
    /// The session's worktree.
    pub(crate) side: PathBuf,
    /// The commit the side worktree was created at.
    pub(crate) base: String,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let clone = TempGitRepo::new();
        clone.write_file("shared.txt", "one\ntwo\nthree\n");
        clone.write_file("keep.txt", "keep\n");
        clone.write_file("other.txt", "other\n");
        clone.write_file("gone.txt", "gone\n");
        std::fs::create_dir_all(clone.path().join("dir")).unwrap();
        clone.write_file("dir/nested.txt", "nested\n");
        clone.write_file("dir/sibling.txt", "sibling\n");
        let base = clone.commit("base");

        let root = TempDir::new("independent");
        let main = root.path().join("main");
        clone.run_git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            BRANCH,
            main.to_str().unwrap(),
            &base,
        ]);
        let side = root.path().join("independent").join(SESSION);
        create_detached_worktree(clone.path(), &base, &side).unwrap();

        Self {
            clone,
            root,
            main,
            side,
            base,
        }
    }

    /// Where the fixture's worktrees are, for a test that adds one.
    pub(crate) fn root(&self) -> &Path {
        self.root.path()
    }

    /// Commit `content` to `file` in `worktree`. Returns the commit.
    pub(crate) fn commit_file(
        &self,
        worktree: &Path,
        file: &str,
        content: &str,
        subject: &str,
    ) -> String {
        write(worktree, file, content);
        run_git_in(worktree, &["add", "--", file]);
        run_git_in(worktree, &["commit", "-q", "-m", subject]);
        get_head_sha(worktree).unwrap()
    }

    /// The session's two commits in the side worktree: a new file, then a
    /// change to the middle line of `shared.txt`. Returns them, oldest
    /// first.
    pub(crate) fn implement(&self) -> (String, String) {
        let first = self.commit_file(&self.side, "feature.txt", "feature\n", "feat: add feature");
        let second = self.commit_file(
            &self.side,
            "shared.txt",
            "one\ntwo from the session\nthree\n",
            "fix: change shared",
        );
        (first, second)
    }

    /// A commit on the branch since the base that the session's change to
    /// `shared.txt` conflicts with. Returns it: the tip.
    pub(crate) fn land_a_conflicting_commit(&self) -> String {
        self.commit_file(
            &self.main,
            "shared.txt",
            "one\ntwo from the branch\nthree\n",
            "fix: landed meanwhile",
        )
    }
}

pub(crate) fn write(worktree: &Path, file: &str, content: &str) {
    let path = worktree.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

pub(crate) fn read(worktree: &Path, file: &str) -> String {
    std::fs::read_to_string(worktree.join(file)).unwrap()
}

/// Git as the agent runs it, which may fail: a cherry-pick that stops on a
/// conflict, say. `Err` is stderr.
pub(crate) fn try_git(worktree: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.hooksPath=/dev/null", "-C"])
        .arg(worktree)
        .args(args);
    strip_git_env(&mut command);
    let output = command.output().unwrap();
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).unwrap())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// Everything about a worktree that a restore has to bring back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    head: String,
    checked_out: String,
    status: String,
    index: String,
    files: BTreeMap<String, String>,
    operation: Option<GitOperation>,
}

impl State {
    pub(crate) fn of(worktree: &Path) -> Self {
        let mut files = BTreeMap::new();
        read_files(worktree, worktree, &mut files);
        Self {
            head: get_head_sha(worktree).unwrap(),
            checked_out: run_git_in(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
            status: run_git_in(
                worktree,
                &["status", "--porcelain=1", "--untracked-files=all"],
            ),
            index: run_git_in(worktree, &["ls-files", "--stage"]),
            files,
            operation: operation_in_progress(worktree).unwrap(),
        }
    }
}

fn read_files(top: &Path, dir: &Path, files: &mut BTreeMap<String, String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|name| name == ".git") {
            continue;
        }
        let name = path.strip_prefix(top).unwrap().display().to_string();
        if path.is_dir() {
            // Listed as well, so an empty directory left behind shows.
            files.insert(format!("{name}/"), String::new());
            read_files(top, &path, files);
        } else {
            files.insert(name, std::fs::read_to_string(&path).unwrap());
        }
    }
}

fn subjects(commits: &[RangeCommit]) -> Vec<&str> {
    commits.iter().map(|c| c.subject.as_str()).collect()
}

fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| path.to_string()).collect()
}

#[test]
fn lists_the_directories_named_by_a_session_id_and_nothing_else() {
    let root = TempDir::new("independent-list");
    let folder = root.path().join("independent");
    // Not there yet: a project that never had a side worktree.
    assert_eq!(list_independent_worktrees_in(&folder).unwrap(), []);

    std::fs::create_dir_all(folder.join("session-b")).unwrap();
    std::fs::create_dir_all(folder.join(SESSION)).unwrap();
    std::fs::create_dir_all(folder.join("not a session")).unwrap();
    std::fs::write(folder.join("stray-file"), "").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(folder.join("session-b"), folder.join("linked")).unwrap();

    assert_eq!(
        list_independent_worktrees_in(&folder).unwrap(),
        [
            IndependentWorktreeDir {
                session_id: SESSION.to_string(),
                path: folder.join(SESSION),
            },
            IndependentWorktreeDir {
                session_id: "session-b".to_string(),
                path: folder.join("session-b"),
            },
        ]
    );
}

/// The listing reads the folder, so it finds a side worktree git knows and
/// one whose clone has forgotten it alike.
#[test]
fn lists_a_side_worktree_whether_or_not_git_still_knows_it() {
    let f = Fixture::new();
    let folder = f.side.parent().unwrap();
    let listed = || {
        list_independent_worktrees_in(folder)
            .unwrap()
            .into_iter()
            .map(|dir| dir.session_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(), [SESSION]);

    std::fs::remove_file(f.side.join(".git")).unwrap();
    f.clone.run_git(&["worktree", "prune"]);
    assert_eq!(listed(), [SESSION]);

    remove_worktree_keeping_branch(f.clone.path(), &f.side).unwrap();
    assert_eq!(listed(), [""; 0]);
}

#[test]
fn a_worktree_with_nothing_going_on_has_no_operation_in_progress() {
    let f = Fixture::new();
    f.implement();
    write(&f.main, "keep.txt", "edited\n");

    assert_eq!(operation_in_progress(&f.main).unwrap(), None);
    assert_eq!(operation_in_progress(&f.side).unwrap(), None);
    assert_eq!(operation_in_progress(f.clone.path()).unwrap(), None);
}

/// Each operation is told apart while it is stopped on a conflict, and its
/// abort puts the worktree back where it started.
#[test]
fn tells_which_operation_stopped_on_a_conflict_and_aborts_it() {
    let f = Fixture::new();
    let (_, change) = f.implement();
    let tip = f.land_a_conflicting_commit();
    let clean = State::of(&f.main);
    let stopped_in = |operation: GitOperation, args: &[&str]| {
        try_git(&f.main, args).expect_err("the operation did not stop on a conflict");
        assert_eq!(
            operation_in_progress(&f.main).unwrap(),
            Some(operation),
            "git {args:?}"
        );
        // Each worktree has its own: the others are not in the middle of it.
        assert_eq!(operation_in_progress(&f.side).unwrap(), None);
        assert_eq!(operation_in_progress(f.clone.path()).unwrap(), None);

        abort_operation(&f.main, operation).unwrap();

        assert_eq!(State::of(&f.main), clean, "after aborting git {args:?}");
    };

    stopped_in(GitOperation::CherryPick, &["cherry-pick", &change]);
    stopped_in(GitOperation::Merge, &["merge", "--no-edit", &change]);
    stopped_in(GitOperation::Rebase, &["rebase", &change]);
    // Reverting the branch's change on top of the session's conflicts too.
    try_git(
        &f.main,
        &["cherry-pick", "--strategy-option=theirs", &change],
    )
    .unwrap();
    let picked = State::of(&f.main);
    try_git(&f.main, &["revert", "--no-edit", &tip]).expect_err("the revert did not stop");
    assert_eq!(
        operation_in_progress(&f.main).unwrap(),
        Some(GitOperation::Revert)
    );
    abort_operation(&f.main, GitOperation::Revert).unwrap();
    assert_eq!(State::of(&f.main), picked);
}

/// `git am` keeps its state where a rebase of the same kind does, and is
/// ended with its own abort.
#[test]
fn tells_a_stopped_git_am_from_a_rebase() {
    let f = Fixture::new();
    let (_, change) = f.implement();
    f.land_a_conflicting_commit();
    let clean = State::of(&f.main);
    let patch = try_git(&f.side, &["format-patch", "--stdout", "-1", &change]).unwrap();
    let mbox = f.root().join("change.mbox");
    std::fs::write(&mbox, patch).unwrap();

    try_git(&f.main, &["am", mbox.to_str().unwrap()]).expect_err("the patch applied");

    assert_eq!(
        operation_in_progress(&f.main).unwrap(),
        Some(GitOperation::Am)
    );
    abort_operation(&f.main, GitOperation::Am).unwrap();
    assert_eq!(State::of(&f.main), clean);
}

/// A cherry-pick of several commits is in progress for as long as some are
/// still to come, also when none is stopped: the conflict was resolved and
/// committed by hand, without `--continue`.
#[test]
fn a_cherry_pick_sequence_with_commits_to_come_is_in_progress_between_picks() {
    let f = Fixture::new();
    f.implement();
    let third = f.commit_file(&f.side, "third.txt", "third\n", "feat: third");
    f.land_a_conflicting_commit();
    let range = format!("{}..{third}", f.base);

    try_git(&f.main, &["cherry-pick", &range]).expect_err("the pick did not stop");
    write(&f.main, "shared.txt", "one\nresolved\nthree\n");
    try_git(&f.main, &["add", "shared.txt"]).unwrap();
    try_git(&f.main, &["commit", "-q", "--no-edit"]).unwrap();

    assert!(try_git(
        &f.main,
        &["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"]
    )
    .is_err());
    assert_eq!(
        operation_in_progress(&f.main).unwrap(),
        Some(GitOperation::CherryPick)
    );

    try_git(&f.main, &["cherry-pick", "--continue"]).unwrap();
    assert_eq!(operation_in_progress(&f.main).unwrap(), None);
    assert_eq!(read(&f.main, "third.txt"), "third\n");
}

#[test]
fn lists_the_commits_of_a_range_newest_first() {
    let f = Fixture::new();
    let (first, second) = f.implement();
    f.land_a_conflicting_commit();

    let commits = list_range_commits(&f.main, &f.base, &second, None).unwrap();
    assert_eq!(
        commits,
        [
            RangeCommit {
                sha: second.clone(),
                subject: "fix: change shared".to_string(),
            },
            RangeCommit {
                sha: first.clone(),
                subject: "feat: add feature".to_string(),
            },
        ],
        "the side worktree's commits resolve from the branch's worktree"
    );
    assert_eq!(
        subjects(&list_range_commits(&f.side, &f.base, &second, Some(1)).unwrap()),
        ["fix: change shared"]
    );
    // What landed on the branch since the base.
    assert_eq!(
        subjects(&list_range_commits(&f.main, &f.base, "HEAD", None).unwrap()),
        ["fix: landed meanwhile"]
    );
    assert_eq!(
        list_range_commits(&f.main, &second, &second, None).unwrap(),
        []
    );
    assert!(list_range_commits(&f.main, "no-such-rev", &second, None).is_err());
}

/// The range holds only the session's own commits when the branch has
/// been rewritten since: the base stays reachable from the side worktree.
#[test]
fn the_range_is_the_sessions_commits_after_the_branch_was_rewritten() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    // The branch is rewritten from before the base: a new root commit.
    try_git(&f.main, &["checkout", "-q", "--orphan", "rewritten"]).unwrap();
    try_git(&f.main, &["commit", "-q", "-m", "rewritten history"]).unwrap();
    try_git(&f.main, &["branch", "-f", BRANCH, "rewritten"]).unwrap();
    try_git(&f.main, &["checkout", "-q", BRANCH]).unwrap();
    assert!(!is_ancestor(&f.main, &f.base, "HEAD").unwrap());

    assert_eq!(
        subjects(&list_range_commits(&f.main, &f.base, &second, None).unwrap()),
        ["fix: change shared", "feat: add feature"]
    );
}

#[test]
fn lists_the_paths_a_range_changes_with_both_ends_of_a_rename() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    try_git(&f.side, &["mv", "other.txt", "renamed.txt"]).unwrap();
    try_git(&f.side, &["rm", "-q", "gone.txt"]).unwrap();
    write(&f.side, "dir/added here.txt", "new\n");
    try_git(&f.side, &["add", "."]).unwrap();
    try_git(&f.side, &["commit", "-q", "-m", "refactor: move things"]).unwrap();
    let head = get_head_sha(&f.side).unwrap();

    assert_eq!(
        list_range_changed_paths(&f.main, &f.base, &head).unwrap(),
        strings(&[
            "dir/added here.txt",
            "feature.txt",
            "gone.txt",
            "other.txt",
            "renamed.txt",
            "shared.txt",
        ])
    );
    assert_eq!(
        list_range_changed_paths(&f.main, &second, &head).unwrap(),
        strings(&["dir/added here.txt", "gone.txt", "other.txt", "renamed.txt"])
    );
    assert_eq!(
        list_range_changed_paths(&f.main, &head, &head).unwrap(),
        strings(&[])
    );
}

#[test]
fn lists_uncommitted_paths_by_kind() {
    let f = Fixture::new();
    assert!(list_uncommitted_paths(&f.main).unwrap().is_empty());

    write(&f.main, "keep.txt", "staged\n");
    try_git(&f.main, &["add", "keep.txt"]).unwrap();
    write(&f.main, "keep.txt", "staged, then edited\n");
    write(&f.main, "other.txt", "unstaged\n");
    try_git(&f.main, &["mv", "gone.txt", "moved.txt"]).unwrap();
    write(&f.main, "scratch/notes.txt", "untracked\n");

    let paths = list_uncommitted_paths(&f.main).unwrap();
    assert_eq!(
        paths.tracked,
        strings(&["gone.txt", "keep.txt", "moved.txt", "other.txt"])
    );
    assert_eq!(
        paths.staged,
        strings(&["gone.txt", "keep.txt", "moved.txt"])
    );
    assert_eq!(paths.untracked, strings(&["scratch/notes.txt"]));
    assert_eq!(paths.conflicted, strings(&[]));
    assert_eq!(
        paths.all(),
        strings(&[
            "gone.txt",
            "keep.txt",
            "moved.txt",
            "other.txt",
            "scratch/notes.txt"
        ])
    );
    // The side worktree is another checkout: none of it shows there.
    assert!(list_uncommitted_paths(&f.side).unwrap().is_empty());
}

/// The check before an integration turn: uncommitted changes in the
/// branch's worktree to files the session's commits touch.
#[test]
fn overlap_with_the_sessions_files_is_found_before_anything_is_applied() {
    let f = Fixture::new();
    let (_, head) = f.implement();
    let changed = list_range_changed_paths(&f.main, &f.base, &head).unwrap();
    assert_eq!(changed, strings(&["feature.txt", "shared.txt"]));

    // Changes to other files do not overlap.
    write(&f.main, "keep.txt", "edited\n");
    write(&f.main, "scratch.txt", "untracked\n");
    let uncommitted = list_uncommitted_paths(&f.main).unwrap();
    assert_eq!(uncommitted.overlapping(&changed), strings(&[]));

    // An edit to a file the session changed, and an untracked file where
    // the session adds one.
    write(&f.main, "shared.txt", "one\ntwo\nthree, edited here\n");
    write(&f.main, "feature.txt", "someone else's\n");
    let uncommitted = list_uncommitted_paths(&f.main).unwrap();
    assert_eq!(
        uncommitted.overlapping(&changed),
        strings(&["feature.txt", "shared.txt"])
    );

    // Which is what git would refuse over, with the worktree as it was.
    let before = State::of(&f.main);
    let range = format!("{}..{head}", f.base);
    try_git(&f.main, &["cherry-pick", &range]).expect_err("git applied over uncommitted changes");
    try_git(&f.main, &["cherry-pick", "--abort"]).ok();
    assert_eq!(State::of(&f.main), before);
}

/// Git does not start a cherry-pick while anything is staged, whatever the
/// file, which is why the staged paths are listed apart.
#[test]
fn staged_changes_to_unrelated_files_stop_a_cherry_pick_from_starting() {
    let f = Fixture::new();
    let (_, head) = f.implement();
    let changed = list_range_changed_paths(&f.main, &f.base, &head).unwrap();
    write(&f.main, "keep.txt", "staged\n");
    try_git(&f.main, &["add", "keep.txt"]).unwrap();
    let uncommitted = list_uncommitted_paths(&f.main).unwrap();
    assert_eq!(uncommitted.overlapping(&changed), strings(&[]));
    assert_eq!(uncommitted.staged, strings(&["keep.txt"]));

    let range = format!("{}..{head}", f.base);
    let refused = try_git(&f.main, &["cherry-pick", &range]).expect_err("git picked");

    assert!(refused.contains("local changes"), "{refused}");
    assert_eq!(get_head_sha(&f.main).unwrap(), f.base);
}

/// The fast path: nothing has landed since the base, so the branch is
/// moved to the session's commits as they are.
#[test]
fn a_branch_still_at_the_base_fast_forwards_to_the_sessions_commits() {
    let f = Fixture::new();
    let (_, head) = f.implement();
    assert_eq!(get_head_sha(&f.main).unwrap(), f.base);
    // Uncommitted changes that do not overlap are carried across.
    write(&f.main, "keep.txt", "edited\n");
    write(&f.main, "scratch.txt", "untracked\n");

    fast_forward_to_ref(&f.main, &head).unwrap();

    assert_eq!(get_head_sha(&f.main).unwrap(), head, "the same commits");
    assert_eq!(
        run_git_in(&f.main, &["rev-parse", "--abbrev-ref", "HEAD"]),
        BRANCH
    );
    assert_eq!(read(&f.main, "feature.txt"), "feature\n");
    assert_eq!(
        read(&f.main, "shared.txt"),
        "one\ntwo from the session\nthree\n"
    );
    assert_eq!(read(&f.main, "keep.txt"), "edited\n");
    assert_eq!(
        run_git_in(&f.main, &["status", "--porcelain=1"]),
        "M keep.txt\n?? scratch.txt"
    );
}

/// It is all or nothing: a branch that has moved, or a change in the way,
/// is refused with the worktree as it was.
#[test]
fn a_fast_forward_that_cannot_happen_changes_nothing() {
    let f = Fixture::new();
    let (_, head) = f.implement();

    // An uncommitted change to a file the session changed.
    write(&f.main, "shared.txt", "one\ntwo\nthree, edited here\n");
    let before = State::of(&f.main);
    assert!(fast_forward_to_ref(&f.main, &head).is_err());
    assert_eq!(State::of(&f.main), before);
    try_git(&f.main, &["checkout", "--", "shared.txt"]).unwrap();

    // The branch has moved since the base.
    f.land_a_conflicting_commit();
    let before = State::of(&f.main);
    assert!(fast_forward_to_ref(&f.main, &head).is_err());
    assert_eq!(State::of(&f.main), before);
}

/// The integration the agent is asked for, when nothing conflicts: the
/// range lands on top of what the branch has, and every check Staged makes
/// around it comes out as it should.
#[test]
fn a_clean_cherry_pick_of_the_range_lands_on_the_tip() {
    let f = Fixture::new();
    let (_, head) = f.implement();
    let tip = f.commit_file(&f.main, "landed.txt", "landed\n", "feat: landed meanwhile");
    write(&f.main, "keep.txt", "edited\n");
    write(&f.main, "scratch.txt", "untracked\n");

    assert_eq!(operation_in_progress(&f.main).unwrap(), None);
    let changed = list_range_changed_paths(&f.main, &f.base, &head).unwrap();
    assert_eq!(
        list_uncommitted_paths(&f.main)
            .unwrap()
            .overlapping(&changed),
        strings(&[])
    );
    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    assert_eq!(snapshot.tip, tip);
    let uncommitted_before = run_git_in(&f.main, &["status", "--porcelain=1"]);

    let range = format!("{}..{head}", f.base);
    try_git(&f.main, &["cherry-pick", &range]).unwrap();

    let landed = get_head_sha(&f.main).unwrap();
    assert_eq!(operation_in_progress(&f.main).unwrap(), None);
    assert_eq!(
        run_git_in(&f.main, &["rev-parse", "--abbrev-ref", "HEAD"]),
        BRANCH
    );
    assert_ne!(landed, tip);
    assert!(is_ancestor(&f.main, &tip, &landed).unwrap());
    assert!(
        !is_ancestor(&f.main, &head, &landed).unwrap(),
        "new commits"
    );
    // The same commits, in the same order, on top of what had landed.
    assert_eq!(
        subjects(&list_range_commits(&f.main, &tip, &landed, None).unwrap()),
        subjects(&list_range_commits(&f.main, &f.base, &head, None).unwrap())
    );
    assert_eq!(read(&f.main, "feature.txt"), "feature\n");
    assert_eq!(read(&f.main, "landed.txt"), "landed\n");
    assert_eq!(
        run_git_in(&f.main, &["status", "--porcelain=1"]),
        uncommitted_before
    );

    // It landed, so nothing is put back and the snapshot is let go of.
    discard_integration_snapshot(&f.main, SESSION).unwrap();
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);
    assert_eq!(get_head_sha(&f.main).unwrap(), landed);
}

/// A clean worktree has a snapshot too: its tip, with no changes to go
/// with it.
#[test]
fn a_snapshot_of_a_clean_worktree_pins_the_tip() {
    let f = Fixture::new();
    let before = State::of(&f.main);
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);

    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();

    assert_eq!(
        snapshot,
        WorktreeSnapshot {
            tip: f.base.clone(),
            tracked_paths: Vec::new(),
            untracked_paths: Vec::new(),
        }
    );
    assert_eq!(
        pinned_integration_snapshot(&f.main, SESSION).unwrap(),
        Some(PinnedSnapshot {
            tip: f.base.clone(),
            changes: None,
            untracked: Some(Vec::new()),
            left_at: None,
        })
    );
    assert_eq!(State::of(&f.main), before);
}

#[test]
fn a_snapshot_pins_the_uncommitted_changes_and_leaves_the_worktree_as_it_is() {
    let f = Fixture::new();
    write(&f.main, "keep.txt", "staged\n");
    try_git(&f.main, &["add", "keep.txt"]).unwrap();
    write(&f.main, "keep.txt", "staged, then edited\n");
    write(&f.main, "new.txt", "added\n");
    try_git(&f.main, &["add", "new.txt"]).unwrap();
    std::fs::remove_file(f.main.join("gone.txt")).unwrap();
    write(&f.main, "scratch/notes.txt", "untracked\n");
    let before = State::of(&f.main);

    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();

    assert_eq!(snapshot.tip, f.base);
    assert_eq!(
        snapshot.tracked_paths,
        strings(&["gone.txt", "keep.txt", "new.txt"])
    );
    assert_eq!(snapshot.untracked_paths, strings(&["scratch/notes.txt"]));
    assert_eq!(
        snapshot.uncommitted_paths(),
        strings(&["gone.txt", "keep.txt", "new.txt", "scratch/notes.txt"])
    );
    assert_eq!(State::of(&f.main), before, "nothing in the worktree moved");
    // The stash list is every worktree's, and is not used.
    assert_eq!(f.clone.run_git(&["stash", "list"]), "");

    // Pinned under the session's refs, in the clone: the tip, and on top of
    // it the working tree's content and the index's.
    let namespace = integration_snapshot_namespace(SESSION).unwrap();
    assert_eq!(namespace, format!("refs/staged/integration/{SESSION}/"));
    let pinned = pinned_integration_snapshot(f.clone.path(), SESSION)
        .unwrap()
        .expect("a pinned snapshot");
    assert_eq!(pinned.tip, f.base);
    let changes = pinned.changes.expect("pinned changes");
    let resolve = |rev: &str| f.clone.run_git(&["rev-parse", rev]).trim().to_string();
    assert_eq!(resolve(&format!("{namespace}tip")), f.base);
    assert_eq!(resolve(&format!("{namespace}changes")), changes);
    assert_eq!(resolve(&format!("{changes}^1")), f.base);
    let show = |rev: &str| f.clone.run_git(&["show", rev]);
    assert_eq!(
        show(&format!("{changes}:keep.txt")),
        "staged, then edited\n"
    );
    assert_eq!(show(&format!("{changes}^2:keep.txt")), "staged\n");
    assert_eq!(show(&format!("{changes}:new.txt")), "added\n");
    assert!(f
        .clone
        .try_run_git(&["show", &format!("{changes}:gone.txt")])
        .is_err());
}

/// One snapshot per session at a time: a second would write over what the
/// worktree is still owed.
#[test]
fn a_second_snapshot_is_refused_until_the_first_is_dealt_with() {
    let f = Fixture::new();
    write(&f.main, "keep.txt", "edited\n");
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    let pinned = pinned_integration_snapshot(&f.main, SESSION).unwrap();
    write(&f.main, "other.txt", "edited later\n");

    let refused = snapshot_uncommitted_changes(&f.main, SESSION).unwrap_err();

    assert!(refused.to_string().contains("still pinned"), "{refused}");
    assert_eq!(
        pinned_integration_snapshot(&f.main, SESSION).unwrap(),
        pinned
    );
    // Another session's is its own.
    snapshot_uncommitted_changes(&f.main, "another-session").unwrap();

    discard_integration_snapshot(&f.main, SESSION).unwrap();
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);
    // Gone already: fine.
    discard_integration_snapshot(&f.main, SESSION).unwrap();
    assert!(pinned_integration_snapshot(&f.main, "another-session")
        .unwrap()
        .is_some());
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
}

#[test]
fn a_worktree_with_unmerged_files_cannot_be_snapshotted() {
    let f = Fixture::new();
    let (_, change) = f.implement();
    f.land_a_conflicting_commit();
    try_git(&f.main, &["cherry-pick", &change]).expect_err("the pick did not stop");

    let refused = snapshot_uncommitted_changes(&f.main, SESSION).unwrap_err();

    assert!(refused.to_string().contains("shared.txt"), "{refused}");
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);
}

/// The tip ref is the snapshot. A `changes` ref without one is what a
/// write or a delete that got half way leaves, and is cleared by the next
/// snapshot, not taken for its own.
#[test]
fn a_changes_ref_left_without_a_tip_is_not_a_snapshot() {
    let f = Fixture::new();
    write(&f.main, "keep.txt", "edited\n");
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    let namespace = integration_snapshot_namespace(SESSION).unwrap();
    f.clone
        .run_git(&["update-ref", "-d", &format!("{namespace}tip")]);
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);

    try_git(&f.main, &["checkout", "--", "keep.txt"]).unwrap();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();

    assert_eq!(
        pinned_integration_snapshot(&f.main, SESSION).unwrap(),
        Some(PinnedSnapshot {
            tip: f.base.clone(),
            changes: None,
            untracked: Some(Vec::new()),
            left_at: None,
        })
    );
}

/// Changes are only ever re-applied on the commit they were taken at.
#[test]
fn changes_that_were_not_taken_at_the_pinned_tip_are_an_error() {
    let f = Fixture::new();
    write(&f.main, "keep.txt", "edited\n");
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    let elsewhere = f.land_a_conflicting_commit();
    let namespace = integration_snapshot_namespace(SESSION).unwrap();
    f.clone
        .run_git(&["update-ref", &format!("{namespace}tip"), &elsewhere]);

    let refused = pinned_integration_snapshot(&f.main, SESSION).unwrap_err();

    assert!(
        refused.to_string().contains("were not taken at"),
        "{refused}"
    );
}

#[test]
fn a_session_id_that_is_not_a_plain_name_has_no_snapshot_refs() {
    for id in ["", "a/b", "..", "a b", "x.lock", "HEAD~1"] {
        assert!(integration_snapshot_namespace(id).is_err(), "{id:?}");
        assert!(pinned_integration_snapshot(Path::new("/nowhere"), id).is_err());
    }
}

// ---------------------------------------------------------------------------
// Finding a side worktree and its clone
// ---------------------------------------------------------------------------

/// A side worktree names its clone, which is what a sweep for leftovers
/// has to go on. A directory git does not know as the top of a worktree
/// names none: one that is gone, one that lost its `.git` file, and one
/// that is only somewhere inside a worktree.
#[test]
fn a_side_worktree_names_its_clone_and_a_leftover_directory_names_none() {
    let f = Fixture::new();
    let clone = std::fs::canonicalize(f.clone.path()).unwrap();
    let named = |dir: &Path| clone_of_side_worktree(dir).map(|c| std::fs::canonicalize(c).unwrap());

    assert_eq!(named(&f.side), Some(clone));
    // Inside the worktree, not the worktree.
    assert_eq!(named(&f.side.join("dir")), None);
    assert_eq!(
        named(&f.root().join("independent").join("never-made")),
        None
    );

    std::fs::remove_file(f.side.join(".git")).unwrap();
    assert_eq!(named(&f.side), None);
}

/// A session's working directory is its side worktree plus the repository
/// subpath it works in. The worktree is found from it by the session's own
/// id, and nothing is found for a directory that is not in one.
#[test]
fn finds_the_side_worktree_a_working_directory_is_in() {
    use crate::git::{independent_worktree_containing, independent_worktree_path_for};

    let side = independent_worktree_path_for("project-1", SESSION).unwrap();
    assert_eq!(
        independent_worktree_containing(&side, SESSION),
        Some(side.as_path())
    );
    assert_eq!(
        independent_worktree_containing(&side.join("apps").join("staged"), SESSION),
        Some(side.as_path())
    );

    // Another session's worktree, a branch's worktree, and a directory
    // that only has the id in it somewhere else.
    assert_eq!(
        independent_worktree_containing(&side, "another-session"),
        None
    );
    let branch_worktree = side.parent().unwrap().parent().unwrap().join("feature");
    assert_eq!(
        independent_worktree_containing(&branch_worktree, SESSION),
        None
    );
    assert_eq!(
        independent_worktree_containing(&branch_worktree.join(SESSION), SESSION),
        None
    );
    assert_eq!(
        independent_worktree_containing(&side.parent().unwrap().join(".."), ".."),
        None
    );
}

/// A prune forgets the worktree whose directory was deleted without git,
/// and keeps the ones that are there.
#[test]
fn prune_forgets_only_the_worktrees_whose_directories_are_gone() {
    let f = Fixture::new();
    let listed = || f.clone.run_git(&["worktree", "list", "--porcelain"]);
    std::fs::remove_dir_all(&f.side).unwrap();
    assert!(listed().contains(SESSION));

    crate::git::prune_worktrees(f.clone.path()).unwrap();

    assert!(!listed().contains(SESSION));
    assert!(listed().contains("/main\n"), "{}", listed());
}

/// A fast-forward puts the session's own commits on the branch.
#[test]
fn a_range_the_branch_was_fast_forwarded_to_has_landed_at_its_head() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    assert_eq!(
        range_landed_at(&f.main, &f.base, &second, &f.base).unwrap(),
        None,
        "nothing has landed yet"
    );
    fast_forward_to_ref(&f.main, &second).unwrap();
    let later = f.commit_file(&f.main, "later.txt", "later\n", "feat: landed on top");

    assert_eq!(
        range_landed_at(&f.main, &f.base, &second, &second).unwrap(),
        Some(second.clone())
    );
    assert_eq!(
        range_landed_at(&f.main, &f.base, &second, &later).unwrap(),
        Some(second)
    );
}

/// A cherry-pick puts copies of them there, and the newest copy is the
/// session's commit on the branch, whatever landed after it.
#[test]
fn a_range_that_was_cherry_picked_has_landed_at_the_newest_copy() {
    let f = Fixture::new();
    let (first, second) = f.implement();
    f.commit_file(&f.main, "landed.txt", "landed\n", "feat: landed meanwhile");
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    let half = get_head_sha(&f.main).unwrap();
    assert_eq!(
        range_landed_at(&f.main, &f.base, &second, &half).unwrap(),
        None,
        "one of the two is still to come"
    );
    try_git(&f.main, &["cherry-pick", &second]).unwrap();
    let copy = get_head_sha(&f.main).unwrap();
    assert_ne!(copy, second);

    assert_eq!(
        range_landed_at(&f.main, &f.base, &second, &copy).unwrap(),
        Some(copy.clone())
    );
    let later = f.commit_file(&f.main, "later.txt", "later\n", "feat: landed on top");
    assert_eq!(
        range_landed_at(&f.main, &f.base, &second, &later).unwrap(),
        Some(copy)
    );
}

/// A pick whose conflict was resolved by hand does not make the change its
/// original makes, so it is not recognised: the answer errs towards
/// applying the range again.
#[test]
fn a_copy_that_was_resolved_by_hand_is_not_taken_for_its_original() {
    let f = Fixture::new();
    let (first, second) = f.implement();
    f.land_a_conflicting_commit();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    write(&f.main, "shared.txt", "one\ntwo from both\nthree\n");
    try_git(&f.main, &["add", "shared.txt"]).unwrap();
    try_git(
        &f.main,
        &["-c", "core.editor=true", "cherry-pick", "--continue"],
    )
    .unwrap();
    let tip = get_head_sha(&f.main).unwrap();

    assert_eq!(
        range_landed_at(&f.main, &f.base, &second, &tip).unwrap(),
        None
    );
}
