use super::*;
use crate::store::{Branch, Project, ProjectRepo, RepoBadge};
use crate::test_utils::default_branch_checkout::worktree_with_default_branch;

const REPO: &str = "org/app";

/// A project with `org/app` attached as its primary repository, and the
/// repository's default branch stored as `main`.
fn project_with_repo(store: &Store) -> (Project, ProjectRepo) {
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
            default_branch: Some("main".to_string()),
        })
        .unwrap();
    (project, repo)
}

fn branch_on(
    store: &Store,
    repo: &ProjectRepo,
    name: &str,
    base_branch: &str,
    created_at: i64,
) -> Branch {
    write_branch(store, repo, name, base_branch, created_at, None)
}

/// A branch with its pull request as GitHub last reported it.
fn branch_with_pr(
    store: &Store,
    repo: &ProjectRepo,
    (name, base_branch, created_at): (&str, &str, i64),
    (number, state, head_sha): (u64, &str, Option<&str>),
) -> Branch {
    let pr = Some((number, state, head_sha));
    write_branch(store, repo, name, base_branch, created_at, pr)
}

fn write_branch(
    store: &Store,
    repo: &ProjectRepo,
    name: &str,
    base_branch: &str,
    created_at: i64,
    pr: Option<(u64, &str, Option<&str>)>,
) -> Branch {
    let mut branch = Branch::new(&repo.project_id, name, base_branch);
    branch.project_repo_id = Some(repo.id.clone());
    branch.created_at = created_at;
    if let Some((number, state, head_sha)) = pr {
        branch.pr_number = Some(number);
        branch.pr_state = Some(state.to_string());
        branch.pr_head_sha = head_sha.map(str::to_string);
    }
    store.create_branch(&branch).unwrap();
    branch
}

fn sha(seed: char) -> String {
    seed.to_string().repeat(40)
}

fn merged_numbers(inputs: &StackFlagsInputs) -> Vec<u64> {
    inputs
        .merged_parents
        .iter()
        .map(|parent| parent.pr_number)
        .collect()
}

/// A branch on the default branch is not stacked. One on a project branch
/// is, and so is one on a branch the project does not have.
#[test]
fn a_branch_is_stacked_when_its_base_is_a_stack_parent() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let api = branch_on(&store, &repo, "api", "origin/main", 10);
    let ui = branch_on(&store, &repo, "ui", "origin/api", 20);
    let outside = branch_on(&store, &repo, "outside", "origin/release", 30);
    // A branch on a base the project lacks is stacked once a checkout
    // confirms the stored default branch, as the branch list reports it.
    assert!(
        !ProjectStackFlags::read(&store, &project.id)
            .inputs_for(&outside.id)
            .stacked
    );
    let _checkout = worktree_with_default_branch(&store, &api, "main");

    let flags = ProjectStackFlags::read(&store, &project.id);

    assert_eq!(flags.inputs_for(&api.id), StackFlagsInputs::default());
    assert!(flags.inputs_for(&ui.id).stacked);
    assert!(flags.inputs_for(&outside.id).stacked);
    // One branch read on its own answers the same.
    assert_eq!(
        branch_stack_flags_inputs(&store, &ui),
        flags.inputs_for(&ui.id)
    );
}

/// Until the repository's default branch is stored, a base the project
/// lacks is not known to be a stack parent, as the branch list reports it.
#[test]
fn a_base_outside_the_project_is_not_stacked_while_the_default_branch_is_unknown() {
    let store = Store::in_memory().unwrap();
    let project = Project::new(REPO);
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, REPO, None).primary();
    store.create_project_repo(&repo, "first").unwrap();
    let outside = branch_on(&store, &repo, "outside", "origin/release", 10);

    assert!(!branch_stack_flags_inputs(&store, &outside).stacked);
}

/// The merged heads a branch is asked about are the other branches of its
/// repository whose pull request is merged and has a known head.
#[test]
fn merged_parents_are_the_repositorys_other_merged_pull_request_heads() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let main = "origin/main";
    let api = branch_with_pr(
        &store,
        &repo,
        ("api", main, 10),
        (101, "MERGED", Some(&sha('a'))),
    );
    let ui = branch_on(&store, &repo, "ui", main, 20);
    branch_with_pr(
        &store,
        &repo,
        ("open", main, 30),
        (103, "OPEN", Some(&sha('c'))),
    );
    branch_with_pr(
        &store,
        &repo,
        ("closed", main, 40),
        (104, "CLOSED", Some(&sha('d'))),
    );
    branch_with_pr(&store, &repo, ("headless", main, 50), (105, "MERGED", None));

    // Another repository's merged branch is another git repository.
    let other_repo = ProjectRepo::new(&project.id, "org/other", None);
    store.create_project_repo(&other_repo, "other").unwrap();
    let elsewhere = branch_with_pr(
        &store,
        &other_repo,
        ("elsewhere", main, 60),
        (7, "MERGED", Some(&sha('e'))),
    );

    let flags = ProjectStackFlags::read(&store, &project.id);

    let ui_inputs = flags.inputs_for(&ui.id);
    assert!(!ui_inputs.stacked, "retargeted onto the default branch");
    assert_eq!(
        ui_inputs.merged_parents,
        [MergedParentHead {
            pr_number: 101,
            branch_name: "api".to_string(),
            head_sha: sha('a'),
        }]
    );
    // The merged branch is not asked about its own head.
    assert!(flags.inputs_for(&api.id).merged_parents.is_empty());
    assert!(flags.inputs_for(&elsewhere.id).merged_parents.is_empty());
}

