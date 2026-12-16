//! "Change base" onto a branch of the project that origin does not have in
//! full, against scratch repositories: a bare origin and one clone with a
//! worktree for each branch, as a local project's branches are checked out
//! ([`StackWorktrees`]).
//!
//! The first end-to-end run of the stack work found the gap these close:
//! the dialog took a project branch that was never pushed, and the card
//! then failed to load, since a branch's commits are read against
//! `origin/<base>`. Each refusal here is asserted of the command's body,
//! with the card's own read (the timeline build) beside it to show what the
//! base would have cost.

use super::*;
use crate::test_utils::stack_worktrees::StackWorktrees;
use crate::timeline::build_branch_timeline_public;

/// `feat-a` and `feat-b`, each one commit above `main` and each in a
/// worktree of one clone. `feat-b` is pushed, based on `main`, and has open
/// pull request #7. `feat-a` has not been pushed.
struct Checkouts {
    stacked: Stacked,
    parent: store::Branch,
    child: store::Branch,
    worktrees: StackWorktrees,
    /// The parent's local name.
    parent_name: String,
}

impl Checkouts {
    fn new() -> Self {
        Self::with_parent_named("feat-a")
    }

    /// The fixture with the parent checked out under `local`, a name that
    /// need not be the one it has on origin.
    fn with_parent_named(local: &str) -> Self {
        let worktrees = StackWorktrees::new();
        let parent_dir = worktrees.branch(local, "main");
        let child_dir = worktrees.branch("feat-b", "main");
        worktrees.push("feat-b", &[]);

        let mut stacked = Stacked::new();
        let parent = stacked.branch(local, "origin/main");
        stacked.worktree(&parent, &parent_dir);
        let child = stacked.branch("feat-b", "origin/main");
        stacked.worktree(&child, &child_dir);
        stacked.link(&child, 7, Some("OPEN"));
        stacked.branch_writes();
        Self {
            stacked,
            parent,
            child,
            worktrees,
            parent_name: local.to_string(),
        }
    }

    /// Run git in the parent's worktree.
    fn parent_git(&self, args: &[&str]) -> String {
        self.worktrees.git(&self.parent_name, args)
    }

    fn change_base(&self, base: &str) -> (Result<String, String>, Vec<Retarget>) {
        let github = FakeGitHub::accepting(&self.stacked.store, &self.child);
        let changed = change_branch_base_with(&self.stacked.store, &github, &self.child.id, base);
        (changed, github.asked())
    }

    /// Assert that basing `feat-b` on `base` is refused with `refusal`:
    /// GitHub is not asked, and nothing is written or announced.
    fn assert_refused(&mut self, base: &str, refusal: &str) {
        let (changed, asked) = self.change_base(base);

        assert_eq!(changed.unwrap_err(), refusal);
        assert_eq!(asked, Vec::new(), "GitHub is not asked");
        assert_eq!(self.stacked.base(&self.child), "origin/main");
        assert_eq!(self.stacked.branch_writes(), Vec::<String>::new());
    }

    /// The subjects of the commits the card lists for `feat-b`, newest
    /// first, or why the card could not be loaded. This is the read the
    /// card's timeline makes, which fetches nothing.
    fn card_commits(&self) -> Result<Vec<String>, String> {
        build_branch_timeline_public(&self.stacked.store, &self.child.id).map(|timeline| {
            timeline
                .commits
                .into_iter()
                .map(|commit| commit.subject)
                .collect()
        })
    }
}

/// A branch that was never pushed is said to be not on origin. It need not
/// have a commit of its own, so "it has commits that are not on origin",
/// which the refusal said of it at first, is not always the case.
const NEVER_PUSHED: &str = "Push 'feat-a' first: it is not on origin, and a branch based on it \
     is compared against origin/feat-a. The base was not changed.";

const AHEAD_OF_ORIGIN: &str =
    "Push 'feat-a' first: it has commits that are not on origin, and a branch based on it \
     is compared against origin/feat-a. The base was not changed.";

/// The defect: a branch of the project that was never pushed was taken as
/// a base, and the card could not be loaded after it. It is refused, in the
/// words "New Branch on Top" has for the same parent.
#[test]
fn a_project_branch_that_was_never_pushed_is_refused_as_a_base() {
    let mut checkouts = Checkouts::new();

    checkouts.assert_refused("feat-a", NEVER_PUSHED);
    checkouts.assert_refused("origin/feat-a", NEVER_PUSHED);
    assert_eq!(checkouts.card_commits().unwrap(), vec!["feat-b 1"]);

    // What the refusal is for: with that base written, the card has
    // nothing to read the branch's commits against.
    checkouts
        .stacked
        .store
        .update_branch_base(&checkouts.child.id, "origin/feat-a")
        .unwrap();
    let failed = checkouts.card_commits().unwrap_err();
    assert!(
        failed.contains("Failed to get commits since base"),
        "{failed}"
    );
}

/// A parent that is on origin but ahead of it is refused too: the branch
/// would be shown on a parent it is compared against less than.
#[test]
fn a_project_branch_ahead_of_origin_is_refused_as_a_base() {
    let mut checkouts = Checkouts::new();
    checkouts.worktrees.push("feat-a", &[]);
    checkouts.worktrees.commit("feat-a", "feat-a 2");

    checkouts.assert_refused("feat-a", AHEAD_OF_ORIGIN);
}

