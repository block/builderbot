//! The create-PR pipeline for a stacked branch: the check of its parent
//! before anything runs, and what the agent is told about the stack.

use super::*;
use crate::store::{Branch, Project, ProjectRepo, RepoBadge, Workdir};
use crate::test_utils::stack_repos::{clone_of, commit};
use crate::test_utils::{run_git_in, TempDir, TempGitRepo};

const REPO: &str = "acme/widgets";

/// A project with `acme/widgets` attached, whose default branch is stored
/// as `main`.
struct Widgets {
    store: Store,
    project: Project,
    repo: ProjectRepo,
    /// Each branch is written later than the one before it.
    written: std::cell::Cell<i64>,
}

fn widgets() -> Widgets {
    let widgets = widgets_with_no_default_branch();
    widgets
        .store
        .create_repo_badge(&RepoBadge {
            github_repo: REPO.to_string(),
            subpath: String::new(),
            short_name: "w".to_string(),
            hue: 0.0,
            created_at: 0,
            pinned: false,
            pin_sort_order: None,
            default_branch: Some("main".to_string()),
        })
        .unwrap();
    widgets
}

fn widgets_with_no_default_branch() -> Widgets {
    let store = Store::in_memory().unwrap();
    let project = Project::named("Widget fixes");
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, REPO, None).primary();
    store.create_project_repo(&repo, "feat-a").unwrap();
    Widgets {
        store,
        project,
        repo,
        written: std::cell::Cell::new(0),
    }
}

impl Widgets {
    /// Write a branch on the repository. `prepare` finishes its row first.
    fn branch_with(&self, name: &str, base: &str, prepare: impl FnOnce(&mut Branch)) -> Branch {
        let mut branch = Branch::new(&self.project.id, name, base).with_project_repo(&self.repo.id);
        self.written.set(self.written.get() + 10);
        branch.created_at = self.written.get();
        prepare(&mut branch);
        self.store.create_branch(&branch).unwrap();
        branch
    }

    fn branch(&self, name: &str, base: &str) -> Branch {
        self.branch_with(name, base, |_| {})
    }

    /// A branch whose pull request GitHub last reported in `state`.
    fn branch_with_pr(&self, name: &str, base: &str, pr_number: u64, state: &str) -> Branch {
        self.branch_with(name, base, |branch| {
            branch.pr_number = Some(pr_number);
            branch.pr_state = Some(state.to_string());
        })
    }

    fn stack_of(&self, branch: &Branch) -> Result<Option<PrStack>, String> {
        PrStack::read(&self.store, branch)
    }

    /// The steps the pipeline is started with for `branch`: its stack is
    /// read, then the steps are built for it.
    fn steps_for(&self, branch: &Branch) -> Vec<PipelineStep> {
        let stack = self.stack_of(branch).expect("the parent is ready");
        build_create_pr_pipeline_steps(
            "pull request",
            git::branch_name_without_origin(&branch.base_branch),
            "",
            &branch.branch_name,
            &branch.branch_name,
            stack.as_ref(),
        )
    }

    /// Attach `worktree` as the checkout of `branch`.
    fn check_out(&self, branch: &Branch, worktree: &TempDir) {
        self.store
            .create_workdir(
                &Workdir::new(&self.project.id, worktree.path().to_str().unwrap())
                    .with_branch(&branch.id),
            )
            .unwrap();
    }
}

/// Every prompt the steps could hand an agent: the fetch's and the push's
/// hand-offs, and the one that creates the pull request.
fn prompts(steps: &[PipelineStep]) -> Vec<&str> {
    steps
        .iter()
        .filter_map(|step| match step {
            PipelineStep::AiHandoff {
                prompt_template, ..
            }
            | PipelineStep::Command {
                on_failure: FailureStrategy::HandoffToAi { prompt_template },
                ..
            } => Some(prompt_template.as_str()),
            PipelineStep::Command { .. } => None,
        })
        .collect()
}

fn commands(steps: &[PipelineStep]) -> Vec<&str> {
    steps
        .iter()
        .filter_map(|step| match step {
            PipelineStep::Command { command, .. } => Some(command.as_str()),
            PipelineStep::AiHandoff { .. } => None,
        })
        .collect()
}

