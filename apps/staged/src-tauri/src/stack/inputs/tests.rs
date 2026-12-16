use super::*;
use crate::branches::{project_branches_with_workdirs, to_branch_with_workdir};
use crate::project_commands::list_branches_by_project_impl;
use crate::store::{Branch, Project, ProjectRepo, RepoBadge, Workdir};
use crate::test_utils::default_branch_checkout::{
    checkout_with_default_branch, worktree_with_default_branch,
};

const REPO: &str = "org/app";

/// A project with `org/app` attached as its primary repository, and the
/// repository's default branch stored as `main`.
fn project_with_repo(store: &Store) -> (Project, ProjectRepo) {
    let project = Project::new(REPO);
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, REPO, None).primary();
    store.create_project_repo(&repo, "first").unwrap();
    badge(store, REPO, "", Some("main"));
    (project, repo)
}

fn badge(store: &Store, github_repo: &str, subpath: &str, default_branch: Option<&str>) {
    let taken = store.list_repo_badges().unwrap().len();
    store
        .create_repo_badge(&RepoBadge {
            github_repo: github_repo.to_string(),
            subpath: subpath.to_string(),
            short_name: format!("b{taken}"),
            hue: taken as f64,
            created_at: taken as i64,
            pinned: false,
            pin_sort_order: None,
            default_branch: default_branch.map(str::to_string),
        })
        .unwrap();
}

/// Write a branch on `repo`, created at `created_at`.
fn branch_on(
    store: &Store,
    repo: &ProjectRepo,
    name: &str,
    base_branch: &str,
    created_at: i64,
) -> Branch {
    let mut branch = Branch::new(&repo.project_id, name, base_branch);
    branch.project_repo_id = Some(repo.id.clone());
    branch.created_at = created_at;
    store.create_branch(&branch).unwrap();
    branch
}

/// The project's links as the branch list computes them.
fn links(store: &Store, project: &Project) -> HashMap<String, StackLink> {
    project_branches_with_workdirs(store, &project.id)
        .unwrap()
        .into_iter()
        .map(|branch| {
            let link = branch.stack.expect("the list fills every branch's link");
            (branch.id, link)
        })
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

fn needing_origin_name(branches: &[StackBranch]) -> Vec<&str> {
    (0..branches.len())
        .filter(|&index| needs_origin_name(branches, index))
        .map(|index| branches[index].id.as_str())
        .collect()
}

#[test]
fn the_branch_list_carries_each_branchs_link_in_the_stores_order() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let api = branch_on(&store, &repo, "api", "origin/main", 10);
    let ui = branch_on(&store, &repo, "ui", "origin/api", 20);
    let solo = branch_on(&store, &repo, "solo", "origin/main", 30);
    let outside = branch_on(&store, &repo, "outside", "origin/release", 40);
    // A checkout that confirms the stored default branch.
    let _checkout = worktree_with_default_branch(&store, &api, "main");

    let listed = project_branches_with_workdirs(&store, &project.id).unwrap();

    // The list itself is still oldest first: the order shown is `position`.
    assert_eq!(
        listed.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
        [&api.id, &ui.id, &solo.id, &outside.id]
    );
    let wire = serde_json::to_value(&listed).unwrap();
    assert_eq!(
        wire[0]["stack"],
        serde_json::json!({
            "parentBranchId": null,
            "externalBase": null,
            "depth": 0,
            "position": 2,
            "cycle": false,
        })
    );
    assert_eq!(
        wire[1]["stack"],
        serde_json::json!({
            "parentBranchId": api.id,
            "externalBase": null,
            "depth": 1,
            "position": 3,
            "cycle": false,
        })
    );
    assert_eq!(wire[2]["stack"]["position"], 1);
    assert_eq!(wire[3]["stack"]["position"], 0);
    assert_eq!(wire[3]["stack"]["externalBase"], "release");

    // The all-projects list is the same rows.
    assert_eq!(
        serde_json::to_value(&list_branches_by_project_impl(&store).unwrap()[&project.id]).unwrap(),
        wire
    );
}

/// A link places a branch among all of its project's branches, so a read of
/// one branch has none, and the field is left off the wire.
#[test]
fn a_branch_read_on_its_own_has_no_link() {
    let single = to_branch_with_workdir(Branch::new("project", "feature", "main"), None);

    assert!(single.stack.is_none());
    let wire = serde_json::to_value(&single).unwrap();
    assert!(wire.get("stack").is_none(), "{wire}");
}

