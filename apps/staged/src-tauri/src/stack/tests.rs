use super::*;

const REPO: &str = "org/app";

/// A branch of `org/app` whose name, id and name on origin are all `name`.
fn branch(name: &str, created_at: i64, base_branch: &str) -> StackBranch {
    StackBranch {
        id: name.to_string(),
        created_at,
        base_branch: base_branch.to_string(),
        github_repo: Some(REPO.to_string()),
        origin_name: name.to_string(),
        fork_headed: false,
    }
}

impl StackBranch {
    fn in_repo(mut self, github_repo: &str) -> Self {
        self.github_repo = Some(github_repo.to_string());
        self
    }

    fn pushing_to(mut self, origin_name: &str) -> Self {
        self.origin_name = origin_name.to_string();
        self
    }

    fn headed_in_a_fork(mut self) -> Self {
        self.fork_headed = true;
        self
    }
}

/// `org/app`'s default branch is `main`.
fn defaults() -> DefaultBranches {
    let mut defaults = DefaultBranches::default();
    defaults.insert(REPO, "main");
    defaults
}

fn resolve(branches: &[StackBranch]) -> HashMap<String, StackLink> {
    resolve_stack(branches, &defaults())
}

fn parent<'a>(links: &'a HashMap<String, StackLink>, id: &str) -> Option<&'a str> {
    links[id].parent_branch_id.as_deref()
}

/// The branch ids in the order they are shown, asserting on the way that the
/// positions are exactly `0..n`.
fn shown(links: &HashMap<String, StackLink>) -> Vec<&str> {
    let mut ids: Vec<&str> = links.keys().map(String::as_str).collect();
    ids.sort_by_key(|id| links[*id].position);
    let positions: Vec<u32> = ids.iter().map(|id| links[*id].position).collect();
    assert_eq!(
        positions,
        (0..ids.len() as u32).collect::<Vec<_>>(),
        "positions are a total order with no gaps or repeats"
    );
    ids
}

#[test]
fn a_linear_chain_stacks_each_branch_on_the_one_before() {
    let links = resolve(&[
        branch("api", 1, "origin/main"),
        branch("ui", 2, "origin/api"),
        branch("tests", 3, "origin/ui"),
    ]);

    assert_eq!(parent(&links, "api"), None);
    assert_eq!(parent(&links, "ui"), Some("api"));
    assert_eq!(parent(&links, "tests"), Some("ui"));
    assert_eq!(["api", "ui", "tests"].map(|id| links[id].depth), [0, 1, 2]);
    assert_eq!(shown(&links), ["api", "ui", "tests"]);
    assert!(links.values().all(|link| !link.cycle));
    assert!(links.values().all(|link| link.external_base.is_none()));
}

#[test]
fn one_parent_can_have_several_children_each_with_its_own_subtree() {
    let links = resolve(&[
        branch("api", 1, "main"),
        branch("ui", 2, "api"),
        branch("docs", 3, "api"),
        branch("ui-tests", 4, "ui"),
    ]);

    assert_eq!(parent(&links, "ui"), Some("api"));
    assert_eq!(parent(&links, "docs"), Some("api"));
    assert_eq!(parent(&links, "ui-tests"), Some("ui"));
    assert_eq!(links["docs"].depth, 1);
    assert_eq!(links["ui-tests"].depth, 2);
    // Siblings oldest first, and a child's subtree before the next sibling,
    // though `docs` is older than `ui-tests`.
    assert_eq!(shown(&links), ["api", "ui", "ui-tests", "docs"]);
}

#[test]
fn a_base_the_project_does_not_have_is_an_external_base() {
    let links = resolve(&[branch("metrics", 1, "origin/release/2.0")]);

    let link = &links["metrics"];
    assert_eq!(link.parent_branch_id, None);
    assert_eq!(link.external_base.as_deref(), Some("release/2.0"));
    assert_eq!(link.depth, 0, "for the order it is a root");
    assert!(!link.cycle);
}

#[test]
fn a_branch_on_the_default_branch_is_a_root() {
    let links = resolve(&[branch("feature", 1, "origin/main")]);

    assert_eq!(
        links["feature"],
        StackLink {
            parent_branch_id: None,
            external_base: None,
            depth: 0,
            position: 0,
            cycle: false,
        }
    );
}

