//! The unpushed-parent refusal against scratch repositories: a bare origin
//! and the clone the parent branch is checked out in, attached to an
//! in-memory store as the parent's worktree.

use std::cell::Cell;

use super::super::{add_project_branch_with, AddProjectBranchRequest};
use super::*;
use crate::store;
use crate::test_utils::stack_repos::{clone_of, commit};
use crate::test_utils::{run_git_in, TempDir, TempGitRepo};

/// A project with `acme/widgets` on the branch `feat-a`, whose worktree is
/// a clone of a scratch origin. `feat-a` is one commit above `main` there.
struct Widgets {
    store: Store,
    project: store::Project,
    repo: store::ProjectRepo,
    parent: store::Branch,
    worktree: TempDir,
    _origin: TempDir,
}

/// `feat-a` as it is on origin: pushed, with nothing local on top.
fn pushed_parent() -> Widgets {
    let widgets = parent_named("feat-a", |branch| branch);
    widgets.git(&["push", "origin", "feat-a"]);
    widgets
}

/// The fixture before `feat-a` is pushed. `prepare` finishes the parent's
/// row before it is written.
fn parent_named(name: &str, prepare: impl FnOnce(store::Branch) -> store::Branch) -> Widgets {
    let seed = TempGitRepo::new();
    seed.write_file("base.txt", "base\n");
    seed.commit("base");
    let origin = TempDir::new("on-top-origin");
    run_git_in(
        seed.path(),
        &["clone", "--bare", ".", origin.path().to_str().unwrap()],
    );
    let worktree = clone_of(origin.path(), "on-top-parent");
    run_git_in(worktree.path(), &["checkout", "-b", name]);
    commit(worktree.path(), "a.txt", "a 1");

    let store = Store::in_memory().unwrap();
    let project = store::Project::named("Widget fixes");
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "acme/widgets", None).primary();
    store.create_project_repo(&repo, name).unwrap();
    let parent =
        prepare(store::Branch::new(&project.id, name, "origin/main").with_project_repo(&repo.id));
    store.create_branch(&parent).unwrap();
    store
        .create_workdir(
            &store::Workdir::new(&project.id, worktree.path().to_str().unwrap())
                .with_branch(&parent.id),
        )
        .unwrap();
    Widgets {
        store,
        project,
        repo,
        parent,
        worktree,
        _origin: origin,
    }
}

impl Widgets {
    fn git(&self, args: &[&str]) -> String {
        run_git_in(self.worktree.path(), args)
    }

    fn check(&self, branch_name: &str, base: &str) -> Result<(), String> {
        refuse_unpushed_parent(
            &self.store,
            &self.project.id,
            &NewBranch {
                github_repo: "acme/widgets",
                branch_name,
                base,
            },
        )
    }

    /// The whole add, with GitHub and the setup stood in for. Returns the
    /// add's answer and whether a setup was started.
    fn add(&self, request: AddProjectBranchRequest) -> (Result<store::Branch, String>, bool) {
        let set_up = Cell::new(false);
        let added = add_project_branch_with(
            &self.store,
            &self.project.id,
            request,
            &|given, _| format!("origin/{}", given.expect("the tests name a base")),
            |_| set_up.set(true),
        );
        (added, set_up.get())
    }

    fn on_top(&self, branch: &str) -> AddProjectBranchRequest {
        AddProjectBranchRequest {
            project_repo_id: self.repo.id.clone(),
            branch_name: branch.to_string(),
            default_branch: Some("feat-a".to_string()),
            ..Default::default()
        }
    }

    fn branch_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .store
            .list_branches_for_project(&self.project.id)
            .unwrap()
            .into_iter()
            .map(|branch| branch.branch_name)
            .collect();
        names.sort();
        names
    }
}

const PUSH_FIRST: &str = "Push 'feat-a' first: it has commits that are not on origin, and a \
                          branch on top of it starts from origin/feat-a. No branch was added.";

#[test]
fn a_branch_is_added_on_top_of_a_pushed_parent() {
    let widgets = pushed_parent();

    let (added, set_up) = widgets.add(widgets.on_top("feat-b"));

    let added = added.expect("a pushed parent takes a branch on top");
    assert_eq!(added.base_branch, "origin/feat-a");
    assert!(set_up, "the new branch's setup is started");
    assert_eq!(widgets.branch_names(), ["feat-a", "feat-b"]);
}

#[test]
fn a_parent_with_a_commit_origin_lacks_is_refused_and_nothing_is_written() {
    let widgets = pushed_parent();
    commit(widgets.worktree.path(), "a-2.txt", "a 2");

    let (added, set_up) = widgets.add(widgets.on_top("feat-b"));

    assert_eq!(added.unwrap_err(), PUSH_FIRST);
    assert!(!set_up, "a refused add starts no setup");
    assert_eq!(widgets.branch_names(), ["feat-a"]);
}

#[test]
fn a_parent_that_was_never_pushed_is_refused() {
    let widgets = parent_named("feat-a", |branch| branch);

    let (added, set_up) = widgets.add(widgets.on_top("feat-b"));

    assert_eq!(added.unwrap_err(), PUSH_FIRST);
    assert!(!set_up);
    assert_eq!(widgets.branch_names(), ["feat-a"]);
}

