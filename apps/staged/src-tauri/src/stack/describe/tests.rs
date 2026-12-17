use super::*;
use crate::test_utils::stack_project::StackProject;

fn names(branches: &[&store::Branch]) -> Vec<String> {
    branches
        .iter()
        .map(|branch| branch.branch_name.clone())
        .collect()
}

fn read(project: &StackProject) -> ProjectStacks {
    ProjectStacks::read(&project.store, &project.project.id).unwrap()
}

/// A branch stacked on a project branch names that branch and the base's
/// name on origin; the branch under it lists it as stacked on itself; and
/// the branches under a branch run from the bottom up.
#[test]
fn a_chain_gives_each_branch_what_it_is_on_and_what_is_on_it() {
    let project = StackProject::new();
    let a = project.branch("feat-a", "origin/main");
    let b = project.branch("feat-b", "origin/feat-a");
    let c = project.branch("feat-c", "feat-b");
    let stacks = read(&project);

    let bottom = stacks.place(&a.id).expect("feat-a has a branch on it");
    assert!(bottom.on.is_none());
    assert_eq!(names(&bottom.above), ["feat-b"]);

    let middle = stacks.place(&b.id).expect("feat-b is stacked");
    match middle.on {
        Some(StackedOn::ProjectBranch {
            branch,
            name_on_origin,
        }) => {
            assert_eq!(branch.id, a.id);
            assert_eq!(name_on_origin, "feat-a");
        }
        other => panic!("feat-b is stacked on feat-a, got {other:?}"),
    }
    assert_eq!(names(&middle.above), ["feat-c"]);

    let top = stacks.place(&c.id).expect("feat-c is stacked");
    assert!(top.above.is_empty());
    assert_eq!(names(&stacks.below(&c.id)), ["feat-a", "feat-b"]);
    assert_eq!(names(&stacks.below(&b.id)), ["feat-a"]);
    assert!(stacks.below(&a.id).is_empty());
    assert!(stacks.any());
}

/// A branch on the default branch with nothing on it is in no stack, and a
/// project of such branches has none. So is a branch the project lacks.
#[test]
fn a_branch_in_no_stack_has_no_place() {
    let project = StackProject::new();
    let a = project.branch("feat-a", "origin/main");
    let b = project.branch("feat-b", "origin/main");
    let stacks = read(&project);

    assert!(stacks.place(&a.id).is_none());
    assert!(stacks.place(&b.id).is_none());
    assert!(stacks.place("no-such-branch").is_none());
    assert!(stacks.below(&b.id).is_empty());
    assert!(!stacks.any());
}

/// A base that is neither a project branch nor the default branch is an
/// outside parent, by the base's bare name.
#[test]
fn a_base_the_project_lacks_is_an_outside_parent() {
    let project = StackProject::new();
    let hotfix = project.branch("hotfix", "origin/release");
    let _checkout = project.checkout(&hotfix);
    let stacks = read(&project);

    let place = stacks.place(&hotfix.id).expect("hotfix is stacked");
    assert!(matches!(place.on, Some(StackedOn::Outside("release"))));
    assert!(place.above.is_empty());
    assert!(stacks.below(&hotfix.id).is_empty());
    assert!(stacks.any());
}

/// The branches are in the order the project view shows them: a stack is
/// one block, a branch after the one it is stacked on, children of one
/// parent oldest first, and blocks newest first. That is not the store's
/// order, which is oldest first.
#[test]
fn the_branches_are_in_stack_order() {
    let project = StackProject::new();
    let a = project.branch("feat-a", "origin/main");
    project.branch("docs", "origin/main");
    project.branch("feat-b", "origin/feat-a");
    project.branch("tidy", "origin/main");
    project.branch("feat-c", "origin/feat-a");
    let stacks = read(&project);

    let order: Vec<_> = stacks
        .branches()
        .iter()
        .map(|branch| branch.branch_name.as_str())
        .collect();
    assert_eq!(order, ["feat-a", "feat-b", "feat-c", "tidy", "docs"]);
    let place = stacks.place(&a.id).unwrap();
    assert_eq!(names(&place.above), ["feat-b", "feat-c"]);
}

/// Without links the branches keep the order they were given in, and none
/// has a place.
#[test]
fn unresolved_branches_keep_their_order() {
    let project = StackProject::new();
    let a = project.branch("feat-a", "origin/main");
    project.branch("feat-b", "origin/feat-a");
    let listed = project
        .store
        .list_branches_for_project(&project.project.id)
        .unwrap();

    let stacks = ProjectStacks::resolved(listed, HashMap::new());

    let order: Vec<_> = stacks
        .branches()
        .iter()
        .map(|branch| branch.branch_name.as_str())
        .collect();
    assert_eq!(order, ["feat-a", "feat-b"]);
    assert!(stacks.place(&a.id).is_none());
    assert!(!stacks.any());
}

/// A pull request is named with its state once that is fetched, and a
/// draft is told from an open one.
#[test]
fn a_pull_request_is_named_with_its_state() {
    let project = StackProject::new();
    let label = |prepare: &dyn Fn(&mut store::Branch)| {
        let mut branch = store::Branch::new(&project.project.id, "feat-a", "origin/main");
        prepare(&mut branch);
        (
            pull_request_label(&branch),
            named_with_pull_request("feat-a", &branch),
            pull_request_is_merged(&branch),
        )
    };

    assert_eq!(label(&|_| {}), (None, "`feat-a`".to_string(), false));
    assert_eq!(
        label(&|branch| branch.pr_number = Some(101)),
        (
            Some("PR #101".to_string()),
            "`feat-a` (PR #101)".to_string(),
            false
        )
    );
    let in_state = |state: &'static str, draft: Option<bool>| {
        label(&move |branch| {
            branch.pr_number = Some(101);
            branch.pr_state = Some(state.to_string());
            branch.pr_draft = draft;
        })
    };
    assert_eq!(
        in_state("OPEN", Some(false)),
        (
            Some("PR #101, open".to_string()),
            "`feat-a` (PR #101, open)".to_string(),
            false
        )
    );
    assert_eq!(
        in_state("OPEN", Some(true)).0.as_deref(),
        Some("PR #101, draft")
    );
    assert_eq!(
        in_state("CLOSED", None).0.as_deref(),
        Some("PR #101, closed")
    );
    let merged = in_state("merged", Some(true));
    assert_eq!(merged.0.as_deref(), Some("PR #101, merged"));
    assert!(merged.2);
}
