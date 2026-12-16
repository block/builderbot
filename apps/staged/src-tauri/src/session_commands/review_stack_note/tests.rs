use super::*;
use crate::store::{Project, ProjectRepo, RepoBadge};
use crate::test_utils::TempGitRepo;

const REPO: &str = "org/app";
const NOTE_MARKER: &str = "has not been restacked";

fn merged_parent_commits() -> git::StackGitState {
    git::StackGitState {
        needs_restack: false,
        parent_rewritten: false,
        contains_merged_parent: true,
        parent_commits: Some(git::ParentCommits {
            tip_sha: "a".repeat(40),
            count: 3,
            merged_pr_number: Some(101),
            merged_branch_name: Some("feat-a".to_string()),
        }),
        unshown_merged_parent: None,
    }
}

fn review_prompt(base_branch: &str, note: Option<&str>) -> String {
    prompt_for(&BranchSessionType::Review, base_branch, note)
}

fn prompt_for(session_type: &BranchSessionType, base_branch: &str, note: Option<&str>) -> String {
    super::super::build_full_prompt_with_pikchr_reference(
        "user prompt",
        "project info",
        "branch context",
        session_type,
        None,
        Some(base_branch),
        super::super::PIKCHR_GRAMMAR_URL,
        false,
        None,
        "/tmp/staged-note-draft-test-session.md",
        None,
        note,
    )
}

#[test]
fn a_branch_with_no_flag_has_no_note() {
    assert_eq!(
        review_stack_note(&git::StackGitState::default(), "main"),
        None
    );
}

#[test]
fn a_parent_that_only_gained_commits_has_no_note() {
    // The parent's new commits are not in the branch's diff.
    let stack = git::StackGitState {
        needs_restack: true,
        ..Default::default()
    };
    assert_eq!(review_stack_note(&stack, "origin/feat-a"), None);
}

#[test]
fn a_merged_parent_is_named_with_its_pull_request_and_commits() {
    let note = review_stack_note(&merged_parent_commits(), "main").unwrap();
    let tip = "a".repeat(40);

    assert!(note.contains("3 commits from `feat-a`"), "{note}");
    assert!(note.contains("merged as PR #101"), "{note}");
    assert!(
        note.contains(&format!("`git log --oneline 'origin/main..{tip}'`")),
        "{note}"
    );
    assert!(note.contains(&format!("`git diff {tip}..HEAD`")), "{note}");
    assert!(note.contains("Do not comment on changes that only those commits make"));
}

#[test]
fn a_rewritten_parent_is_named_by_its_ref() {
    let stack = git::StackGitState {
        needs_restack: true,
        parent_rewritten: true,
        contains_merged_parent: false,
        parent_commits: Some(git::ParentCommits {
            tip_sha: "b".repeat(40),
            count: 1,
            merged_pr_number: None,
            merged_branch_name: None,
        }),
        unshown_merged_parent: None,
    };
    let note = review_stack_note(&stack, "feat-a").unwrap();

    assert!(
        note.contains("1 commit from an earlier version of `origin/feat-a`"),
        "{note}"
    );
    assert!(note.contains("rewritten"), "{note}");
    assert!(!note.contains("PR #"), "{note}");
}

#[test]
fn the_review_prompt_has_the_note_only_when_a_flag_is_set() {
    let without = review_prompt("main", None);
    assert!(!without.contains(NOTE_MARKER));

    let note = review_stack_note(&merged_parent_commits(), "main").unwrap();
    let with = review_prompt("main", Some(&note));

    // The note follows the diff the review is told to read, whose range is
    // unchanged, and nothing else in the prompt differs.
    let diff_at = with.find("git diff $(git merge-base 'origin/main' HEAD)..HEAD");
    let note_at = with.find(&note);
    let rules_at = with.find("Do NOT create any commits or modify any files.");
    assert!(diff_at < note_at && note_at < rules_at, "{with}");
    assert_eq!(with.replace(&format!("{note}\n\n"), ""), without);
}