#[test]
fn the_add_goes_through_once_the_parent_is_pushed() {
    let widgets = pushed_parent();
    commit(widgets.worktree.path(), "a-2.txt", "a 2");
    assert!(widgets.add(widgets.on_top("feat-b")).0.is_err());

    widgets.git(&["push", "origin", "feat-a"]);

    let (added, set_up) = widgets.add(widgets.on_top("feat-b"));
    assert!(added.is_ok(), "{added:?}");
    assert!(set_up);
}

/// Either spelling of the base names the parent.
#[test]
fn the_base_is_read_with_or_without_the_origin_prefix() {
    let widgets = pushed_parent();
    commit(widgets.worktree.path(), "a-2.txt", "a 2");

    assert_eq!(widgets.check("feat-b", "feat-a").unwrap_err(), PUSH_FIRST);
    assert_eq!(
        widgets.check("feat-b", "origin/feat-a").unwrap_err(),
        PUSH_FIRST
    );
}

/// A pull request's branch exists already, on the base GitHub has for it.
/// Importing it creates nothing on the parent.
#[test]
fn a_pull_request_is_imported_onto_an_unpushed_parent() {
    let widgets = pushed_parent();
    commit(widgets.worktree.path(), "a-2.txt", "a 2");

    let (added, set_up) = widgets.add(AddProjectBranchRequest {
        pr_number: Some(7),
        ..widgets.on_top("feat-b")
    });

    assert!(added.is_ok(), "{added:?}");
    assert!(set_up);
}

#[test]
fn a_base_that_is_no_branch_of_the_project_is_not_asked_about() {
    let widgets = parent_named("feat-a", |branch| branch);

    assert_eq!(widgets.check("feat-b", "origin/main"), Ok(()));
    assert_eq!(widgets.check("feat-b", "origin/elsewhere"), Ok(()));
}

/// A branch of the same name in another repository is another branch.
#[test]
fn a_namesake_in_another_repository_is_not_the_parent() {
    let widgets = parent_named("feat-a", |branch| branch);

    let checked = refuse_unpushed_parent(
        &widgets.store,
        &widgets.project.id,
        &NewBranch {
            github_repo: "acme/gadgets",
            branch_name: "feat-b",
            base: "feat-a",
        },
    );

    assert_eq!(checked, Ok(()));
}

/// The parent is found by its name on origin. A pull request imported as
/// `feat-a-2` pushes to `feat-a`, so `feat-a` is the base that names it,
/// and the refusal gives both names.
#[test]
fn a_de_duplicated_parent_is_found_by_its_name_on_origin() {
    let widgets = parent_named("feat-a-2", |branch| branch);
    widgets.git(&["push", "origin", "feat-a-2:feat-a"]);
    widgets.git(&["config", "branch.feat-a-2.remote", "origin"]);
    widgets.git(&["config", "branch.feat-a-2.merge", "refs/heads/feat-a"]);
    assert_eq!(widgets.check("feat-b", "feat-a"), Ok(()));

    commit(widgets.worktree.path(), "a-2.txt", "a 2");

    assert_eq!(
        widgets.check("feat-b", "feat-a").unwrap_err(),
        "Push 'feat-a-2' first: it has commits that are not on origin, and a branch on top \
         of it starts from origin/feat-a. No branch was added."
    );
    // Its local name is not a branch on origin, so it is no base.
    assert_eq!(widgets.check("feat-b", "feat-a-2"), Ok(()));
}

/// A merged parent's branch may be gone from origin. Pushing it again is
/// not the remedy, so the add is left to the setup's own check of the base.
#[test]
fn a_parent_whose_pull_request_is_merged_is_not_asked_to_push() {
    let widgets = parent_named("feat-a", |mut branch| {
        branch.pr_number = Some(12);
        branch.pr_state = Some("MERGED".to_string());
        branch
    });

    assert_eq!(widgets.check("feat-b", "feat-a"), Ok(()));
}

/// A parent with no worktree has nothing here to push from.
#[test]
fn a_parent_with_no_worktree_is_not_asked_about() {
    let store = Store::in_memory().unwrap();
    let project = store::Project::named("Widget fixes");
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "acme/widgets", None).primary();
    store.create_project_repo(&repo, "feat-a").unwrap();
    let parent =
        store::Branch::new(&project.id, "feat-a", "origin/main").with_project_repo(&repo.id);
    store.create_branch(&parent).unwrap();
    let new = NewBranch {
        github_repo: "acme/widgets",
        branch_name: "feat-b",
        base: "feat-a",
    };

    assert_eq!(refuse_unpushed_parent(&store, &project.id, &new), Ok(()));

    // Nor has one whose worktree is gone from disk.
    store
        .create_workdir(
            &store::Workdir::new(&project.id, "/nonexistent/staged-on-top-test/feat-a")
                .with_branch(&parent.id),
        )
        .unwrap();
    assert_eq!(refuse_unpushed_parent(&store, &project.id, &new), Ok(()));
}

/// The parent is the one the stack shows: of two candidates, the resolver's.
#[test]
fn the_parent_asked_about_is_the_one_the_stack_resolves() {
    let widgets = pushed_parent();
    let branches = listed_project_branches(&widgets.store, &widgets.project.id).unwrap();

    let parent = parent_of_new_branch(
        &widgets.store,
        &widgets.project.id,
        &branches,
        &NewBranch {
            github_repo: "ACME/Widgets",
            branch_name: "feat-b",
            base: "origin/feat-a",
        },
    )
    .unwrap();

    let (index, name_on_origin) = parent.expect("feat-a is the parent");
    assert_eq!(branches[index].0.id, widgets.parent.id);
    assert_eq!(name_on_origin, "feat-a");
}
