//! What the two project information blocks say about a stack, built by the
//! functions sessions are started with against an in-memory store.

use super::super::{build_project_context, build_project_session_context};
use super::*;
use crate::store::{Branch, Workdir};
use crate::test_utils::default_branch_checkout::worktree_with_default_branch;
use crate::test_utils::stack_project::StackProject;
use crate::test_utils::TempGitRepo;

fn repo_session_context(project: &StackProject, branch: &Branch) -> String {
    build_project_context(&project.store, &project.project, branch)
}

fn project_session_context(project: &StackProject) -> String {
    build_project_session_context(&project.store, &project.project)
}

/// What a repo session is told to do about the branch it is stacked on.
fn compare_line(name: &str) -> String {
    format!(
        "Its diff, its pull request and its reviews are read against `origin/{name}`, so compare \
         against that. What `{name}` changes is that branch's work and not this one's. Do not \
         rebase this branch onto another branch or change its base unless the user explicitly \
         asks."
    )
}

// =============================================================================
// The repo session's block
// =============================================================================

/// A stacked branch is told what it is stacked on, with the parent's pull
/// request and what that targets, and what to compare against. The lines
/// follow the ones about the branch and its repository.
#[test]
fn a_stacked_branch_is_told_what_it_is_stacked_on() {
    let project = StackProject::new();
    project.branch_with_pr("feat-a", "origin/main", 101, "OPEN");
    let child = project.branch("feat-b", "origin/feat-a");

    let context = repo_session_context(&project, &child);

    assert_eq!(
        context,
        format!(
            "You are working in project \"Widgets\".\n\
             This branch, `feat-b`, is attached to repository `acme/widgets`.\n\
             The project has other branches of this repository, each with its own worktree \
             and its own history of notes, commits and reviews, which is not part of this \
             branch's history:\n\
             - `feat-a`\n\
             Work on this branch only. Leave the other branches and their worktrees as they \
             are unless the user explicitly asks otherwise.\n\
             This branch is stacked on `feat-a` (PR #101, open), which targets `main`: its \
             base is `origin/feat-a`, not the repository's default branch.\n\
             {}\n\
             No additional repositories are currently attached to this project.\n\
             You may inspect related repositories for context when relevant. Unless the user \
             explicitly asks for cross-repo changes, only modify files and create commits in \
             this branch's repository.",
            compare_line("feat-a")
        )
    );
}

/// A branch on its repository's default branch with nothing stacked on it
/// reads as it did before stacks: alone in its project, and beside a stack
/// it is no part of.
#[test]
fn a_root_branchs_block_is_unchanged() {
    let project = StackProject::new();
    let only = project.branch("feat-a", "origin/main");

    assert_eq!(
        repo_session_context(&project, &only),
        "You are working in project \"Widgets\".\n\
         This branch is attached to repository `acme/widgets`.\n\
         No additional repositories are currently attached to this project.\n\
         You may inspect related repositories for context when relevant. Unless the user \
         explicitly asks for cross-repo changes, only modify files and create commits in this \
         branch's repository."
    );

    // A stack beside it: `docs` is still told only about its siblings.
    project.branch("feat-b", "origin/feat-a");
    let docs = project.branch("docs", "origin/main");
    let context = repo_session_context(&project, &docs);
    assert_eq!(
        context,
        "You are working in project \"Widgets\".\n\
         This branch, `docs`, is attached to repository `acme/widgets`.\n\
         The project has other branches of this repository, each with its own worktree and \
         its own history of notes, commits and reviews, which is not part of this branch's \
         history:\n\
         - `feat-a`\n\
         - `feat-b`\n\
         Work on this branch only. Leave the other branches and their worktrees as they are \
         unless the user explicitly asks otherwise.\n\
         No additional repositories are currently attached to this project.\n\
         You may inspect related repositories for context when relevant. Unless the user \
         explicitly asks for cross-repo changes, only modify files and create commits in this \
         branch's repository."
    );
}