/// Without the repository's default branch there is no telling a root from
/// a branch stacked outside the project, so nothing is claimed.
#[test]
fn an_unknown_default_branch_reports_no_external_base() {
    let branches = [
        branch("feature", 1, "origin/develop"),
        branch("child", 2, "feature"),
    ];

    let links = resolve_stack(&branches, &DefaultBranches::default());

    assert_eq!(links["feature"].external_base, None);
    // The parent in the project needs no default branch.
    assert_eq!(parent(&links, "child"), Some("feature"));
}

#[test]
fn the_origin_prefix_is_stripped_from_the_base_and_the_default_branch() {
    let mut defaults = DefaultBranches::default();
    defaults.insert(REPO, "origin/main");
    let branches = [
        branch("api", 1, "main"),
        branch("prefixed", 2, "origin/api"),
        branch("bare", 3, "api"),
        branch("padded", 4, " origin/api "),
        branch("outside", 5, "origin/release"),
    ];

    let links = resolve_stack(&branches, &defaults);

    for child in ["prefixed", "bare", "padded"] {
        assert_eq!(parent(&links, child), Some("api"), "{child}");
    }
    // `main` and `origin/main` are the same default branch.
    assert_eq!(links["api"].external_base, None);
    // An external base is reported as a bare name.
    assert_eq!(links["outside"].external_base.as_deref(), Some("release"));
}

#[test]
fn the_repository_is_compared_without_case() {
    let mut defaults = DefaultBranches::default();
    defaults.insert("ORG/App", "main");
    let branches = [
        branch("api", 1, "main").in_repo("Org/App"),
        branch("ui", 2, "api").in_repo("org/app"),
    ];

    let links = resolve_stack(&branches, &defaults);

    assert_eq!(parent(&links, "ui"), Some("api"));
    assert_eq!(links["api"].external_base, None, "the default is found");
}

/// Branch names are case-sensitive in git, unlike repository names.
#[test]
fn branch_names_are_compared_with_case() {
    let links = resolve(&[branch("api", 1, "main"), branch("ui", 2, "API")]);

    assert_eq!(parent(&links, "ui"), None);
    assert_eq!(links["ui"].external_base.as_deref(), Some("API"));
}

#[test]
fn a_branch_of_the_same_name_in_another_repository_is_not_a_parent() {
    let mut defaults = defaults();
    defaults.insert("org/other", "main");
    let branches = [
        branch("api", 1, "main"),
        branch("ui", 2, "api").in_repo("org/other"),
    ];

    let links = resolve_stack(&branches, &defaults);

    assert_eq!(parent(&links, "ui"), None);
    assert_eq!(links["ui"].depth, 0);
    // In its own repository `api` is a branch the project does not have.
    assert_eq!(links["ui"].external_base.as_deref(), Some("api"));
}

#[test]
fn a_fork_headed_branch_is_a_child_but_never_a_parent() {
    let links = resolve(&[
        branch("api", 1, "main"),
        // A fork's pull request against `api`: its base is in the base
        // repository, so it is stacked on `api`.
        branch("contrib", 2, "api").headed_in_a_fork(),
        // Based on `contrib`. The base repository has no such branch that
        // the project knows of: the one in the project is the fork's.
        branch("follow-up", 3, "contrib"),
    ]);

    assert_eq!(parent(&links, "contrib"), Some("api"));
    assert_eq!(parent(&links, "follow-up"), None);
    assert_eq!(links["follow-up"].external_base.as_deref(), Some("contrib"));
    assert!(!links["follow-up"].cycle);
}

/// A fork-headed branch based on its own name is based on the base
/// repository's branch of that name, not on itself.
#[test]
fn a_fork_headed_branch_based_on_its_own_name_is_not_a_cycle() {
    let links = resolve(&[branch("patch", 1, "patch").headed_in_a_fork()]);

    assert!(!links["patch"].cycle);
    assert_eq!(links["patch"].external_base.as_deref(), Some("patch"));
}