/// The steps of a branch on `base` that is stacked on nothing.
fn unstacked_steps(branch: &str, base: &str) -> Vec<PipelineStep> {
    build_create_pr_pipeline_steps("pull request", base, "", branch, branch, None)
}

/// The requirements a stacked branch's prompt has that an unstacked one on
/// the same base does not: the lines after "Write a concise PR body".
fn stack_requirements<'a>(stacked: &'a str, unstacked: &str) -> &'a str {
    const BEFORE: &str = "- Write a concise PR body that summarizes the changes.";
    let start = stacked.find(BEFORE).expect("the body requirement") + BEFORE.len();
    let added = stacked.len() - unstacked.len();
    let requirements = &stacked[start..start + added];
    // Taking them out leaves the unstacked prompt, so nothing else differs.
    assert_eq!(
        format!(
            "{}{}",
            &stacked[..start],
            &stacked[start + requirements.len()..]
        ),
        unstacked
    );
    requirements
}

#[test]
fn a_branch_on_the_default_branch_has_no_stack_and_the_steps_it_had() {
    let widgets = widgets();
    let solo = widgets.branch("solo", "origin/main");
    // Other branches of the project, stacked or not, change nothing for it.
    let parent = widgets.branch_with_pr("feat-a", "origin/main", 101, "OPEN");
    widgets.branch("feat-b", "origin/feat-a");

    assert_eq!(widgets.stack_of(&solo), Ok(None));
    assert_eq!(widgets.stack_of(&parent), Ok(None));
    assert_eq!(
        serde_json::to_string(&widgets.steps_for(&solo)).unwrap(),
        serde_json::to_string(&unstacked_steps("solo", "main")).unwrap()
    );
}

/// The base of a branch is reported as an outside parent only once the
/// repository's default branch is known. Until then a branch whose base is
/// no project branch is told nothing about a stack.
#[test]
fn a_base_is_not_taken_for_a_stack_while_the_default_branch_is_unknown() {
    let widgets = widgets_with_no_default_branch();
    let branch = widgets.branch("feat-x", "origin/release");

    assert_eq!(widgets.stack_of(&branch), Ok(None));
}

#[test]
fn the_prompt_names_the_parent_pull_request_for_a_stacked_branch() {
    let widgets = widgets();
    widgets.branch_with_pr("feat-a", "origin/main", 101, "OPEN");
    let child = widgets.branch("feat-b", "origin/feat-a");

    let steps = widgets.steps_for(&child);
    let unstacked = unstacked_steps("feat-b", "feat-a");

    // The commands are those of any branch based on `feat-a`.
    assert_eq!(commands(&steps), commands(&unstacked));
    let stacked_prompts = prompts(&steps);
    assert_eq!(stacked_prompts.len(), 3);
    for (stacked, unstacked) in stacked_prompts.iter().zip(prompts(&unstacked)) {
        assert_eq!(
            stack_requirements(stacked, unstacked),
            "\n- This branch is stacked on `feat-a` (PR #101). The stack, from the bottom: \
             `main`, `feat-a` (PR #101), then this branch. The base of this pull request is \
             `feat-a`, not the repository's default branch: keep `--base feat-a`, and do not \
             retarget the pull request or rebase the branch onto another branch.\
             \n- Describe only this branch's own changes, the ones `feat-a` does not have. \
             Begin the PR body with the line `Stacked on #101`."
        );
        assert!(stacked.contains("gh pr create --base feat-a --head feat-b "));
        assert!(stacked.contains("Treat `origin/feat-a` as the comparison base."));
        assert_title_check_recognises_instructions(stacked);
    }
}

/// A pull request whose state has not been fetched yet may be open, so it
/// is named. The base is read with or without `origin/`.
#[test]
fn a_parent_pull_request_with_no_fetched_state_is_named() {
    let widgets = widgets();
    widgets.branch_with("feat-a", "main", |branch| branch.pr_number = Some(7));
    let child = widgets.branch("feat-b", "feat-a");

    let steps = widgets.steps_for(&child);

    let (_, prompt) = ai_prompt_at(&steps, 5);
    assert!(prompt.contains("stacked on `feat-a` (PR #7)."), "{prompt}");
    assert!(prompt.contains("the line `Stacked on #7`"), "{prompt}");
}