/// Two subpaths of one repository are one git repository, compared without
/// case, so a merged branch under one is asked about under the other.
#[test]
fn a_merged_branch_under_another_subpath_of_the_repository_counts() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let docs_repo = ProjectRepo::new(&project.id, "Org/App", Some("docs".to_string()));
    store.create_project_repo(&docs_repo, "docs").unwrap();
    branch_with_pr(
        &store,
        &repo,
        ("api", "origin/main", 10),
        (101, "MERGED", Some(&sha('a'))),
    );
    let docs = branch_on(&store, &docs_repo, "docs", "origin/main", 20);

    let inputs = branch_stack_flags_inputs(&store, &docs);

    assert_eq!(merged_numbers(&inputs), [101]);
}

/// A merged branch that was stacked on this one, directly or through
/// another branch, was merged into it. Its head is on this branch by design
/// and is not a parent's. Nor is the head of the branch a branch is still
/// based on: that pull request went into another branch, and its commits
/// are under this branch's base.
#[test]
fn a_merged_branch_stacked_on_this_one_is_not_a_merged_parent() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let api = branch_on(&store, &repo, "api", "origin/main", 10);
    let ui = branch_with_pr(
        &store,
        &repo,
        ("ui", "origin/api", 20),
        (102, "MERGED", Some(&sha('b'))),
    );
    let tests = branch_with_pr(
        &store,
        &repo,
        ("tests", "origin/ui", 30),
        (103, "MERGED", Some(&sha('c'))),
    );

    let flags = ProjectStackFlags::read(&store, &project.id);

    assert!(flags.inputs_for(&api.id).merged_parents.is_empty());
    // `tests` was merged into `ui`, and `ui` is under `tests`.
    assert!(flags.inputs_for(&ui.id).merged_parents.is_empty());
    // `ui` was merged into `api`, and `tests` is still based on `ui`.
    assert!(flags.inputs_for(&tests.id).merged_parents.is_empty());
}

/// A merged head is a parent's only when its pull request went into the
/// branch this one is based on: the merged branch's stored base is this
/// branch's base, in either spelling. That is the parent that was
/// squash-merged, after which this branch was retargeted onto its base.
#[test]
fn a_merged_head_counts_only_when_it_was_merged_into_this_branchs_base() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    // Merged into `main`, stored without `origin/`.
    branch_with_pr(
        &store,
        &repo,
        ("api", "main", 10),
        (101, "MERGED", Some(&sha('a'))),
    );
    // Merged into `release`.
    branch_with_pr(
        &store,
        &repo,
        ("hotfix", "origin/release", 20),
        (102, "MERGED", Some(&sha('b'))),
    );
    // Merged into `mid`, a branch the project does not have.
    branch_with_pr(
        &store,
        &repo,
        ("leaf", "origin/mid", 30),
        (103, "MERGED", Some(&sha('c'))),
    );
    let on_main = branch_on(&store, &repo, "on-main", "origin/main", 40);
    let on_release = branch_on(&store, &repo, "on-release", "origin/release", 50);
    let on_api = branch_on(&store, &repo, "on-api", "origin/api", 60);

    let flags = ProjectStackFlags::read(&store, &project.id);

    assert_eq!(merged_numbers(&flags.inputs_for(&on_main.id)), [101]);
    assert_eq!(merged_numbers(&flags.inputs_for(&on_release.id)), [102]);
    // Still based on the merged `api`: nothing was merged into `api`.
    assert!(flags.inputs_for(&on_api.id).merged_parents.is_empty());
}