/// The branch at the bottom of a stack is told which branches are stacked
/// on it, oldest first with their pull requests, and what rewriting its
/// pushed commits does to them. It is stacked on nothing itself.
#[test]
fn a_branch_is_told_what_is_stacked_on_it() {
    let project = StackProject::new();
    let bottom = project.branch("feat-a", "origin/main");
    project.branch_on(&project.repo, "feat-b", "origin/feat-a", |branch| {
        branch.pr_number = Some(102);
        branch.pr_state = Some("OPEN".to_string());
        branch.pr_draft = Some(true);
    });
    project.branch("feat-c", "feat-a");
    // A grandchild is stacked on `feat-b`, not on `feat-a`.
    project.branch("feat-d", "origin/feat-b");

    let context = repo_session_context(&project, &bottom);

    assert!(
        context.contains(
            "\nStacked on this branch: `feat-b` (PR #102, draft), `feat-c`. They are read \
             against this branch as it is on origin. Rewriting commits this branch has already \
             pushed (an amend, a rebase or a squash) leaves them carrying the old commits until \
             they are restacked, so do not rewrite pushed commits unless the user explicitly \
             asks.\nNo additional repositories"
        ),
        "{context}"
    );
    assert!(!context.contains("This branch is stacked on"), "{context}");
    assert!(
        !context.contains("feat-d` (") && !context.contains(", `feat-d`"),
        "{context}"
    );
}

/// A branch in the middle of a stack gets both: what it is on, then what
/// is on it.
#[test]
fn a_branch_in_the_middle_is_told_both() {
    let project = StackProject::new();
    project.branch("feat-a", "origin/main");
    let middle = project.branch("feat-b", "origin/feat-a");
    project.branch_with_pr("feat-c", "origin/feat-b", 103, "OPEN");

    let lines = repo_session_lines(
        &ProjectStacks::read(&project.store, &project.project.id).unwrap(),
        &middle,
    );

    assert_eq!(lines.len(), 3, "{lines:?}");
    // The parent has no pull request, so none is named.
    assert_eq!(
        lines[0],
        "This branch is stacked on `feat-a`, which targets `main`: its base is \
         `origin/feat-a`, not the repository's default branch."
    );
    assert_eq!(lines[1], compare_line("feat-a"));
    assert!(
        lines[2].starts_with("Stacked on this branch: `feat-c` (PR #103, open). "),
        "{lines:?}"
    );
}

/// A parent whose pull request is merged is named as merged, and the
/// branch is told that retargeting and restacking are the user's to do.
#[test]
fn a_merged_parent_is_left_to_the_user() {
    let project = StackProject::new();
    project.branch_with_pr("feat-a", "origin/main", 101, "MERGED");
    let child = project.branch("feat-b", "origin/feat-a");

    let context = repo_session_context(&project, &child);

    assert!(
        context.contains("This branch is stacked on `feat-a` (PR #101, merged), which targets"),
        "{context}"
    );
    assert!(
        context.contains(
            "\n`feat-a` has been merged, so this branch is due to be retargeted onto `main` \
             and restacked. That is done in the Staged app: leave it to the user.\n"
        ),
        "{context}"
    );

    // An open parent says nothing of the kind.
    let open = StackProject::new();
    open.branch_with_pr("feat-a", "origin/main", 101, "OPEN");
    let child = open.branch("feat-b", "origin/feat-a");
    assert!(!repo_session_context(&open, &child).contains("has been merged"));
}

/// A base the project does not have, and that is not the repository's
/// default branch, is named as an outside branch. While the default
/// branch is not known the base is not taken for one.
#[test]
fn a_base_outside_the_project_is_named_as_one() {
    let project = StackProject::new();
    let hotfix = project.branch("hotfix", "origin/release");
    let _checkout = project.checkout(&hotfix);

    let context = repo_session_context(&project, &hotfix);

    assert!(
        context.contains(&format!(
            "\nThis branch is stacked on `release`, a branch this project does not have: its \
             base is `origin/release`, not the repository's default branch.\n{}\n",
            compare_line("release")
        )),
        "{context}"
    );

    // Another repository, whose default branch is not stored.
    let gadgets = project.attach("acme/gadgets", None);
    let unknown = project.branch_on(&gadgets, "client", "origin/develop", |_| {});
    assert!(!repo_session_context(&project, &unknown).contains("stacked"));
}

/// The repository's default branch attached as a branch is its own base.
/// It is no parent: a branch based on the default branch beside it is told
/// nothing of a stack, and neither is the default branch or the project
/// session.
#[test]
fn the_default_branch_attached_as_a_branch_stacks_nothing() {
    let project = StackProject::new();
    let main = project.branch("main", "origin/main");
    let feature = project.branch("feat-a", "origin/main");

    for branch in [&main, &feature] {
        let context = repo_session_context(&project, branch);
        assert!(!context.contains("tacked"), "{context}");
    }
    let context = project_session_context(&project);
    assert!(!context.contains(PROJECT_SESSION_NOTICE), "{context}");
    for absent in ["tacked", "Base: "] {
        assert!(!context.contains(absent), "says {absent:?}: {context}");
    }

    // A branch on `feat-a` is still stacked, on `feat-a` alone.
    let child = project.branch("feat-b", "origin/feat-a");
    let context = repo_session_context(&project, &child);
    assert!(
        context.contains("\nThis branch is stacked on `feat-a`"),
        "{context}"
    );
    assert!(!context.contains("stacked on `main`"), "{context}");
}

