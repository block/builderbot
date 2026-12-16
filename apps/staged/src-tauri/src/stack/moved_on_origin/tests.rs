//! Which branches are announced when a branch moves on origin, on an
//! in-memory store with a change feed, and what their cards then read, on
//! scratch worktrees of one clone.
//!
//! The first end-to-end run of the stack work found the gap: a parent was
//! pushed from Staged and the branch stacked on it showed no chip until
//! the page was reloaded. The tests of the chips fed a card a git state
//! that already had the flags, and the tests of the flags built a state on
//! request, so both passed. Nothing asked what makes a card ask again.
//! Here the question is put the way the app meets it: after the push, what
//! is announced, and does the read a card makes on that announcement come
//! back with the flags.

use tokio::sync::broadcast::Receiver;

use super::*;
use crate::store::{Branch, Workdir};
use crate::test_utils::stack_project::StackProject;
use crate::test_utils::stack_worktrees::StackWorktrees;
use crate::timeline::build_branch_timeline_public;

/// A project whose store has a change feed, past the writes that set the
/// project up.
fn project_with_feed() -> (StackProject, Receiver<StoreChange>) {
    let (tx, mut changes) = tokio::sync::broadcast::channel(64);
    let store = Store::in_memory().unwrap().with_change_sender(tx);
    let project = StackProject::with_store(store);
    published(&mut changes);
    (project, changes)
}

/// The changes published since the last call.
fn published(changes: &mut Receiver<StoreChange>) -> Vec<StoreChange> {
    let mut published = Vec::new();
    while let Ok(change) = changes.try_recv() {
        published.push(change);
    }
    published
}

fn branch_change(project: &StackProject, branch: &Branch) -> StoreChange {
    StoreChange::Branch {
        branch_id: branch.id.clone(),
        project_id: Some(project.project.id.clone()),
    }
}

// =============================================================================
// Which branches are announced
// =============================================================================

/// With `main` <- a <- b <- c, a second branch on a, and a branch on
/// `main` beside them: a push of a announces b and its sibling, each as a
/// change of that branch in the project. Not a itself, whose own card
/// already follows its push; not c, which is compared against b; and not
/// the branch on `main`.
#[test]
fn the_branches_stacked_directly_on_it_are_announced() {
    let (project, mut changes) = project_with_feed();
    let a = project.branch("feat-a", "origin/main");
    let b = project.branch("feat-b", "origin/feat-a");
    let _c = project.branch("feat-c", "origin/feat-b");
    let sibling = project.branch("feat-b2", "origin/feat-a");
    let _beside = project.branch("feat-x", "origin/main");
    published(&mut changes);

    let announced = announce_branches_stacked_on(&project.store, &a.id);

    assert_eq!(announced, vec![b.id.clone(), sibling.id.clone()]);
    assert_eq!(
        published(&mut changes),
        vec![
            branch_change(&project, &b),
            branch_change(&project, &sibling)
        ]
    );
}

/// The middle of a stack announces the branch above it, and the top of one
/// announces nothing.
#[test]
fn each_level_announces_the_one_above_it() {
    let (project, mut changes) = project_with_feed();
    let _a = project.branch("feat-a", "origin/main");
    let b = project.branch("feat-b", "origin/feat-a");
    let c = project.branch("feat-c", "origin/feat-b");
    published(&mut changes);

    assert_eq!(
        announce_branches_stacked_on(&project.store, &b.id),
        vec![c.id.clone()]
    );
    assert_eq!(published(&mut changes), vec![branch_change(&project, &c)]);

    assert_eq!(
        announce_branches_stacked_on(&project.store, &c.id),
        Vec::<String>::new()
    );
    assert_eq!(published(&mut changes), Vec::new());
}

/// A branch nothing is stacked on, which is every branch of a project
/// without stacks, publishes nothing. So does a branch the store does not
/// have.
#[test]
fn a_branch_with_nothing_on_it_announces_nothing() {
    let (project, mut changes) = project_with_feed();
    let a = project.branch("feat-a", "origin/main");
    let _x = project.branch("feat-x", "origin/main");
    published(&mut changes);

    assert_eq!(
        announce_branches_stacked_on(&project.store, &a.id),
        Vec::<String>::new()
    );
    assert_eq!(
        announce_branches_stacked_on(&project.store, "no-such-branch"),
        Vec::<String>::new()
    );
    assert_eq!(published(&mut changes), Vec::new());
}