#[test]
fn a_project_with_no_branches_reads_nothing() {
    let store = Store::in_memory().unwrap();
    let (project, _repo) = project_with_repo(&store);

    let links = project_stack_links(&store, &project.id, &[], &stored_default_branches(&store));

    assert!(links.unwrap().is_empty());
}

/// Two subpaths of one repository are two repo rows and one git repository,
/// so a branch under one can be stacked on a branch under the other.
#[test]
fn branches_under_two_subpaths_of_one_repository_stack() {
    let store = Store::in_memory().unwrap();
    let (project, _root) = project_with_repo(&store);
    let web = ProjectRepo::new(&project.id, REPO, Some("apps/web".to_string()));
    store.create_project_repo(&web, "web-base").unwrap();
    // The same repository as GitHub compares names.
    let api = ProjectRepo::new(&project.id, "Org/App", Some("apps/api".to_string()));
    store.create_project_repo(&api, "api-change").unwrap();
    let parent = branch_on(&store, &web, "web-base", "origin/main", 1);
    let child = branch_on(&store, &api, "api-change", "origin/web-base", 2);

    let links = links(&store, &project);

    assert_eq!(links[&child.id].parent_branch_id.as_ref(), Some(&parent.id));
    assert_eq!(links[&child.id].depth, 1);
    assert_eq!(links[&parent.id].external_base, None);
}

#[test]
fn a_branch_of_the_same_name_in_another_repository_is_not_a_parent() {
    let store = Store::in_memory().unwrap();
    let (project, app) = project_with_repo(&store);
    let other = ProjectRepo::new(&project.id, "org/other", None);
    store.create_project_repo(&other, "feature").unwrap();
    badge(&store, "org/other", "", Some("main"));
    let named_alike = branch_on(&store, &app, "shared", "origin/main", 1);
    let based_on_the_name = branch_on(&store, &other, "feature", "origin/shared", 2);
    let _checkout = worktree_with_default_branch(&store, &based_on_the_name, "main");

    let links = links(&store, &project);

    assert_eq!(links[&based_on_the_name.id].parent_branch_id, None);
    assert_eq!(
        links[&based_on_the_name.id].external_base.as_deref(),
        Some("shared")
    );
    assert_eq!(links[&named_alike.id].position, 1);
}

/// The fork is the branch's own `head_repo`, so of two branches on one repo
/// row one can be a parent and the other not.
#[test]
fn the_fork_head_is_read_from_the_branch_not_the_repo_row() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let mut from_fork = Branch::new(&project.id, "contrib", "origin/main");
    from_fork.project_repo_id = Some(repo.id.clone());
    from_fork.head_repo = Some("someone/app".to_string());
    from_fork.created_at = 1;
    store.create_branch(&from_fork).unwrap();
    // `head_repo` naming the repository itself is not a fork.
    let mut own = Branch::new(&project.id, "own", "origin/main");
    own.project_repo_id = Some(repo.id.clone());
    own.head_repo = Some("ORG/App".to_string());
    own.created_at = 2;
    store.create_branch(&own).unwrap();
    let on_fork = branch_on(&store, &repo, "on-fork", "origin/contrib", 3);
    let on_own = branch_on(&store, &repo, "on-own", "origin/own", 4);
    let _checkout = worktree_with_default_branch(&store, &on_fork, "main");

    let links = links(&store, &project);

    assert_eq!(links[&on_fork.id].parent_branch_id, None);
    assert_eq!(links[&on_fork.id].external_base.as_deref(), Some("contrib"));
    assert_eq!(links[&on_own.id].parent_branch_id.as_ref(), Some(&own.id));
}

/// A branch written before repo rows has no `project_repo_id`. Its
/// repository is the project's primary one.
#[test]
fn a_branch_with_no_repo_row_is_in_the_projects_primary_repository() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let mut legacy = Branch::new(&project.id, "legacy", "origin/main");
    legacy.created_at = 1;
    store.create_branch(&legacy).unwrap();
    let child = branch_on(&store, &repo, "child", "origin/legacy", 2);
    let mut legacy_outside = Branch::new(&project.id, "legacy-outside", "origin/release");
    legacy_outside.created_at = 3;
    store.create_branch(&legacy_outside).unwrap();
    // The checkout of a branch on the repo row answers for the legacy
    // branches too: they are in the same repository.
    let _checkout = worktree_with_default_branch(&store, &child, "main");

    let links = links(&store, &project);

    assert_eq!(links[&child.id].parent_branch_id.as_ref(), Some(&legacy.id));
    assert_eq!(
        links[&legacy_outside.id].external_base.as_deref(),
        Some("release")
    );
}