/// A pull request imported while another worktree held its branch name is
/// `feature-x-2` here and `feature-x` on origin. Its children are based on
/// `feature-x`.
#[test]
fn a_de_duplicated_local_name_is_matched_by_its_name_on_origin() {
    let links = resolve(&[
        branch("feature-x-2", 1, "main").pushing_to("feature-x"),
        branch("on-origin-name", 2, "origin/feature-x"),
        branch("on-local-name", 3, "origin/feature-x-2"),
    ]);

    assert_eq!(parent(&links, "on-origin-name"), Some("feature-x-2"));
    // The local name is not a branch on origin.
    assert_eq!(parent(&links, "on-local-name"), None);
    assert_eq!(
        links["on-local-name"].external_base.as_deref(),
        Some("feature-x-2")
    );
}

/// A rename changes the local name. The name on origin follows only when
/// the branch is pushed under the new name, and the child's base is the
/// name on origin.
#[test]
fn a_renamed_parent_is_matched_while_it_still_pushes_to_the_old_name() {
    let renamed_locally = resolve(&[
        branch("api-v2", 1, "main").pushing_to("api"),
        branch("ui", 2, "api"),
    ]);
    assert_eq!(parent(&renamed_locally, "ui"), Some("api-v2"));

    // Pushed under the new name: `api` on origin is no longer this branch.
    let renamed_on_origin = resolve(&[branch("api-v2", 1, "main"), branch("ui", 2, "api")]);
    assert_eq!(parent(&renamed_on_origin, "ui"), None);
    assert_eq!(
        renamed_on_origin["ui"].external_base.as_deref(),
        Some("api")
    );
}

#[test]
fn two_branches_based_on_each_other_lose_the_older_ones_edge() {
    let links = resolve(&[branch("a", 1, "b"), branch("b", 2, "a")]);

    // `a` is older: its edge goes and it becomes the root.
    assert_eq!(parent(&links, "a"), None);
    assert_eq!(parent(&links, "b"), Some("a"));
    assert!(links["a"].cycle && links["b"].cycle);
    assert_eq!((links["a"].depth, links["b"].depth), (0, 1));
    assert_eq!(shown(&links), ["a", "b"]);
    // The dropped base names a branch of the project, not an outside one.
    assert_eq!(links["a"].external_base, None);
}

#[test]
fn a_cycles_tie_on_creation_time_is_broken_by_id() {
    let links = resolve(&[branch("b", 7, "a"), branch("a", 7, "b")]);

    assert_eq!(parent(&links, "a"), None);
    assert_eq!(parent(&links, "b"), Some("a"));
}

#[test]
fn a_longer_loop_is_broken_once_and_a_branch_hanging_off_it_is_not_flagged() {
    let links = resolve(&[
        branch("a", 3, "c"),
        branch("b", 1, "a"),
        branch("c", 2, "b"),
        // Stacked on a member of the loop, but not on the loop itself.
        branch("tail", 4, "a"),
        branch("bystander", 5, "main"),
    ]);

    // `b` is the oldest of the three.
    assert_eq!(parent(&links, "b"), None);
    assert_eq!(parent(&links, "c"), Some("b"));
    assert_eq!(parent(&links, "a"), Some("c"));
    assert_eq!(parent(&links, "tail"), Some("a"));
    for member in ["a", "b", "c"] {
        assert!(links[member].cycle, "{member}");
    }
    assert!(!links["tail"].cycle);
    assert!(!links["bystander"].cycle);
    assert_eq!(links["tail"].depth, 3);
    assert_eq!(shown(&links), ["bystander", "b", "c", "a", "tail"]);
}