/// What is stacked on what is the stack resolver's answer, not a match of
/// names: a branch of another repository whose base has the pushed
/// branch's name is not stacked on it.
#[test]
fn a_branch_of_another_repository_is_not_announced() {
    let (project, mut changes) = project_with_feed();
    let a = project.branch("feat-a", "origin/main");
    let b = project.branch("feat-b", "origin/feat-a");
    let gadgets = project.attach("acme/gadgets", None);
    project.branch_on(&gadgets, "feat-g", "origin/feat-a", |_| {});
    published(&mut changes);

    assert_eq!(
        announce_branches_stacked_on(&project.store, &a.id),
        vec![b.id.clone()]
    );
    assert_eq!(published(&mut changes), vec![branch_change(&project, &b)]);
}

// =============================================================================
// What the announced card then reads
// =============================================================================

/// `feat-a` pushed, and `feat-b` stacked on it and pushed, each in a
/// worktree of one clone and in the store.
struct Pushed {
    project: StackProject,
    changes: Receiver<StoreChange>,
    worktrees: StackWorktrees,
    parent: Branch,
    child: Branch,
}

fn pushed_stack() -> Pushed {
    let worktrees = StackWorktrees::new();
    let (project, changes) = project_with_feed();
    let attach = |branch: &Branch, path: &std::path::Path| {
        project
            .store
            .create_workdir(
                &Workdir::new(&project.project.id, path.to_str().unwrap()).with_branch(&branch.id),
            )
            .unwrap();
    };

    let parent_dir = worktrees.branch("feat-a", "main");
    worktrees.push("feat-a", &[]);
    let parent = project.branch("feat-a", "origin/main");
    attach(&parent, &parent_dir);

    let child_dir = worktrees.branch("feat-b", "feat-a");
    worktrees.push("feat-b", &[]);
    let child = project.branch("feat-b", "origin/feat-a");
    attach(&child, &child_dir);

    let mut pushed = Pushed {
        project,
        changes,
        worktrees,
        parent,
        child,
    };
    published(&mut pushed.changes);
    pushed
}

impl Pushed {
    /// The stack flags a load of `feat-b`'s card comes back with. It is
    /// the timeline the card asks for on `branch-changed`, which reads the
    /// clone as it is and fetches nothing.
    fn child_flags(&self) -> crate::git::StackGitState {
        build_branch_timeline_public(&self.project.store, &self.child.id)
            .unwrap()
            .git_state
            .expect("a branch with a worktree has a git state")
            .stack
    }

    /// What a completed push of `feat-a` does: the announcement, and the
    /// ids of the branches a client is then told to read again.
    fn after_push_of_parent(&mut self) -> Vec<String> {
        announce_branches_stacked_on(&self.project.store, &self.parent.id);
        published(&mut self.changes)
            .into_iter()
            .map(|change| match change {
                StoreChange::Branch { branch_id, .. } => branch_id,
                other => panic!("unexpected change {other:?}"),
            })
            .collect()
    }
}

/// The defect's first half: the parent gains a commit and is pushed from
/// its own worktree. The child's worktree needs no fetch to see where the
/// parent now is on origin, so the state was right all along. Its card is
/// told to read again, and the read says "behind parent".
#[test]
fn a_push_of_the_parent_has_the_child_read_as_behind_it() {
    let mut pushed = pushed_stack();
    assert!(!pushed.child_flags().needs_restack);

    pushed.worktrees.commit("feat-a", "feat-a 2");
    pushed.worktrees.push("feat-a", &[]);

    assert_eq!(pushed.after_push_of_parent(), vec![pushed.child.id.clone()]);
    let flags = pushed.child_flags();
    assert!(flags.needs_restack, "{flags:?}");
    assert!(!flags.parent_rewritten, "{flags:?}");
}

/// The second half: the parent is rewritten and force-pushed, as "Rebase
/// and force push" and a restack leave it. The child's card is told to
/// read again, and the read says "parent rewritten", with the commit of
/// the parent's that the child still carries.
#[test]
fn a_force_push_of_the_parent_has_the_child_read_as_on_a_rewritten_parent() {
    let mut pushed = pushed_stack();
    assert!(!pushed.child_flags().parent_rewritten);

    std::fs::write(
        pushed.worktrees.path("feat-a").join("feat-a.txt"),
        "amended\n",
    )
    .unwrap();
    pushed.worktrees.git(
        "feat-a",
        &["commit", "-a", "--amend", "-m", "feat-a 1, amended"],
    );
    pushed.worktrees.push("feat-a", &["--force-with-lease"]);

    assert_eq!(pushed.after_push_of_parent(), vec![pushed.child.id.clone()]);
    let flags = pushed.child_flags();
    assert!(flags.needs_restack, "{flags:?}");
    assert!(flags.parent_rewritten, "{flags:?}");
    assert_eq!(
        flags.parent_commits.as_ref().map(|commits| commits.count),
        Some(1),
        "{flags:?}"
    );
}