/// `main` <- `p` <- `q` <- `c`, all in the project. `q` is merged into
/// `p`, then `p` into `main`, and `c` ends up on `main`. `q`'s stored base
/// is still `origin/p`, the branch its pull request went into. Its commits
/// reached `main` with `p`'s pull request, so its head is asked about for
/// `c`. Only that head is in `c`'s history: `p`'s is the commit `q`'s
/// merge made on `p`. Judged by its own base alone, `q` was left out, and
/// `c` was restacked and squashed as a branch with no parent's commits.
#[test]
fn a_head_merged_into_a_merged_parent_counts_for_a_branch_on_that_parents_base() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    branch_with_pr(
        &store,
        &repo,
        ("p", "origin/main", 10),
        (1, "MERGED", Some(&sha('a'))),
    );
    branch_with_pr(
        &store,
        &repo,
        ("q", "origin/p", 20),
        (2, "MERGED", Some(&sha('b'))),
    );
    // A third level: merged into `q`, so into `p`, so into `main`.
    branch_with_pr(
        &store,
        &repo,
        ("r", "q", 30),
        (3, "MERGED", Some(&sha('c'))),
    );
    let c = branch_on(&store, &repo, "c", "origin/main", 40);
    let on_release = branch_on(&store, &repo, "on-release", "origin/release", 50);

    let flags = ProjectStackFlags::read(&store, &project.id);

    // Newest first.
    assert_eq!(merged_numbers(&flags.inputs_for(&c.id)), [3, 2, 1]);
    assert!(!flags.inputs_for(&c.id).stacked);
    // None of them reached `release`.
    assert!(flags.inputs_for(&on_release.id).merged_parents.is_empty());
}

/// The way from a merged branch to this branch's base goes through merged
/// pull requests only. `q` was merged into `p`, and `p` is not merged: what
/// `q` brought is in `p` and not in `main`, so it is no parent's commits to
/// a branch on `main`. The same holds once `p` is closed.
#[test]
fn a_head_merged_into_a_parent_that_is_not_merged_does_not_count() {
    for parent_state in ["OPEN", "CLOSED"] {
        let store = Store::in_memory().unwrap();
        let (project, repo) = project_with_repo(&store);
        branch_with_pr(
            &store,
            &repo,
            ("p", "origin/main", 10),
            (1, parent_state, Some(&sha('a'))),
        );
        branch_with_pr(
            &store,
            &repo,
            ("q", "origin/p", 20),
            (2, "MERGED", Some(&sha('b'))),
        );
        let c = branch_on(&store, &repo, "c", "origin/main", 30);
        // A branch on `p` is asked: `q` went into its base.
        let on_p = branch_on(&store, &repo, "on-p", "origin/p", 40);

        let flags = ProjectStackFlags::read(&store, &project.id);

        assert_eq!(
            flags.inputs_for(&c.id),
            StackFlagsInputs::default(),
            "{parent_state}"
        );
        assert_eq!(merged_numbers(&flags.inputs_for(&on_p.id)), [2]);
    }
}

/// The way also stops at a branch the project does not have, however the
/// branches under it were merged: `x` went into `y`, the project has no
/// `y`, and nothing says where `y` went. And a merged parent need not have
/// a known head to be passed through.
#[test]
fn the_way_to_the_base_stops_at_a_branch_the_project_lacks() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    // `w` went into `x`, `x` into `y`, which the project lacks.
    branch_with_pr(
        &store,
        &repo,
        ("x", "origin/y", 10),
        (3, "MERGED", Some(&sha('c'))),
    );
    branch_with_pr(
        &store,
        &repo,
        ("w", "origin/x", 20),
        (4, "MERGED", Some(&sha('d'))),
    );
    // `q` went into `p`, whose merged pull request has no head recorded.
    branch_with_pr(&store, &repo, ("p", "origin/main", 30), (1, "MERGED", None));
    branch_with_pr(
        &store,
        &repo,
        ("q", "origin/p", 40),
        (2, "MERGED", Some(&sha('b'))),
    );
    let a = branch_on(&store, &repo, "a", "origin/main", 50);

    let inputs = ProjectStackFlags::read(&store, &project.id).inputs_for(&a.id);

    assert_eq!(merged_numbers(&inputs), [2]);
}

/// A pull request that reached this branch by way of this branch is its
/// own work, whatever happened to the branch since. `q` was merged into
/// `p`, and `p` is merged: `q` went into `main` through `p`, which is `p`'s
/// base. `q` is stacked on `p`, so `p` is not asked about it.
#[test]
fn a_head_that_went_through_this_branch_is_not_its_parents() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let p = branch_with_pr(
        &store,
        &repo,
        ("p", "origin/main", 10),
        (1, "MERGED", Some(&sha('a'))),
    );
    branch_with_pr(
        &store,
        &repo,
        ("q", "origin/p", 20),
        (2, "MERGED", Some(&sha('b'))),
    );

    let flags = ProjectStackFlags::read(&store, &project.id);

    assert!(flags.inputs_for(&p.id).merged_parents.is_empty());
}