#[test]
fn a_project_with_no_repository_puts_its_branches_in_no_stack() {
    let store = Store::in_memory().unwrap();
    let project = Project::named("notes only");
    store.create_project(&project).unwrap();
    let mut first = Branch::new(&project.id, "first", "origin/release");
    first.created_at = 1;
    store.create_branch(&first).unwrap();
    let mut second = Branch::new(&project.id, "second", "origin/first");
    second.created_at = 2;
    store.create_branch(&second).unwrap();

    let links = links(&store, &project);

    assert_eq!(links[&second.id].parent_branch_id, None);
    assert_eq!(links[&first.id].external_base, None);
    assert_eq!(
        (links[&second.id].position, links[&first.id].position),
        (0, 1)
    );
}

/// A repository's default branch attached as a branch, `main` on
/// `origin/main`, is its own base. The list makes it no parent and flags no
/// loop, so the branches based on `main` beside it are roots, newest first.
#[test]
fn the_default_branch_attached_as_a_branch_is_no_parent_in_the_list() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let main = branch_on(&store, &repo, "main", "origin/main", 1);
    let older = branch_on(&store, &repo, "feat-a", "origin/main", 2);
    let newer = branch_on(&store, &repo, "feat-b", "origin/main", 3);
    let child = branch_on(&store, &repo, "feat-c", "origin/feat-a", 4);

    let listed = links(&store, &project);

    for root in [&main, &older, &newer] {
        let link = &listed[&root.id];
        assert_eq!(link.parent_branch_id, None, "{}", root.branch_name);
        assert_eq!(link.external_base, None, "{}", root.branch_name);
        assert_eq!(link.depth, 0, "{}", root.branch_name);
        assert!(!link.cycle, "{}", root.branch_name);
    }
    assert_eq!(
        listed[&child.id].parent_branch_id.as_deref(),
        Some(older.id.as_str())
    );
    // One block per root, newest first by its newest member: the stack of
    // `feat-a` (whose child is the newest branch), `feat-b`, then `main`.
    let mut order: Vec<_> = [&main, &older, &newer, &child]
        .into_iter()
        .map(|branch| (listed[&branch.id].position, branch.branch_name.as_str()))
        .collect();
    order.sort();
    let order: Vec<_> = order.into_iter().map(|(_, name)| name).collect();
    assert_eq!(order, ["feat-a", "feat-c", "feat-b", "main"]);

    // The same once a checkout confirms the stored default branch.
    let _checkout = worktree_with_default_branch(&store, &newer, "main");
    assert_eq!(links(&store, &project), listed);
}

/// The default branch is the stored one that a local checkout confirms:
/// see `stack/default_branch/tests.rs` for the stored one on its own.
#[test]
fn the_default_branch_is_the_one_stored_on_the_repositorys_badge() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let on_default = branch_on(&store, &repo, "on-default", "origin/main", 1);
    let on_other = branch_on(&store, &repo, "on-other", "origin/develop", 2);
    let _checkout = worktree_with_default_branch(&store, &on_default, "main");

    let links = links(&store, &project);

    assert_eq!(links[&on_default.id].external_base, None);
    assert_eq!(
        links[&on_other.id].external_base.as_deref(),
        Some("develop")
    );
}

/// Until a default branch is stored, a base the project lacks is not
/// reported as an outside parent.
#[test]
fn a_repository_with_no_stored_default_branch_reports_no_external_base() {
    let store = Store::in_memory().unwrap();
    let project = Project::new("org/fresh");
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, "org/fresh", None).primary();
    store.create_project_repo(&repo, "feature").unwrap();
    badge(&store, "org/fresh", "", None);
    let feature = branch_on(&store, &repo, "feature", "origin/develop", 1);
    let _checkout = worktree_with_default_branch(&store, &feature, "main");

    assert_eq!(links(&store, &project)[&feature.id].external_base, None);

    store.set_default_branch("org/fresh", "", "main").unwrap();
    assert_eq!(
        links(&store, &project)[&feature.id]
            .external_base
            .as_deref(),
        Some("develop")
    );
}