/// The stored default branch can be the `main` detection falls back to. In
/// a repository whose default branch is `develop`, a branch based on
/// `develop` is on the default branch. Its checkout says `develop`, so the
/// stored `main` is not taken for the default branch, and the branch is
/// told nothing of a stack.
#[test]
fn a_fallback_default_branch_puts_no_stack_wording_in_a_session() {
    // The fixture stores `main` for `acme/widgets`.
    let project = StackProject::new();
    let feature = project.branch("feature", "origin/develop");
    let _checkout = worktree_with_default_branch(&project.store, &feature, "develop");

    let context = repo_session_context(&project, &feature);
    assert!(!context.contains("tacked"), "{context}");
    let context = project_session_context(&project);
    assert!(!context.contains("tacked"), "{context}");

    // With no checkout to ask, the stored value is not taken for fact
    // either way.
    let unchecked = project.branch("other", "origin/develop");
    assert!(!repo_session_context(&project, &unchecked).contains("tacked"));
}

/// A parent checked out under a de-duplicated name is named by its name on
/// origin, which is the base, and by the name the project has it under.
#[test]
fn a_de_duplicated_parent_goes_by_both_names() {
    let scratch = TempGitRepo::new();
    scratch.write_file("a.txt", "one\n");
    scratch.commit("first");
    scratch.run_git(&["branch", "feature-x-2"]);
    scratch.run_git(&["config", "branch.feature-x-2.remote", "origin"]);
    scratch.run_git(&["config", "branch.feature-x-2.merge", "refs/heads/feature-x"]);

    let project = StackProject::new();
    let imported = project.branch_with_pr("feature-x-2", "origin/main", 7, "OPEN");
    project
        .store
        .create_workdir(
            &Workdir::new(&project.project.id, scratch.path().to_str().unwrap())
                .with_branch(&imported.id),
        )
        .unwrap();
    let child = project.branch("child", "origin/feature-x");

    let context = repo_session_context(&project, &child);

    assert!(
        context.contains(
            "This branch is stacked on `feature-x` (PR #7, open), which targets `main`: its \
             base is `origin/feature-x`, not the repository's default branch. In this project \
             that branch is named `feature-x-2`.\n"
        ),
        "{context}"
    );
    // The project session names the parent as `start_repo_session` takes it.
    let context = project_session_context(&project);
    assert!(
        context.contains("Stacked on `feature-x-2` (PR #7, open). Base: `origin/feature-x`."),
        "{context}"
    );
}

/// A branch under one subpath of a repository can be stacked on a branch
/// under another. It has no sibling on its own repo row, and is told about
/// the stack all the same.
#[test]
fn a_parent_under_another_subpath_is_named() {
    let project = StackProject::new();
    project.branch("feat-a", "origin/main");
    let api = project.attach("acme/widgets", Some("packages/api"));
    let child = project.branch_on(&api, "api-work", "origin/feat-a", |_| {});

    let context = repo_session_context(&project, &child);

    assert!(
        context.contains(
            "This branch is attached to repository `acme/widgets (subpath: packages/api)`.\n\
             This branch is stacked on `feat-a`, which targets `main`"
        ),
        "{context}"
    );
}

// =============================================================================
// The project session's block
// =============================================================================

/// The branches of a repository are listed in stack order: a stack is one
/// block with a branch after the one it is stacked on, and blocks run
/// newest first, as the project view has them. Both the repo list and the
/// branch sections follow it.
#[test]
fn the_project_session_lists_branches_in_stack_order() {
    let project = StackProject::new();
    project.branch("feat-a", "origin/main");
    project.branch("docs", "origin/main");
    project.branch("feat-b", "origin/feat-a");
    project.branch("tidy", "origin/main");
    project.branch("feat-c", "origin/feat-b");

    let context = project_session_context(&project);

    assert!(
        context.contains(
            "- `acme/widgets` (primary)\n  \
             - Branches (name one as `branch` in `start_repo_session`): `feat-a`, `feat-b`, \
             `feat-c`, `tidy`, `docs`\n"
        ),
        "{context}"
    );
    let headings: Vec<_> = context
        .lines()
        .filter_map(|line| line.strip_prefix("### Branch: "))
        .collect();
    assert_eq!(headings, ["feat-a", "feat-b", "feat-c", "tidy", "docs"]);
}