#[test]
fn the_prompt_gives_the_whole_stack_under_a_branch_from_the_bottom() {
    let widgets = widgets();
    widgets.branch_with_pr("feat-a", "origin/main", 101, "OPEN");
    widgets.branch_with_pr("feat-b", "origin/feat-a", 102, "OPEN");
    let top = widgets.branch("feat-c", "origin/feat-b");

    let steps = widgets.steps_for(&top);

    let (_, prompt) = ai_prompt_at(&steps, 5);
    assert!(
        prompt.contains(
            "This branch is stacked on `feat-b` (PR #102). The stack, from the bottom: \
             `main`, `feat-a` (PR #101), `feat-b` (PR #102), then this branch."
        ),
        "{prompt}"
    );
    assert!(prompt.contains("the line `Stacked on #102`"), "{prompt}");
    assert!(!prompt.contains("Stacked on #101"), "{prompt}");
}

/// With no pull request to name, the body names the branch. A closed pull
/// request is not one the branch is stacked on.
#[test]
fn a_parent_with_no_open_pull_request_is_named_as_a_branch() {
    for closed in [false, true] {
        let widgets = widgets();
        if closed {
            widgets.branch_with_pr("feat-a", "origin/main", 101, "CLOSED");
        } else {
            widgets.branch("feat-a", "origin/main");
        }
        let child = widgets.branch("feat-b", "origin/feat-a");

        let steps = widgets.steps_for(&child);

        for prompt in prompts(&steps) {
            assert!(
                prompt.contains(
                    "This branch is stacked on `feat-a`, which has no open pull request. \
                     The stack, from the bottom: `main`, `feat-a`, then this branch."
                ),
                "{prompt}"
            );
            assert!(
                prompt
                    .contains("Begin the PR body with a line that says it is stacked on `feat-a`."),
                "{prompt}"
            );
            assert!(!prompt.contains("#101"), "{prompt}");
        }
    }
}

/// A base that is neither the default branch nor a project branch is a
/// parent the project does not have. Nothing is known of its pull request
/// or of what it is based on.
#[test]
fn a_branch_stacked_on_a_branch_outside_the_project_is_told_so() {
    let widgets = widgets();
    let branch = widgets.branch("feat-x", "origin/release");
    let _checkout = crate::test_utils::default_branch_checkout::worktree_with_default_branch(
        &widgets.store,
        &branch,
        "main",
    );

    let steps = widgets.steps_for(&branch);

    let (_, prompt) = ai_prompt_at(&steps, 5);
    assert!(
        prompt.contains(
            "This branch is stacked on `release`, a branch this project does not have. \
             The stack, from the bottom: `release`, then this branch. The base of this \
             pull request is `release`, not the repository's default branch"
        ),
        "{prompt}"
    );
    assert!(
        prompt.contains("Begin the PR body with a line that says it is stacked on `release`."),
        "{prompt}"
    );
}

/// The precheck stops on a merged parent: a pull request onto a branch
/// whose own pull request is merged goes nowhere. The refusal says where
/// the branch belongs now, which is the parent's base.
#[test]
fn a_merged_parent_stops_the_pull_request_before_any_step() {
    let widgets = widgets();
    widgets.branch_with_pr("feat-a", "origin/main", 101, "MERGED");
    let child = widgets.branch("feat-b", "origin/feat-a");

    assert_eq!(
        widgets.stack_of(&child).unwrap_err(),
        "Retarget and restack first: 'feat-b' is based on 'feat-a' (PR #101), which has \
         been merged. Change this branch's base to 'main' and restack it, then create the \
         pull request. No pull request was created."
    );
    // A branch further up is stacked on `feat-b`, which is not merged.
    let top = widgets.branch("feat-c", "origin/feat-b");
    assert!(widgets.stack_of(&top).unwrap().is_some());
}

/// `feat-a` checked out in a clone of a scratch origin, one commit above
/// `main` and not pushed, with `feat-b` stacked on it in the store.
struct CheckedOutParent {
    widgets: Widgets,
    child: Branch,
    worktree: TempDir,
    _origin: TempDir,
}

