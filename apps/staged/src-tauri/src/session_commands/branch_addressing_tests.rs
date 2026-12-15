//! What agents are told about a project that holds several branches of one
//! repository: the two project information blocks and the project
//! session's instructions.
//!
//! A repository with one branch reads as it did before a repo row could
//! hold several, so each test here checks that side too.

use std::sync::Arc;

use super::{
    build_project_context, build_project_session_action_instructions_with_pikchr_reference,
    build_project_session_context, PIKCHR_GRAMMAR_URL, PROJECT_SESSION_BRANCH_ADDRESSING_GUIDANCE,
    PROJECT_SESSION_INDEPENDENT_COMMIT_GUIDANCE, PROJECT_SESSION_REPO_SESSION_SCOPE_GUIDANCE,
};
use crate::store::{Branch, Project, ProjectRepo, Store};

const DRAFT: &str = "/tmp/staged-note-draft-branch-addressing.md";

/// A project named "Widgets" with `acme/widgets` as its primary repo and
/// `acme/gadgets` beside it.
struct Fixture {
    store: Arc<Store>,
    project: Project,
    widgets: ProjectRepo,
    gadgets: ProjectRepo,
}

fn fixture() -> Fixture {
    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = Project::new("acme/widgets");
    project.name = "Widgets".to_string();
    store.create_project(&project).unwrap();
    let widgets = ProjectRepo::new(&project.id, "acme/widgets", None).primary();
    store.create_project_repo(&widgets, "fix-login").unwrap();
    let mut gadgets = ProjectRepo::new(&project.id, "acme/gadgets", None);
    gadgets.reason = Some("the client".to_string());
    store.create_project_repo(&gadgets, "client-work").unwrap();
    Fixture {
        store,
        project,
        widgets,
        gadgets,
    }
}

impl Fixture {
    /// A branch on `repo`, created `age` ms after the fixture's first.
    fn branch(&self, repo: &ProjectRepo, name: &str, age: i64) -> Branch {
        let mut branch =
            Branch::new(&self.project.id, name, "origin/main").with_project_repo(&repo.id);
        branch.created_at = 1_000 + age;
        self.store.create_branch(&branch).unwrap();
        branch
    }

    fn repo_session_context(&self, branch: &Branch) -> String {
        build_project_context(&self.store, &self.project, branch)
    }

    fn project_session_context(&self) -> String {
        build_project_session_context(&self.store, &self.project)
    }
}

// =============================================================================
// The repo session's block
// =============================================================================

/// The only branch of its repository is described as it always was: the
/// repository it is attached to, with no branch names.
#[test]
fn a_repo_sessions_block_is_unchanged_for_the_only_branch_of_its_repo() {
    let f = fixture();
    let only = f.branch(&f.widgets, "fix-login", 0);
    // A branch of another repository is not a sibling.
    f.branch(&f.gadgets, "client-work", 10);

    let context = f.repo_session_context(&only);

    assert_eq!(
        context,
        "You are working in project \"Widgets\".\n\
         This branch is attached to repository `acme/widgets`.\n\
         Additional repositories in this project:\n\
         - `acme/gadgets`\n\
         You may inspect related repositories for context when relevant. Unless the user \
         explicitly asks for cross-repo changes, only modify files and create commits in this \
         branch's repository."
    );
}

/// A branch with siblings on its repository is told its own name and
/// theirs, oldest first, and that their history is not its own. Branches
/// of other repositories are not listed as siblings.
#[test]
fn a_repo_sessions_block_names_its_branch_and_its_siblings() {
    let f = fixture();
    f.branch(&f.widgets, "fix-login", 0);
    let own = f.branch(&f.widgets, "follow-up", 10);
    f.branch(&f.widgets, "docs", 20);
    f.branch(&f.gadgets, "client-work", 30);

    let context = f.repo_session_context(&own);

    assert!(
        context.contains("This branch, `follow-up`, is attached to repository `acme/widgets`.\n"),
        "{context}"
    );
    assert!(
        context.contains(
            "The project has other branches of this repository, each with its own worktree and \
             its own history of notes, commits and reviews, which is not part of this branch's \
             history:\n- `fix-login`\n- `docs`\nWork on this branch only."
        ),
        "{context}"
    );
    assert!(
        context.contains("Leave the other branches and their worktrees as they are"),
        "{context}"
    );
    // The repository itself is still not one of the "additional" ones, and
    // the other repository's branch is not a sibling.
    assert!(
        context.contains("Additional repositories in this project:\n- `acme/gadgets`\n"),
        "{context}"
    );
    assert!(!context.contains("client-work"), "{context}");
    assert_eq!(context.matches("`follow-up`").count(), 1, "{context}");
}

/// The same repository under two subpaths is two repo rows, and a branch
/// on one is no sibling of a branch on the other.
#[test]
fn a_branch_under_another_subpath_is_not_a_sibling() {
    let f = fixture();
    let root = f.branch(&f.widgets, "fix-login", 0);
    let api = ProjectRepo::new(
        &f.project.id,
        "acme/widgets",
        Some("packages/api".to_string()),
    );
    f.store.create_project_repo(&api, "api-work").unwrap();
    f.branch(&api, "api-work", 10);

    let context = f.repo_session_context(&root);

    assert!(
        context.contains("This branch is attached to repository `acme/widgets`.\n"),
        "{context}"
    );
    assert!(
        !context.contains("other branches of this repository"),
        "{context}"
    );
    assert!(
        context.contains("- `acme/widgets (subpath: packages/api)`"),
        "{context}"
    );
}