/// A project with a stack says once what a stack is, after the repo list,
/// and each branch in one carries its base, its pull request with its
/// state, what it is stacked on and what is stacked on it. A branch in no
/// stack carries nothing.
#[test]
fn the_project_session_describes_each_branch_in_a_stack() {
    let project = StackProject::new();
    project.branch_with_pr("feat-a", "origin/main", 101, "OPEN");
    project.branch_with_pr("feat-b", "origin/feat-a", 102, "CLOSED");
    project.branch("feat-c", "origin/feat-b");
    project.branch("docs", "origin/main");
    let hotfix = project.branch("hotfix", "origin/release");
    let _checkout = project.checkout(&hotfix);

    let context = project_session_context(&project);

    assert_eq!(context.matches(PROJECT_SESSION_NOTICE).count(), 1);
    assert!(
        context.contains(&format!(
            "`hotfix`, `docs`, `feat-a`, `feat-b`, `feat-c`\n\n{PROJECT_SESSION_NOTICE}\n\n\
             ## Repository: acme/widgets\n"
        )),
        "{context}"
    );
    for section in [
        "### Branch: feat-a\n\nBase: `origin/main`. Its pull request is PR #101, open. Stacked \
         on it: `feat-b` (PR #102, closed).\n\nNo activity on this branch yet.",
        "### Branch: feat-b\n\nStacked on `feat-a` (PR #101, open). Base: `origin/feat-a`. Its \
         pull request is PR #102, closed. Stacked on it: `feat-c`.\n\n",
        "### Branch: feat-c\n\nStacked on `feat-b` (PR #102, closed). Base: `origin/feat-b`. \
         It has no pull request.\n\n",
        "### Branch: hotfix\n\nStacked on `release`, a branch this project does not have. \
         Base: `origin/release`. It has no pull request.\n\n",
        "### Branch: docs\n\nNo activity on this branch yet.",
    ] {
        assert!(context.contains(section), "missing {section:?}: {context}");
    }
}

/// A project with no stacks is told nothing about them, and its branches
/// carry no stack line.
#[test]
fn a_project_with_no_stacks_says_nothing_of_them() {
    let project = StackProject::new();
    project.branch_with_pr("feat-a", "origin/main", 101, "OPEN");
    project.branch("docs", "origin/main");

    let context = project_session_context(&project);

    assert!(!context.contains(PROJECT_SESSION_NOTICE), "{context}");
    for absent in ["tacked", "Base: ", "pull request is"] {
        assert!(!context.contains(absent), "says {absent:?}: {context}");
    }
    assert!(
        context.contains("### Branch: docs\n\nNo activity on this branch yet."),
        "{context}"
    );
}

/// The notice says what a stack is, the order the branches are in, and
/// that restacking is the user's, in the app.
#[test]
fn the_notice_explains_a_stack_to_the_coordinator() {
    for phrase in [
        "based on another branch instead of its repository's default branch",
        "listed below in stack order, a branch after the one it is stacked on",
        "Plan work on a stack from the bottom up",
        "only when it is restacked, which the user does in the Staged app",
        "must not rebase a stacked branch onto another branch or change its base",
    ] {
        assert!(
            PROJECT_SESSION_NOTICE.contains(phrase),
            "missing {phrase:?}"
        );
    }
}

/// Both callers that start a repo session build its block on the blocking
/// pool: reading the stacks can spawn git.
#[test]
fn a_sessions_block_is_built_off_the_runtime() {
    let source = include_str!("../../session_commands.rs");
    let helper = "async fn project_context_at_session_start(";
    let body = &source[source.find(helper).expect(helper)..];
    let body = &body[..body.find("\n}\n").expect("the helper's end")];
    assert!(
        body.contains("spawn_blocking(move || build_project_context(&store, &project, &branch))"),
        "{body}"
    );
    assert_eq!(
        source
            .matches("let project_information = project_context_at_session_start(")
            .count(),
        2,
        "both session starts go through the helper"
    );
    assert!(!source.contains("let project_information = build_project_context("));
}