fn checked_out_parent(local_name: &str) -> CheckedOutParent {
    let seed = TempGitRepo::new();
    seed.write_file("base.txt", "base\n");
    seed.commit("base");
    let origin = TempDir::new("create-pr-origin");
    run_git_in(
        seed.path(),
        &["clone", "--bare", ".", origin.path().to_str().unwrap()],
    );
    let worktree = clone_of(origin.path(), "create-pr-parent");
    run_git_in(worktree.path(), &["checkout", "-b", local_name]);
    commit(worktree.path(), "a.txt", "a 1");

    let widgets = widgets();
    let parent = widgets.branch_with_pr(local_name, "origin/main", 101, "OPEN");
    widgets.check_out(&parent, &worktree);
    let child = widgets.branch("feat-b", "origin/feat-a");
    CheckedOutParent {
        widgets,
        child,
        worktree,
        _origin: origin,
    }
}

impl CheckedOutParent {
    fn git(&self, args: &[&str]) -> String {
        run_git_in(self.worktree.path(), args)
    }

    fn stack(&self) -> Result<Option<PrStack>, String> {
        self.widgets.stack_of(&self.child)
    }
}

const PUSH_FIRST: &str = "Push 'feat-a' first: it has commits that are not on origin, and a \
                          pull request for 'feat-b' is compared against origin/feat-a. No pull \
                          request was created.";

#[test]
fn a_parent_that_was_never_pushed_stops_the_pull_request() {
    let parent = checked_out_parent("feat-a");

    assert_eq!(parent.stack().unwrap_err(), PUSH_FIRST);
}

#[test]
fn a_parent_with_a_commit_origin_lacks_stops_the_pull_request_until_it_is_pushed() {
    let parent = checked_out_parent("feat-a");
    parent.git(&["push", "origin", "feat-a"]);
    assert!(parent.stack().unwrap().is_some());

    commit(parent.worktree.path(), "a-2.txt", "a 2");
    assert_eq!(parent.stack().unwrap_err(), PUSH_FIRST);

    parent.git(&["push", "origin", "feat-a"]);
    assert!(parent.stack().unwrap().is_some());
}

/// A parent checked out under a de-duplicated name is found by the branch
/// it pushes to, and that is the branch the pull request is compared
/// against.
#[test]
fn a_de_duplicated_parent_is_asked_about_under_its_name_on_origin() {
    let parent = checked_out_parent("feat-a-2");
    parent.git(&["push", "origin", "feat-a-2:feat-a"]);
    parent.git(&["config", "branch.feat-a-2.remote", "origin"]);
    parent.git(&["config", "branch.feat-a-2.merge", "refs/heads/feat-a"]);
    let steps = parent.widgets.steps_for(&parent.child);
    let (_, prompt) = ai_prompt_at(&steps, 5);
    assert!(
        prompt.contains("stacked on `feat-a` (PR #101)."),
        "{prompt}"
    );

    commit(parent.worktree.path(), "a-2.txt", "a 2");

    assert_eq!(
        parent.stack().unwrap_err(),
        "Push 'feat-a-2' first: it has commits that are not on origin, and a pull request \
         for 'feat-b' is compared against origin/feat-a. No pull request was created."
    );
}

/// The pipeline reads the stack before it builds its steps, off the
/// runtime, and a refusal is the command's error: no session is started.
#[test]
fn the_pipeline_checks_the_parent_before_it_builds_or_starts_anything() {
    let source = include_str!("../create_pr.rs");
    let start = source
        .find("pub(crate) async fn start_create_pr_pipeline_for_branch(")
        .expect("the pipeline's entry point");
    let body = &source[start..];
    let at = |needle: &str| {
        body.find(needle)
            .unwrap_or_else(|| panic!("`{needle}` in the entry point"))
    };

    let read = at("store::store_blocking(move || PrStack::read(&store, &branch))");
    assert!(read < at("build_create_pr_pipeline_steps("));
    assert!(read < at("resolve_remote_branch("));
    assert!(read < at("start_pipeline_for_branch("));
    assert!(at("stack.as_ref(),") > at("build_create_pr_pipeline_steps("));
    // The join error and the refusal both end the command.
    assert!(body[read..].contains(".map_err(|e| format!(\"create_pr stack check failed: {e}\"))??"));
}