// =============================================================================
// The project session's block
// =============================================================================

/// The repo list names the branches of a repository that has several, as
/// the names `start_repo_session` takes. They are in the order the project
/// view shows them, which without stacks is newest first. A repository
/// with one branch keeps the line it had.
#[test]
fn the_project_sessions_repo_list_names_the_branches_of_a_repo_with_several() {
    let f = fixture();
    f.branch(&f.widgets, "fix-login", 0);
    f.branch(&f.widgets, "follow-up", 10);
    f.branch(&f.gadgets, "client-work", 20);

    let context = f.project_session_context();

    assert!(
        context.contains(
            "Repositories in this project:\n\
             - `acme/widgets` (primary)\n  \
             - Branches (name one as `branch` in `start_repo_session`): `follow-up`, \
             `fix-login`\n\
             - `acme/gadgets` — the client\n\n"
        ),
        "{context}"
    );
    // Each branch still has its own section under its repository.
    for heading in [
        "## Repository: acme/widgets\n\n### Branch: follow-up\n",
        "### Branch: fix-login\n",
        "## Repository: acme/gadgets\n\n### Branch: client-work\n",
    ] {
        assert!(context.contains(heading), "missing {heading:?}: {context}");
    }
}

/// With one branch per repository the list is what it was: no branch
/// names, and nothing about `branch`.
#[test]
fn the_project_sessions_repo_list_is_unchanged_with_one_branch_per_repo() {
    let f = fixture();
    f.branch(&f.widgets, "fix-login", 0);
    f.branch(&f.gadgets, "client-work", 10);

    let context = f.project_session_context();

    assert!(
        context.contains(
            "Repositories in this project:\n\
             - `acme/widgets` (primary)\n\
             - `acme/gadgets` — the client\n\n\
             ## Repository: acme/widgets\n"
        ),
        "{context}"
    );
    assert!(!context.contains("Branches ("), "{context}");
}

// =============================================================================
// The project session's instructions
// =============================================================================

fn instructions(is_remote: bool) -> String {
    build_project_session_action_instructions_with_pikchr_reference(
        is_remote,
        PIKCHR_GRAMMAR_URL,
        DRAFT,
    )
}

/// The coordinator is told how a branch is named, when the name can be
/// left out and what happens when it is left out with several, and about
/// the tool that adds a branch.
#[test]
fn the_local_prompt_explains_branch_addressing_and_the_add_branch_tool() {
    let guidance = PROJECT_SESSION_BRANCH_ADDRESSING_GUIDANCE;
    for phrase in [
        "A repo session runs on one branch, named by `repo`, `subpath` and `branch`",
        "While a repository has one branch here, `branch` can be left out",
        "`start_repo_session` needs `branch` and fails with the list of names without it",
        "its own history of notes, commits and reviews, and its own session queue",
    ] {
        assert!(guidance.contains(phrase), "missing {phrase:?}: {guidance}");
    }

    let local = instructions(false);
    assert!(
        local.contains(
            "- add_repo_branch: Use this when work in a repository that is already in the \
             project belongs on another branch of it"
        ),
        "{local}"
    );
    assert!(local.contains("`add_project_repo` refuses a repository the project already has"));
    // And how a branch is stacked on another with it.
    assert!(
        local.contains(
            "To stack the new branch on another branch of the project, pass that branch as \
             `base_branch`: it has to be pushed first"
        ),
        "{local}"
    );
    assert!(local.contains(
        "`add_project_repo`, `add_repo_branch` and `start_repo_session` are MCP tools, not \
         shell commands"
    ));
}

/// A remote project's repositories keep one branch each, so its
/// coordinator is told the tool is not for it and gets no addressing
/// rules it could never need.
#[test]
fn the_remote_prompt_says_a_repo_keeps_its_one_branch() {
    let remote = instructions(true);

    assert!(
        remote.contains(
            "- add_repo_branch: Not available in this project. A remote workspace has one \
             checkout per repository"
        ),
        "{remote}"
    );
    assert!(!remote.contains(PROJECT_SESSION_BRANCH_ADDRESSING_GUIDANCE));
    assert!(!remote.contains("belongs on another branch of it"));
    assert!(!remote.contains("To stack the new branch"));
}

/// Nothing in either prompt still says that a repository is one line of
/// work: earlier artifacts are in the history of a branch, not of a repo,
/// commit sessions queue per branch, and a review is of a branch.
#[test]
fn the_prompts_no_longer_equate_a_repository_with_one_branch() {
    let scope = PROJECT_SESSION_REPO_SESSION_SCOPE_GUIDANCE;
    assert!(scope.contains(
        "A session on another branch does not have that history, also when the two are \
         branches of one repository"
    ));
    assert!(scope.contains("only project notes reach every branch"));

    let independent = PROJECT_SESSION_INDEPENDENT_COMMIT_GUIDANCE;
    assert!(independent.starts_with("Commit sessions on one branch run one at a time"));
    assert!(independent.contains(
        "Sessions on different branches run side by side, also when they are branches of one \
         repository"
    ));

    for prompt in [instructions(false), instructions(true)] {
        for stale in [
            "new repo sessions in the same repo",
            "Commit sessions in one repository",
            "unfinished work in that repository",
            "the changes on a repo's branch",
        ] {
            assert!(!prompt.contains(stale), "still says {stale:?}: {prompt}");
        }
        assert!(prompt.contains("an AI code review of the changes on a branch"));
    }
}
