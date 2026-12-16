use super::*;
use crate::branches::project_branches_with_workdirs;
use crate::stack::StackLink;
use crate::store::{Branch, Project, ProjectRepo, RepoBadge, Store};
use crate::test_utils::default_branch_checkout::{
    checkout_with_default_branch, use_as_worktree, worktree_with_default_branch,
};
use crate::test_utils::TempGitRepo;
use std::collections::HashMap;

const REPO: &str = "org/app";

/// A project with `org/app` attached, and `stored_default` on the
/// repository's badge.
fn project_storing(store: &Store, stored_default: Option<&str>) -> (Project, ProjectRepo) {
    let project = Project::new(REPO);
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, REPO, None).primary();
    store.create_project_repo(&repo, "first").unwrap();
    store
        .create_repo_badge(&RepoBadge {
            github_repo: REPO.to_string(),
            subpath: String::new(),
            short_name: "app".to_string(),
            hue: 0.0,
            created_at: 0,
            pinned: false,
            pin_sort_order: None,
            default_branch: stored_default.map(str::to_string),
        })
        .unwrap();
    (project, repo)
}

fn branch_on(store: &Store, repo: &ProjectRepo, name: &str, base: &str, created_at: i64) -> Branch {
    let mut branch = Branch::new(&repo.project_id, name, base).with_project_repo(&repo.id);
    branch.created_at = created_at;
    store.create_branch(&branch).unwrap();
    branch
}

/// The project's links as the branch list computes them.
fn links(store: &Store, project: &Project) -> HashMap<String, StackLink> {
    project_branches_with_workdirs(store, &project.id)
        .unwrap()
        .into_iter()
        .map(|branch| (branch.id, branch.stack.expect("a link on every branch")))
        .collect()
}

fn input(name: &str, base_branch: &str) -> StackBranch {
    StackBranch {
        id: name.to_string(),
        created_at: 0,
        base_branch: base_branch.to_string(),
        github_repo: Some(REPO.to_string()),
        origin_name: name.to_string(),
        fork_headed: false,
    }
}

fn stored(default_branch: &str) -> DefaultBranches {
    let mut stored = DefaultBranches::default();
    stored.insert(REPO, default_branch);
    stored
}

/// The review's case. The repository's default branch is `develop`, but it
/// was first seen offline, so detection fell back and `main` is stored.
/// A branch on `develop` was then reported as stacked on a branch the
/// project does not have, to the user and to agents. The checkout says
/// `develop`, so the stored `main` is not taken, and the branch is a root.
#[test]
fn a_fallback_default_branch_does_not_make_the_real_one_an_outside_base() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_storing(&store, Some("main"));
    let feature = branch_on(&store, &repo, "feature", "origin/develop", 10);
    let _checkout = worktree_with_default_branch(&store, &feature, "develop");

    let link = &links(&store, &project)[&feature.id];

    assert_eq!(link.external_base, None);
    assert_eq!(link.parent_branch_id, None);
    assert_eq!(link.depth, 0);
}

/// The mirror of it. The default branch was `master` when the clone was
/// made and is `main` now, which is what is stored: origin was asked after
/// the rename. Nothing refreshes the clone's `origin/HEAD`, so it still
/// says `master`, and the clone has both branches. Going by the checkout,
/// every branch on `main` was stacked on a branch the project does not
/// have, as soon as one branch made the read.
#[test]
fn a_stale_origin_head_does_not_make_the_stored_default_branch_an_outside_base() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_storing(&store, Some("main"));
    let feature = branch_on(&store, &repo, "feature", "origin/main", 10);
    // On a base the project lacks, which is what makes the read.
    let outside = branch_on(&store, &repo, "outside", "origin/release", 20);
    let checkout = worktree_with_default_branch(&store, &feature, "master");
    checkout.run_git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    assert_eq!(
        crate::git::origin_head_branch(checkout.path()).as_deref(),
        Some("master"),
        "the checkout does say master"
    );

    let links = links(&store, &project);

    assert_eq!(links[&feature.id].external_base, None);
    assert_eq!(links[&feature.id].parent_branch_id, None);
    // The two disagree, so no default branch is known and no base is
    // reported as outside the project.
    assert_eq!(links[&outside.id].external_base, None);

    // Once the checkout's `origin/HEAD` is refreshed they agree, and the
    // base the project lacks is reported.
    checkout.run_git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    let links = self::links(&store, &project);
    assert_eq!(links[&feature.id].external_base, None);
    assert_eq!(links[&outside.id].external_base.as_deref(), Some("release"));
}

