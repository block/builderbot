//! Tests for an independent commit session's side worktree: what it is
//! created at, what it leaves alone, and what a second go at the same path
//! does.

use std::path::{Path, PathBuf};

use super::*;
use crate::test_utils::{run_git_in, TempDir, TempGitRepo};

/// A clone with the branch's own worktree beside it, as Staged lays a
/// local branch out: `feature` checked out in a linked worktree, one commit
/// ahead of where the clone's own checkout is.
struct Fixture {
    clone: TempGitRepo,
    root: TempDir,
    main_worktree: PathBuf,
    tip: String,
}

fn fixture() -> Fixture {
    let clone = TempGitRepo::new();
    clone.write_file("tracked.txt", "base\n");
    clone.commit("base");

    let root = TempDir::new("independent-worktree");
    let main_worktree = root.path().join("feature");
    clone.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        main_worktree.to_str().unwrap(),
    ]);
    run_git_in(
        &main_worktree,
        &["config", "user.email", "test@example.com"],
    );
    run_git_in(&main_worktree, &["config", "user.name", "Test"]);
    std::fs::write(main_worktree.join("tracked.txt"), "tip\n").unwrap();
    run_git_in(&main_worktree, &["commit", "-am", "tip"]);
    let tip = head_of(&main_worktree);

    Fixture {
        clone,
        root,
        main_worktree,
        tip,
    }
}

impl Fixture {
    fn side_worktree(&self) -> PathBuf {
        self.root.path().join("independent").join("session-1")
    }
}

fn head_of(worktree: &Path) -> String {
    run_git_in(worktree, &["rev-parse", "HEAD"])
}

fn branch_of(worktree: &Path) -> String {
    run_git_in(worktree, &["rev-parse", "--abbrev-ref", "HEAD"])
}

/// The side worktree is a detached checkout of the commit the branch's own
/// worktree is at, in the same clone, and that commit is the base the
/// session records.
#[test]
fn the_side_worktree_is_detached_at_the_branchs_tip() {
    let f = fixture();
    let side = f.side_worktree();

    let created = create_independent_worktree(&f.main_worktree, &side).unwrap();

    assert_eq!(created.path, side);
    assert_eq!(created.base_sha, f.tip);
    assert_eq!(head_of(&side), f.tip);
    assert_eq!(branch_of(&side), "HEAD", "detached");
    assert_eq!(
        std::fs::read_to_string(side.join("tracked.txt")).unwrap(),
        "tip\n"
    );
    // A worktree of the branch's clone, so its commits are in the object
    // store the branch's worktree reads.
    assert_eq!(
        std::fs::canonicalize(crate::git::get_repo_root(&side).unwrap()).unwrap(),
        std::fs::canonicalize(f.clone.path()).unwrap()
    );
    // The branch's worktree is where it was, and so is the clone's checkout.
    assert_eq!(branch_of(&f.main_worktree), "feature");
    assert_eq!(head_of(&f.main_worktree), f.tip);
    assert_eq!(branch_of(f.clone.path()), "main");
}

/// What the branch's worktree has not committed stays there: the session
/// starts from the tip, clean.
#[test]
fn uncommitted_changes_in_the_branchs_worktree_are_not_carried_over() {
    let f = fixture();
    std::fs::write(f.main_worktree.join("tracked.txt"), "edited\n").unwrap();
    std::fs::write(f.main_worktree.join("untracked.txt"), "new\n").unwrap();
    let side = f.side_worktree();

    let created = create_independent_worktree(&f.main_worktree, &side).unwrap();

    assert_eq!(created.base_sha, f.tip);
    assert_eq!(
        std::fs::read_to_string(side.join("tracked.txt")).unwrap(),
        "tip\n"
    );
    assert!(!side.join("untracked.txt").exists());
    assert_eq!(run_git_in(&side, &["status", "--porcelain"]), "");
    // And they are still in the branch's worktree.
    assert_eq!(
        std::fs::read_to_string(f.main_worktree.join("tracked.txt")).unwrap(),
        "edited\n"
    );
}