/// The repository's default branch attached to the project as a branch:
/// `main`, based on `origin/main`. It used to be flagged as a loop of one
/// and taken as the parent of every branch based on `main`, so a project
/// with it had no roots left: each such branch was described as stacked,
/// and the rules that guard a stack parent applied to the default branch.
#[test]
fn a_branch_that_is_its_own_base_is_neither_a_parent_nor_a_cycle() {
    let branches = [
        branch("main", 1, "origin/main"),
        branch("feature", 2, "main"),
        branch("other", 3, "origin/main"),
        branch("on-feature", 4, "feature"),
    ];

    // With the default branch known and without: the branch's own base
    // says it, whatever is stored about the repository.
    for defaults in [defaults(), DefaultBranches::default()] {
        let links = resolve_stack(&branches, &defaults);

        let trunk = &links["main"];
        assert_eq!(trunk.parent_branch_id, None);
        assert!(!trunk.cycle);
        assert_eq!(trunk.depth, 0);
        assert_eq!(trunk.external_base, None);
        for root in ["feature", "other"] {
            let link = &links[root];
            assert_eq!(link.parent_branch_id, None, "{root}");
            assert_eq!(link.depth, 0, "{root}");
            // `main` is in the project: it is not an outside parent either.
            assert_eq!(link.external_base, None, "{root}");
            assert!(!link.cycle, "{root}");
        }
        // A stack on one of those roots is still a stack.
        assert_eq!(parent(&links, "on-feature"), Some("feature"));
        assert_eq!(links["on-feature"].depth, 1);
        // Trees newest first: the stack holds the newest branch.
        assert_eq!(shown(&links), ["feature", "on-feature", "other", "main"]);
    }
}

/// A long-lived branch that is not the default one is its own base as well
/// (`develop`, based on `origin/develop`). Branches based on it are roots,
/// and it is not reported as a base the project lacks.
#[test]
fn a_branch_based_on_a_branch_that_is_its_own_base_has_no_outside_base() {
    let links = resolve(&[
        branch("develop", 1, "origin/develop"),
        branch("feature", 2, "develop"),
    ]);

    assert_eq!(parent(&links, "feature"), None);
    assert_eq!(links["feature"].external_base, None);
    assert!(!links["develop"].cycle);
}

/// The default branch is no parent under any base it was attached with.
/// That needs the default branch to be known: until it is, such a branch is
/// a branch like any other.
#[test]
fn the_repositorys_default_branch_is_never_a_parent() {
    let branches = [
        branch("main", 1, "origin/release"),
        branch("feature", 2, "main"),
    ];

    let links = resolve(&branches);
    assert_eq!(parent(&links, "feature"), None);
    assert_eq!(links["feature"].depth, 0);
    assert_eq!(links["feature"].external_base, None);
    // It can still be a child, or stacked outside the project.
    assert_eq!(links["main"].external_base.as_deref(), Some("release"));

    let unknown = resolve_stack(&branches, &DefaultBranches::default());
    assert_eq!(parent(&unknown, "feature"), Some("main"));

    // The default branch by its name on origin, not its local name.
    let renamed = resolve(&[
        branch("main-2", 1, "origin/release").pushing_to("main"),
        branch("main", 2, "origin/release").pushing_to("mine"),
        branch("feature", 3, "main"),
        branch("on-mine", 4, "mine"),
    ]);
    assert_eq!(parent(&renamed, "feature"), None);
    assert_eq!(parent(&renamed, "on-mine"), Some("main"));
}

/// The default branch attached under two subpaths of one repository: two
/// branches whose name on origin is `main`, each based on `main`. They used
/// to be each other's parent, which is a loop.
#[test]
fn two_attachments_of_a_branch_that_is_its_own_base_are_not_a_loop() {
    let links = resolve(&[
        branch("main", 1, "origin/main"),
        branch("main-2", 2, "origin/main").pushing_to("main"),
        branch("feature", 3, "main"),
    ]);

    for id in ["main", "main-2", "feature"] {
        assert_eq!(links[id].parent_branch_id, None, "{id}");
        assert!(!links[id].cycle, "{id}");
        assert_eq!(links[id].external_base, None, "{id}");
    }
}

/// A fork's `main`, as a pull request against the base repository's
/// `main`, is not its own base: the two are different branches.
#[test]
fn a_fork_headed_branch_is_not_its_own_base() {
    assert!(branch("main", 1, "origin/main").is_own_base());
    assert!(branch("main-2", 1, "main").pushing_to("main").is_own_base());
    assert!(!branch("main", 1, "origin/main")
        .headed_in_a_fork()
        .is_own_base());
    assert!(!branch("feature", 1, "origin/main").is_own_base());
}

/// Two project branches should never share a name on origin. If they do,
/// the answer must not depend on which the store listed first.
#[test]
fn of_several_branches_with_the_base_name_the_oldest_is_the_parent() {
    let branches = [
        branch("newer", 2, "main").pushing_to("shared"),
        branch("older", 1, "main").pushing_to("shared"),
        branch("child", 3, "shared"),
    ];

    assert_eq!(parent(&resolve(&branches), "child"), Some("older"));
}