/// A stored default branch and a checkout that disagree confirm neither:
/// the checkout's is not taken over the stored one, nor the stored one
/// over the checkout's. No branch has an outside base, whichever of the
/// two its base is.
#[test]
fn a_checkout_that_disagrees_with_the_stored_default_branch_confirms_neither() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_storing(&store, Some("main"));
    let on_develop = branch_on(&store, &repo, "on-develop", "origin/develop", 10);
    let on_main = branch_on(&store, &repo, "on-main", "origin/main", 20);
    let on_release = branch_on(&store, &repo, "on-release", "origin/release", 30);
    let _checkout = worktree_with_default_branch(&store, &on_develop, "develop");

    let links = links(&store, &project);

    for branch in [&on_develop, &on_main, &on_release] {
        assert_eq!(
            links[&branch.id].external_base, None,
            "{}",
            branch.branch_name
        );
    }
}

/// A stored default branch that no checkout confirms is not known. A
/// remote project has no local checkout, and neither has a branch whose
/// worktree is still to be made or was removed from disk.
#[test]
fn a_stored_default_branch_with_no_local_checkout_reports_no_outside_base() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_storing(&store, Some("main"));
    let no_worktree = branch_on(&store, &repo, "no-worktree", "origin/release", 10);
    assert_eq!(links(&store, &project)[&no_worktree.id].external_base, None);

    // A worktree row whose directory is gone.
    let gone = {
        let checkout = checkout_with_default_branch("main");
        use_as_worktree(&store, &no_worktree, &checkout);
        checkout.path().to_path_buf()
    };
    assert!(!gone.exists());
    assert_eq!(links(&store, &project)[&no_worktree.id].external_base, None);

    // A remote branch's worktree path is in its workspace. A directory of
    // that path on this disk is not the branch's checkout and is not read.
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_storing(&store, Some("main"));
    let mut remote = Branch::new_remote(&project.id, "remote", "origin/release", "ws")
        .with_project_repo(&repo.id);
    remote.created_at = 10;
    store.create_branch(&remote).unwrap();
    let _checkout = worktree_with_default_branch(&store, &remote, "main");
    assert_eq!(links(&store, &project)[&remote.id].external_base, None);
}

/// A checkout with no `origin/HEAD` cannot say, even when it has an
/// `origin/main`: that is the guess detection falls back on.
#[test]
fn a_checkout_with_no_origin_head_confirms_nothing() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_storing(&store, Some("main"));
    let feature = branch_on(&store, &repo, "feature", "origin/release", 10);
    let checkout = TempGitRepo::new();
    checkout.write_file("a.txt", "one\n");
    checkout.commit("first");
    checkout.run_git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    use_as_worktree(&store, &feature, &checkout);

    assert_eq!(links(&store, &project)[&feature.id].external_base, None);

    // Once the checkout has it, the base is an outside parent.
    checkout.run_git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    assert_eq!(
        links(&store, &project)[&feature.id]
            .external_base
            .as_deref(),
        Some("release")
    );
}

/// A confirmed default branch still reports an outside base, and any
/// worktree of the repository in the project answers for all its branches:
/// they are worktrees of one clone.
#[test]
fn a_confirmed_default_branch_reports_an_outside_base_for_every_branch_of_the_repository() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_storing(&store, Some("main"));
    let root = branch_on(&store, &repo, "root", "origin/main", 10);
    let outside = branch_on(&store, &repo, "outside", "origin/release", 20);
    // Only the root has a worktree so far.
    let _checkout = worktree_with_default_branch(&store, &root, "main");

    let links = links(&store, &project);

    assert_eq!(links[&root.id].external_base, None);
    assert_eq!(links[&outside.id].external_base.as_deref(), Some("release"));
}