/// Merged branches based on each other end the walk. The store's links
/// have no loop, since the resolver takes one edge out; links that do loop
/// end it as well.
#[test]
fn merged_branches_based_on_each_other_end_the_walk() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let p = branch_with_pr(
        &store,
        &repo,
        ("p", "origin/q", 10),
        (1, "MERGED", Some(&sha('a'))),
    );
    let q = branch_with_pr(
        &store,
        &repo,
        ("q", "origin/p", 20),
        (2, "MERGED", Some(&sha('b'))),
    );
    let c = branch_on(&store, &repo, "c", "origin/main", 30);

    let mut flags = ProjectStackFlags::read(&store, &project.id);
    assert!(flags.inputs_for(&c.id).merged_parents.is_empty());

    // The same branches under links that go round.
    for (branch, parent) in [(&p, &q), (&q, &p)] {
        flags
            .links
            .get_mut(&branch.id)
            .expect("a link for every branch")
            .parent_branch_id = Some(parent.id.clone());
    }
    assert!(!flags.went_into(&p.id, "main"));
    assert!(!flags.went_into(&q.id, "main"));
    assert!(flags.inputs_for(&c.id).merged_parents.is_empty());
    // A base on the loop is still found.
    assert!(flags.went_into(&p.id, "p"));
}

/// The repository's default branch attached as a branch is its own base,
/// so a pull request merged into it has the base it has. Such a branch is
/// nobody's parent, so the links do not say the merged branch was stacked
/// on it. It is asked about no merged head all the same: a Rebase of
/// `main` would otherwise leave behind the commits that were merged into
/// it, as a parent's.
#[test]
fn a_branch_merged_into_a_branch_that_is_its_own_base_is_not_a_merged_parent() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let main = branch_on(&store, &repo, "main", "origin/main", 10);
    branch_with_pr(
        &store,
        &repo,
        ("feat", "origin/main", 20),
        (101, "MERGED", Some(&sha('a'))),
    );
    let other = branch_on(&store, &repo, "other", "origin/main", 30);

    let flags = ProjectStackFlags::read(&store, &project.id);

    assert_eq!(flags.inputs_for(&main.id), StackFlagsInputs::default());
    // A sibling on `main` is still asked: `feat` may have been its parent.
    assert_eq!(merged_numbers(&flags.inputs_for(&other.id)), [101]);
    // Neither is stacked: `main` is no stack parent.
    assert!(!flags.inputs_for(&other.id).stacked);
}

/// The cap counts the heads that could be a parent's, so merged branches
/// with another base do not push them out.
#[test]
fn merged_branches_with_another_base_do_not_use_up_the_cap() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let current = branch_on(&store, &repo, "current", "origin/main", 1);
    branch_with_pr(
        &store,
        &repo,
        ("parent", "origin/main", 2),
        (500, "MERGED", Some(&sha('f'))),
    );
    for number in 1..=MAX_MERGED_PARENTS as u64 {
        branch_with_pr(
            &store,
            &repo,
            (
                &format!("elsewhere-{number}"),
                "origin/release",
                100 + number as i64,
            ),
            (number, "MERGED", Some(&format!("{number:040x}"))),
        );
    }

    let inputs = ProjectStackFlags::read(&store, &project.id).inputs_for(&current.id);

    assert_eq!(merged_numbers(&inputs), [500]);
}

/// The newest merged branches are kept when a project holds more than one
/// build asks about.
#[test]
fn the_merged_heads_are_capped_newest_first() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let current = branch_on(&store, &repo, "current", "origin/main", 1);
    let total = MAX_MERGED_PARENTS as u64 + 3;
    for number in 1..=total {
        branch_with_pr(
            &store,
            &repo,
            (
                &format!("merged-{number}"),
                "origin/main",
                100 + number as i64,
            ),
            (number, "MERGED", Some(&format!("{number:040x}"))),
        );
    }

    let inputs = ProjectStackFlags::read(&store, &project.id).inputs_for(&current.id);

    let expected: Vec<u64> = (4..=total).rev().collect();
    assert_eq!(merged_numbers(&inputs), expected);
}

/// A branch the project does not list, and a project that does not exist,
/// ask for no flags.
#[test]
fn an_unknown_branch_or_project_asks_for_nothing() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    branch_on(&store, &repo, "api", "origin/main", 10);

    let flags = ProjectStackFlags::read(&store, &project.id);
    assert_eq!(
        flags.inputs_for("no-such-branch"),
        StackFlagsInputs::default()
    );

    let nowhere = ProjectStackFlags::read(&store, "no-such-project");
    assert_eq!(nowhere.inputs_for("api"), StackFlagsInputs::default());
}