#[test]
fn a_branch_with_no_repository_is_in_no_stack() {
    let mut orphan = branch("api", 1, "release");
    orphan.github_repo = None;
    let mut child = branch("ui", 2, "api");
    child.github_repo = None;

    let links = resolve(&[orphan, child]);

    assert_eq!(parent(&links, "ui"), None);
    assert_eq!(links["api"].external_base, None);
    assert_eq!(shown(&links), ["ui", "api"]);
}

/// The project view sorted branches newest first before stacks existed.
#[test]
fn without_stacks_the_order_is_newest_first_as_before() {
    let branches = [
        branch("oldest", 10, "main"),
        branch("middle", 20, "origin/main"),
        branch("outside", 25, "release"),
        branch("newest", 30, "main"),
    ];

    let links = resolve(&branches);

    let mut newest_first: Vec<&StackBranch> = branches.iter().collect();
    newest_first.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    assert_eq!(
        shown(&links),
        newest_first
            .iter()
            .map(|branch| branch.id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(links.values().all(|link| link.depth == 0));
}

/// A stack is placed by its newest member, so adding a branch to an old
/// stack brings the whole stack to the top, and nothing comes between its
/// members.
#[test]
fn a_stack_is_one_block_placed_by_its_newest_member() {
    let links = resolve(&[
        branch("old-root", 1, "main"),
        branch("standalone", 5, "main"),
        branch("new-child", 9, "old-root"),
        branch("oldest", 0, "main"),
        branch("other-root", 6, "main"),
        branch("other-child", 7, "other-root"),
    ]);

    assert_eq!(
        shown(&links),
        [
            "old-root",
            "new-child",
            "other-root",
            "other-child",
            "standalone",
            "oldest"
        ]
    );
}

#[test]
fn branches_created_at_the_same_moment_are_ordered_by_id() {
    let links = resolve(&[
        branch("root", 1, "main"),
        branch("b", 5, "root"),
        branch("a", 5, "root"),
        branch("y", 9, "main"),
        branch("z", 9, "main"),
    ]);

    // Trees newest first, so the later id first; siblings oldest first, so
    // the earlier id first.
    assert_eq!(shown(&links), ["z", "y", "root", "a", "b"]);
}

/// The store lists branches oldest first, but the order shown must not rest
/// on that.
#[test]
fn the_order_does_not_depend_on_the_order_of_the_input() {
    let branches = vec![
        branch("api", 1, "main"),
        branch("ui", 2, "api"),
        branch("docs", 3, "api"),
        branch("ui-tests", 4, "ui"),
        branch("a", 5, "b"),
        branch("b", 5, "a"),
        branch("solo", 6, "main"),
        branch("outside", 7, "release"),
    ];
    let expected = resolve(&branches);
    assert_eq!(expected.len(), branches.len());
    shown(&expected);

    let mut rotated = branches.clone();
    for _ in 0..branches.len() {
        rotated.rotate_left(1);
        assert_eq!(resolve(&rotated), expected);
        let mut reversed = rotated.clone();
        reversed.reverse();
        assert_eq!(resolve(&reversed), expected);
    }
}

#[test]
fn no_branches_resolve_to_no_links() {
    assert!(resolve(&[]).is_empty());
}

#[test]
fn a_blank_default_branch_is_not_recorded() {
    let mut defaults = DefaultBranches::default();
    defaults.insert(REPO, "  ");
    assert!(!defaults.contains(REPO));

    defaults.insert(REPO, "main");
    defaults.insert(REPO, "");
    assert_eq!(defaults.get("ORG/APP"), Some("main"));
}

#[test]
fn a_link_is_camel_case_on_the_wire() {
    let link = StackLink {
        parent_branch_id: Some("parent".to_string()),
        external_base: None,
        depth: 1,
        position: 4,
        cycle: false,
    };

    assert_eq!(
        serde_json::to_value(&link).unwrap(),
        serde_json::json!({
            "parentBranchId": "parent",
            "externalBase": null,
            "depth": 1,
            "position": 4,
            "cycle": false,
        })
    );
}