/// Nothing is stored: nothing is asked, and nothing is known, as before.
#[test]
fn no_stored_default_branch_is_not_looked_up() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_storing(&store, None);
    let feature = branch_on(&store, &repo, "feature", "origin/release", 10);
    let _checkout = worktree_with_default_branch(&store, &feature, "main");

    assert_eq!(links(&store, &project)[&feature.id].external_base, None);
}

/// The checkout is read only when the resolver would use the answer. The
/// usual project, whose branches are based on the stored default branch or
/// on each other, asks nothing.
#[test]
fn the_default_branch_is_read_only_where_the_resolver_uses_it() {
    let reads = |inputs: &[StackBranch]| -> Vec<String> {
        (0..inputs.len())
            .filter(|&index| reads_default_branch(inputs, index, "main"))
            .map(|index| inputs[index].id.clone())
            .collect()
    };

    // Roots on the default branch, and a stack among them.
    assert!(reads(&[
        input("api", "origin/main"),
        input("ui", "main"),
        input("on-api", "origin/api"),
    ])
    .is_empty());
    // The default branch attached as a branch is its own base.
    assert!(reads(&[input("main", "origin/main"), input("api", "main")]).is_empty());
    // A long-lived branch that is its own base, and a branch on it.
    assert!(reads(&[input("develop", "origin/develop"), input("api", "develop")]).is_empty());

    // A base the project does not have, unless it is the stored default.
    assert_eq!(
        reads(&[input("api", "main"), input("outside", "origin/release")]),
        ["outside"]
    );
    // A fork-headed branch of the base's name is not the base.
    let mut fork = input("release", "main");
    fork.fork_headed = true;
    assert_eq!(
        reads(&[fork, input("outside", "origin/release")]),
        ["outside"]
    );
    // The default branch under another base, with a branch based on it:
    // whether it is a parent depends on its being the default branch.
    assert_eq!(
        reads(&[input("main", "origin/api"), input("api", "main")]),
        ["main"]
    );
    // A branch of another repository does not make a base a project
    // branch.
    let mut elsewhere = input("release", "main");
    elsewhere.github_repo = Some("org/other".to_string());
    assert_eq!(
        reads(&[elsewhere, input("outside", "origin/release")]),
        ["outside"]
    );
}

/// The two halves together, over inputs: the stored default branch selects
/// the repositories, and it is passed on only when a checkout says the
/// same.
#[test]
fn only_a_default_branch_the_checkout_agrees_with_is_passed_to_the_resolver() {
    let store = Store::in_memory().unwrap();
    let (_, repo) = project_storing(&store, Some("main"));
    let outside = branch_on(&store, &repo, "outside", "origin/release", 10);
    let inputs = [input("outside", "origin/release")];
    let listed_in = |checkout: &TempGitRepo| {
        [(
            outside.clone(),
            Some(checkout.path().to_str().unwrap().to_string()),
        )]
    };

    let none = confirmed_default_branches(&inputs, &[(outside.clone(), None)], &stored("main"));
    assert!(!none.contains(REPO));

    let agrees = checkout_with_default_branch("main");
    let confirmed = confirmed_default_branches(&inputs, &listed_in(&agrees), &stored("main"));
    assert_eq!(confirmed.get(REPO), Some("main"));
    // Either spelling of the stored one.
    let confirmed =
        confirmed_default_branches(&inputs, &listed_in(&agrees), &stored("origin/main"));
    assert_eq!(confirmed.get(REPO), Some("main"));

    // A checkout that says another branch confirms neither.
    let differs = checkout_with_default_branch("trunk");
    let neither = confirmed_default_branches(&inputs, &listed_in(&differs), &stored("main"));
    assert!(!neither.contains(REPO));

    // A repository with nothing stored is not asked about.
    let unasked =
        confirmed_default_branches(&inputs, &listed_in(&agrees), &DefaultBranches::default());
    assert!(!unasked.contains(REPO));
}