#[test]
fn stored_default_branches_prefer_the_badge_with_no_subpath() {
    let store = Store::in_memory().unwrap();
    // Whichever is listed first, the repository's own badge is the answer.
    badge(&store, "org/one", "apps/web", Some("stale"));
    badge(&store, "org/one", "", Some("origin/main"));
    badge(&store, "org/two", "", Some("trunk"));
    badge(&store, "org/two", "apps/web", Some("stale"));
    // A subpath's badge answers when it is all there is.
    badge(&store, "org/three", "apps/web", Some("develop"));
    badge(&store, "org/three", "", None);
    badge(&store, "org/four", "", None);

    let defaults = stored_default_branches(&store);

    let outside = |github_repo: &str, base_branch: &str| {
        let mut branch = input("feature", base_branch);
        branch.github_repo = Some(github_repo.to_string());
        resolve_stack(&[branch], &defaults)["feature"]
            .external_base
            .clone()
    };
    assert_eq!(outside("org/one", "origin/main"), None);
    assert_eq!(outside("org/one", "stale").as_deref(), Some("stale"));
    assert_eq!(outside("ORG/Two", "trunk"), None);
    assert_eq!(outside("org/three", "develop"), None);
    assert_eq!(outside("org/three", "main").as_deref(), Some("main"));
    assert_eq!(outside("org/four", "anything"), None);
    assert!(!defaults.contains("org/four"));
}

/// Several branches that all start from one base cannot be each other's
/// parents under any upstream, so git is not asked.
#[test]
fn branches_that_share_a_base_need_no_origin_name() {
    let branches = [
        input("one", "origin/main"),
        input("two", "main"),
        input("three", "origin/main"),
    ];

    assert!(needing_origin_name(&branches).is_empty());
    assert!(needing_origin_name(&branches[..1]).is_empty());
}

#[test]
fn a_branch_whose_sibling_has_another_base_needs_its_origin_name() {
    let branches = [
        input("api", "origin/main"),
        input("ui", "origin/api"),
        input("solo", "origin/main"),
    ];

    // Each has a sibling on a base other than its own, which its upstream
    // could be.
    assert_eq!(needing_origin_name(&branches), ["api", "ui", "solo"]);
}

/// The one way branches that share a base can stack: one of them is that
/// base. It is read, so that an upstream elsewhere is seen.
#[test]
fn a_branch_named_as_the_shared_base_needs_its_origin_name() {
    let branches = [
        input("main", "origin/main"),
        input("feature", "origin/main"),
    ];

    assert_eq!(needing_origin_name(&branches), ["main"]);
}

#[test]
fn a_fork_headed_branch_or_one_alone_in_its_repository_needs_no_origin_name() {
    let mut from_fork = input("contrib", "origin/main");
    from_fork.fork_headed = true;
    let mut elsewhere = input("elsewhere", "origin/develop");
    elsewhere.github_repo = Some("org/other".to_string());
    let mut homeless = input("homeless", "origin/develop");
    homeless.github_repo = None;
    let branches = [
        from_fork,
        elsewhere,
        homeless,
        input("api", "origin/main"),
        input("ui", "origin/api"),
    ];

    assert_eq!(needing_origin_name(&branches), ["api", "ui"]);
}

/// The whole path against a scratch repository: a pull request imported
/// under a de-duplicated name tracks its head branch on origin, and its
/// child is found through that.
#[test]
fn a_de_duplicated_branch_is_matched_by_the_upstream_in_its_worktree() {
    let scratch = checkout_with_default_branch("main");
    scratch.run_git(&["branch", "feature-x-2"]);
    scratch.run_git(&["config", "branch.feature-x-2.remote", "origin"]);
    scratch.run_git(&["config", "branch.feature-x-2.merge", "refs/heads/feature-x"]);
    let worktree = scratch.path().to_str().unwrap();

    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let imported = branch_on(&store, &repo, "feature-x-2", "origin/main", 1);
    store
        .create_workdir(&Workdir::new(&project.id, worktree).with_branch(&imported.id))
        .unwrap();
    let child = branch_on(&store, &repo, "child", "origin/feature-x", 2);
    let on_local_name = branch_on(&store, &repo, "on-local-name", "origin/feature-x-2", 3);

    let links = links(&store, &project);

    assert_eq!(
        links[&child.id].parent_branch_id.as_ref(),
        Some(&imported.id)
    );
    // `feature-x-2` is not a branch on origin.
    assert_eq!(links[&on_local_name.id].parent_branch_id, None);
    assert_eq!(
        links[&on_local_name.id].external_base.as_deref(),
        Some("feature-x-2")
    );
}