/// Commits made in the side worktree move its `HEAD` off the base and
/// nothing else: the branch does not see them until they are landed.
#[test]
fn commits_in_the_side_worktree_do_not_move_the_branch() {
    let f = fixture();
    let side = f.side_worktree();
    let created = create_independent_worktree(&f.main_worktree, &side).unwrap();

    run_git_in(&side, &["config", "user.email", "test@example.com"]);
    run_git_in(&side, &["config", "user.name", "Test"]);
    std::fs::write(side.join("change.txt"), "work\n").unwrap();
    run_git_in(&side, &["add", "."]);
    run_git_in(&side, &["commit", "-m", "work"]);

    assert_ne!(head_of(&side), created.base_sha);
    assert_eq!(head_of(&f.main_worktree), f.tip);
    assert_eq!(run_git_in(f.clone.path(), &["rev-parse", "feature"]), f.tip);
    assert!(!f.main_worktree.join("change.txt").exists());
}

/// A start that was cut off left a worktree at the session's path. The
/// next start removes it and begins again from the branch's tip as it is
/// now, whether git knew the leftover as a worktree or not.
#[test]
fn a_leftover_at_the_path_is_replaced_at_the_current_tip() {
    let f = fixture();
    let side = f.side_worktree();
    let first = create_independent_worktree(&f.main_worktree, &side).unwrap();
    std::fs::write(side.join("leftover.txt"), "from the first start\n").unwrap();

    // The branch moved on in between.
    std::fs::write(f.main_worktree.join("tracked.txt"), "newer\n").unwrap();
    run_git_in(&f.main_worktree, &["commit", "-am", "newer"]);
    let newer_tip = head_of(&f.main_worktree);
    assert_ne!(newer_tip, first.base_sha);

    let second = create_independent_worktree(&f.main_worktree, &side).unwrap();
    assert_eq!(second.base_sha, newer_tip);
    assert_eq!(head_of(&side), newer_tip);
    assert!(!side.join("leftover.txt").exists());

    // A directory git never registered: an add that died before it did.
    remove_independent_worktree(&f.main_worktree, &side).unwrap();
    std::fs::create_dir_all(&side).unwrap();
    std::fs::write(side.join("stray.txt"), "half an add\n").unwrap();
    let third = create_independent_worktree(&f.main_worktree, &side).unwrap();
    assert_eq!(third.base_sha, newer_tip);
    assert!(!side.join("stray.txt").exists());
    assert_eq!(branch_of(&side), "HEAD");
}

/// Removal takes the directory and git's record of it, leaves every branch
/// in place, and is fine with nothing to remove.
#[test]
fn removing_the_side_worktree_leaves_the_branch_and_its_worktree() {
    let f = fixture();
    let side = f.side_worktree();
    create_independent_worktree(&f.main_worktree, &side).unwrap();

    remove_independent_worktree(&f.main_worktree, &side).unwrap();

    assert!(!side.exists());
    let listed = run_git_in(f.clone.path(), &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("session-1"), "{listed}");
    assert_eq!(run_git_in(f.clone.path(), &["rev-parse", "feature"]), f.tip);
    assert_eq!(branch_of(&f.main_worktree), "feature");

    // Again, with nothing there.
    remove_independent_worktree(&f.main_worktree, &side).unwrap();
}

/// A branch worktree that is not a git checkout cannot name a clone, so
/// there is nothing to create a worktree in: an error, and nothing left at
/// the path.
#[test]
fn a_branch_worktree_that_is_not_a_checkout_is_an_error() {
    let root = TempDir::new("independent-worktree-no-repo");
    let side = root.path().join("independent").join("session-1");
    assert!(create_independent_worktree(root.path(), &side).is_err());
    assert!(!side.exists());
}