/// The second run's rough edge: a branch that was never pushed and has no
/// commit of its own, its worktree being at `main`. It is refused, and not
/// with a statement about commits it does not have.
#[test]
fn a_never_pushed_branch_with_no_commits_is_not_said_to_have_any() {
    let mut checkouts = Checkouts::new();
    checkouts.parent_git(&["reset", "--hard", "origin/main"]);
    assert!(checkouts
        .parent_git(&["rev-list", "origin/main..HEAD"])
        .is_empty());

    checkouts.assert_refused("feat-a", NEVER_PUSHED);
    assert!(!NEVER_PUSHED.contains("has commits"));
}

/// A parent whose checkout is behind a rewrite of it on origin is not told
/// to push, which would need force and would undo the rewrite.
#[test]
fn a_project_branch_behind_a_rewrite_on_origin_is_not_told_to_push() {
    let mut checkouts = Checkouts::new();
    checkouts.worktrees.push("feat-a", &[]);
    let before = checkouts.parent_git(&["rev-parse", "HEAD"]);
    checkouts.parent_git(&["commit", "--amend", "-m", "feat-a 1, rewritten"]);
    checkouts.worktrees.push("feat-a", &["--force"]);
    checkouts.parent_git(&["reset", "--hard", before.trim()]);

    checkouts.assert_refused(
        "feat-a",
        "'feat-a' has diverged from origin: origin/feat-a has commits its checkout lacks, so \
         pushing it would need force and would replace them. Reset its checkout to origin \
         first, or force push it if the checkout is the one to keep. A branch based on it is \
         compared against origin/feat-a. The base was not changed.",
    );

    checkouts.parent_git(&["reset", "--hard", "origin/feat-a"]);
    let (changed, _) = checkouts.change_base("feat-a");
    assert_eq!(changed.unwrap(), "origin/feat-a");
}

/// Once the parent is pushed the base is taken, the pull request is
/// retargeted, and the card loads against the parent.
#[test]
fn a_pushed_project_branch_is_taken_and_the_card_loads() {
    let mut checkouts = Checkouts::new();
    checkouts.worktrees.push("feat-a", &[]);

    let (changed, asked) = checkouts.change_base("feat-a");

    assert_eq!(changed.unwrap(), "origin/feat-a");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].base, "feat-a");
    assert_eq!(checkouts.stacked.base(&checkouts.child), "origin/feat-a");
    assert_eq!(
        checkouts.stacked.branch_writes(),
        vec![checkouts.child.id.clone()]
    );
    assert_eq!(checkouts.card_commits().unwrap(), vec!["feat-b 1"]);
}

/// The parent is the one the stack resolver finds, by its name on origin:
/// a branch checked out under a de-duplicated name is asked about under
/// the name it pushes to, and named in the refusal by the name its card
/// has.
#[test]
fn the_parent_is_found_and_asked_about_by_its_name_on_origin() {
    let mut checkouts = Checkouts::with_parent_named("feat-a-2");
    checkouts.parent_git(&["config", "branch.feat-a-2.remote", "origin"]);
    checkouts.parent_git(&["config", "branch.feat-a-2.merge", "refs/heads/feat-a"]);

    checkouts.assert_refused(
        "feat-a",
        "Push 'feat-a-2' first: it is not on origin, and a branch based on it is compared \
         against origin/feat-a. The base was not changed.",
    );

    checkouts.parent_git(&["push", "origin", "feat-a-2:feat-a"]);
    let (changed, _) = checkouts.change_base("feat-a");
    assert_eq!(changed.unwrap(), "origin/feat-a");
}

/// A parent whose pull request is merged is not asked about: its branch on
/// origin may be gone, and pushing it again is not the remedy. This is the
/// rule "New Branch on Top" has, and the case "Change base" exists for is
/// the other way round, moving a branch off such a parent.
#[test]
fn a_merged_project_branch_is_not_asked_about() {
    let checkouts = Checkouts::new();
    checkouts.stacked.link(&checkouts.parent, 3, Some("MERGED"));

    let (changed, _) = checkouts.change_base("feat-a");

    assert_eq!(changed.unwrap(), "origin/feat-a");
}

/// The limit: a base that names no branch of the project is taken without
/// a look at origin, whether or not the clone has a ref for it. The clone
/// fetches the branches it is asked for, so a missing ref does not say that
/// origin lacks the branch, and "Change base" makes no fetch of its own.
/// With a pull request, GitHub is the one that refuses such a base.
#[test]
fn a_base_that_is_no_project_branch_is_not_checked_against_origin() {
    let checkouts = Checkouts::new();
    assert!(checkouts
        .parent_git(&["for-each-ref", "refs/remotes/origin/release-9"])
        .is_empty());

    let (changed, asked) = checkouts.change_base("release-9");

    assert_eq!(changed.unwrap(), "origin/release-9");
    assert_eq!(asked.len(), 1, "GitHub is asked, and may refuse");
}