/// A branch with no worktree yet, or whose worktree is gone, goes by its
/// own name, as `resolve_remote_branch_sync` has it.
#[test]
fn a_branch_without_a_worktree_goes_by_its_own_name() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let parent = branch_on(&store, &repo, "api", "origin/main", 1);
    store
        .create_workdir(
            &Workdir::new(&project.id, "/nonexistent/staged-stack-test/api")
                .with_branch(&parent.id),
        )
        .unwrap();
    let child = branch_on(&store, &repo, "ui", "origin/api", 2);

    let links = links(&store, &project);

    assert_eq!(links[&child.id].parent_branch_id.as_ref(), Some(&parent.id));
}

/// The default branches are an extra. A store that cannot read them still
/// lists the project's branches, with their parents and without the
/// outside-parent label.
#[test]
fn unreadable_default_branches_cost_only_the_external_base() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let api = branch_on(&store, &repo, "api", "origin/release", 1);
    let ui = branch_on(&store, &repo, "ui", "origin/api", 2);
    store
        .hold_connection()
        .execute_batch("ALTER TABLE repo_badges RENAME TO repo_badges_moved")
        .unwrap();
    assert!(store.list_repo_badges().is_err());

    let links = links(&store, &project);

    assert_eq!(links[&ui.id].parent_branch_id.as_ref(), Some(&api.id));
    assert_eq!(links[&api.id].external_base, None);
    assert_eq!(
        list_branches_by_project_impl(&store).unwrap()[&project.id].len(),
        2
    );
}

// =============================================================================
// A base that would put a branch under itself
// =============================================================================

fn would_loop(store: &Store, project: &Project, branch: &Branch, base: &str) -> bool {
    let listed = listed_project_branches(store, &project.id).unwrap();
    base_would_loop(store, &project.id, &listed, &branch.id, base).unwrap()
}

/// A branch is its own ancestor under its own name, a child's or a deeper
/// descendant's, in either spelling. Under any other branch it is not.
#[test]
fn a_base_in_the_branchs_own_stack_would_loop() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let root = branch_on(&store, &repo, "a", "origin/main", 1);
    let middle = branch_on(&store, &repo, "b", "origin/a", 2);
    branch_on(&store, &repo, "c", "origin/b", 3);
    branch_on(&store, &repo, "sibling", "origin/a", 4);

    for base in ["a", "b", "c", "origin/c"] {
        assert!(would_loop(&store, &project, &root, base), "{base}");
    }
    for base in ["main", "release", "origin/release"] {
        assert!(!would_loop(&store, &project, &root, base), "{base}");
    }
    assert!(would_loop(&store, &project, &middle, "c"));
    for base in ["a", "sibling", "main"] {
        assert!(!would_loop(&store, &project, &middle, base), "{base}");
    }
    // Nothing was written: the question is asked of the stored rows.
    assert_eq!(
        store.get_branch(&root.id).unwrap().unwrap().base_branch,
        "origin/main"
    );
}

/// A loop the project already has, among other branches, does not make
/// every base a loop: a branch outside it can be based on a member. And a
/// member can leave it.
#[test]
fn a_loop_among_other_branches_is_not_this_branchs() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let x = branch_on(&store, &repo, "x", "origin/y", 1);
    branch_on(&store, &repo, "y", "origin/x", 2);
    let outside = branch_on(&store, &repo, "outside", "origin/main", 3);

    assert!(!would_loop(&store, &project, &outside, "x"));
    assert!(!would_loop(&store, &project, &x, "main"));
    assert!(would_loop(&store, &project, &x, "y"), "as it is stored");
}

/// A fork-headed branch is never a parent, and a branch of the same name in
/// another repository is another branch: neither closes a loop.
#[test]
fn a_branch_that_cannot_be_a_parent_closes_no_loop() {
    let store = Store::in_memory().unwrap();
    let (project, repo) = project_with_repo(&store);
    let root = branch_on(&store, &repo, "a", "origin/main", 1);
    let mut forked = Branch::new(&project.id, "from-fork", "origin/a");
    forked.project_repo_id = Some(repo.id.clone());
    forked.head_repo = Some("someone/app".to_string());
    forked.created_at = 2;
    store.create_branch(&forked).unwrap();
    let other = ProjectRepo::new(&project.id, "org/other", None);
    store.create_project_repo(&other, "elsewhere").unwrap();
    branch_on(&store, &other, "elsewhere", "origin/a", 3);

    assert!(!would_loop(&store, &project, &root, "from-fork"));
    assert!(!would_loop(&store, &project, &root, "elsewhere"));
}