#[test]
fn only_a_reviews_prompt_takes_the_note() {
    let note = review_stack_note(&merged_parent_commits(), "main").unwrap();
    for session_type in [BranchSessionType::Commit, BranchSessionType::Note] {
        let prompt = prompt_for(&session_type, "main", Some(&note));
        assert!(!prompt.contains(NOTE_MARKER), "{session_type:?}");
    }
}

/// `main` with one commit, `parent` one above it and `child` one above
/// that, checked out. `origin/main` and `origin/parent` are where a fetch
/// would have left them.
struct Checkout {
    repo: TempGitRepo,
    parent_tip: String,
}

impl Checkout {
    fn new() -> Self {
        let repo = TempGitRepo::new();
        repo.write_file("base.txt", "base\n");
        repo.commit("base");
        repo.run_git(&["branch", "-M", "main"]);
        repo.run_git(&["update-ref", "refs/remotes/origin/main", "main"]);
        repo.run_git(&["checkout", "-b", "parent"]);
        repo.write_file("parent.txt", "parent\n");
        let parent_tip = repo.commit("parent 1");
        repo.run_git(&["update-ref", "refs/remotes/origin/parent", "parent"]);
        repo.run_git(&["checkout", "-b", "child"]);
        repo.write_file("child.txt", "child\n");
        repo.commit("child 1");
        Self { repo, parent_tip }
    }

    /// The parent lands on `origin/main` as one squashed commit.
    fn squash_merge_parent(&self) {
        self.repo.run_git(&["checkout", "-b", "landed", "main"]);
        self.repo.run_git(&["merge", "--squash", "parent"]);
        self.repo.run_git(&["commit", "-m", "parent (#101)"]);
        self.repo
            .run_git(&["update-ref", "refs/remotes/origin/main", "landed"]);
        self.repo.run_git(&["checkout", "child"]);
    }
}

/// A project with `parent` (pull request #101 in `parent_pr_state`) and
/// `child` on `child_base`. Returns the store and `child`.
fn project(
    checkout: &Checkout,
    parent_pr_state: &str,
    child_base: &str,
) -> (Arc<Store>, store::Branch) {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = Project::new(REPO);
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, REPO, None).primary();
    store.create_project_repo(&repo, "parent").unwrap();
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

    let mut parent = store::Branch::new(&project.id, "parent", "origin/main");
    parent.project_repo_id = Some(repo.id.clone());
    parent.created_at = 1;
    parent.pr_number = Some(101);
    parent.pr_state = Some(parent_pr_state.to_string());
    parent.pr_head_sha = Some(checkout.parent_tip.clone());
    store.create_branch(&parent).unwrap();

    let mut child = store::Branch::new(&project.id, "child", child_base);
    child.project_repo_id = Some(repo.id.clone());
    child.created_at = 2;
    store.create_branch(&child).unwrap();
    (store, child)
}

#[test]
fn a_review_of_an_intact_stack_gets_no_note() {
    let checkout = Checkout::new();
    let (store, child) = project(&checkout, "OPEN", "origin/parent");

    assert_eq!(
        branch_review_stack_note(&store, &child, checkout.repo.path()),
        None
    );
}

#[test]
fn a_review_of_a_branch_that_carries_its_merged_parent_gets_the_note() {
    let checkout = Checkout::new();
    checkout.squash_merge_parent();
    // GitHub retargeted the child onto the parent's base when the parent
    // was merged and deleted.
    let (store, child) = project(&checkout, "MERGED", "origin/main");

    let note = branch_review_stack_note(&store, &child, checkout.repo.path()).unwrap();

    assert!(note.contains("1 commit from `parent`"), "{note}");
    assert!(note.contains("merged as PR #101"), "{note}");
    assert!(
        note.contains(&format!("`git diff {}..HEAD`", checkout.parent_tip)),
        "{note}"
    );
}

#[test]
fn a_review_of_a_branch_restacked_onto_the_merged_parents_base_gets_no_note() {
    let checkout = Checkout::new();
    checkout.squash_merge_parent();
    checkout
        .repo
        .run_git(&["rebase", "--onto", "origin/main", "parent", "child"]);
    let (store, child) = project(&checkout, "MERGED", "origin/main");

    assert_eq!(
        branch_review_stack_note(&store, &child, checkout.repo.path()),
        None
    );
}
