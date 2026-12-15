//! Tests for `add_repo_branch`: what the call asks of the shared add, the
//! row it leaves and how the branch is addressed afterwards, the reply,
//! and what the agent is told about the tool.
//!
//! The tool holds a concrete app handle and cannot be driven under the
//! mock runtime, and its request is resolved against GitHub. So these
//! exercise the pieces it is made of with the store it would use, stand in
//! for the GitHub step with the request it produces for a new branch, and
//! pin the order the tool calls the pieces in on its source.

use super::super::repo_target::resolve_repo_target;
use super::*;
use crate::project_commands::{add_project_branch_impl, AddProjectBranchRequest};
use crate::store::{Project, ProjectLocation, Workdir};

/// A local project holding `acme/widgets` on one branch, `fix-login`, with
/// its worktree.
struct Widgets {
    store: Store,
    project: Project,
    repo: ProjectRepo,
}

fn widgets() -> Widgets {
    let store = Store::in_memory().unwrap();
    let project = Project::new("acme/widgets");
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, "acme/widgets", None).primary();
    store.create_project_repo(&repo, "fix-login").unwrap();
    let mut branch =
        Branch::new(&project.id, "fix-login", "origin/main").with_project_repo(&repo.id);
    branch.created_at = 1_000;
    store.create_branch(&branch).unwrap();
    let f = Widgets {
        store,
        project,
        repo,
    };
    f.give_worktree(&branch);
    f
}

impl Widgets {
    fn give_worktree(&self, branch: &Branch) {
        let path = format!("/tmp/staged-add-branch-{}", branch.branch_name);
        let workdir = Workdir::new(&self.project.id, &path).with_branch(&branch.id);
        self.store.create_workdir(&workdir).unwrap();
    }

    fn ask(&self, params: &AddRepoBranchParams) -> Result<(ProjectRepo, ControlAddBranch), String> {
        add_branch_ask(&self.store, &self.project.id, params)
    }

    /// The write the tool makes once GitHub has been asked: what
    /// `control_add_branch_request` returns for a name that is new to the
    /// repository, with the base the caller gave.
    fn write(&self, ask: ControlAddBranch) -> Result<Branch, String> {
        add_project_branch_impl(
            &self.store,
            &self.project.id,
            AddProjectBranchRequest {
                project_repo_id: ask.project_repo_id,
                branch_name: ask.branch_name.expect("a branch name"),
                pr_number: ask.pr_number,
                // Given, so the write does not ask `gh` for the default.
                default_branch: Some(ask.base.unwrap_or_else(|| "main".to_string())),
                ..Default::default()
            },
        )
    }

    fn start_target(&self, branch: Option<&str>) -> Result<String, String> {
        resolve_repo_target(&self.store, &self.project.id, "acme/widgets", None, branch)
            .map(|target| target.branch.branch_name)
    }
}

fn params(arguments: serde_json::Value) -> AddRepoBranchParams {
    serde_json::from_value(arguments).expect("add_repo_branch arguments")
}

/// The call names the repo row the way `start_repo_session` does, and the
/// request carries the row's id, the name without surrounding whitespace
/// and the base as given. It never asks for a pull request by number.
#[test]
fn the_ask_names_the_projects_repo_row_and_the_branch() {
    let f = widgets();

    let (repo, ask) = f
        .ask(&params(serde_json::json!({
            "repo": "acme/widgets",
            "branch_name": " follow-up ",
            "base_branch": "develop",
        })))
        .unwrap();

    assert_eq!(repo.id, f.repo.id);
    assert_eq!(ask.project_repo_id, f.repo.id);
    assert_eq!(ask.branch_name.as_deref(), Some("follow-up"));
    assert_eq!(ask.base.as_deref(), Some("develop"));
    assert_eq!(ask.pr_number, None);

    // No base: the resolver picks the repository's default.
    let (_, ask) = f
        .ask(&params(
            serde_json::json!({"repo": "acme/widgets", "branch_name": "follow-up"}),
        ))
        .unwrap();
    assert_eq!(ask.base, None);
}

/// A repository the project does not have cannot be given a branch: the
/// refusal lists the ones it has, and nothing is written. The subpath is
/// part of the address.
#[test]
fn a_repo_the_project_does_not_have_is_refused() {
    let f = widgets();

    let error = f
        .ask(&params(
            serde_json::json!({"repo": "acme/gadgets", "branch_name": "follow-up"}),
        ))
        .unwrap_err();
    assert!(
        error.contains("Repository 'acme/gadgets' with subpath None not found in project"),
        "{error}"
    );
    assert!(error.contains("Available repos: acme/widgets"), "{error}");

    let error = f
        .ask(&params(serde_json::json!({
            "repo": "acme/widgets",
            "subpath": "packages/api",
            "branch_name": "follow-up",
        })))
        .unwrap_err();
    assert!(error.contains("not found in project"), "{error}");
}

/// A later branch cannot take the name inferred from the project's, so a
/// blank name is refused here, before GitHub is asked anything.
#[test]
fn a_blank_branch_name_is_refused() {
    let f = widgets();

    let error = f
        .ask(&params(
            serde_json::json!({"repo": "acme/widgets", "branch_name": "  "}),
        ))
        .unwrap_err();

    assert!(error.contains("`branch_name` is required"), "{error}");
    assert!(
        error.contains("'acme/widgets' already has a branch"),
        "{error}"
    );
}

/// The branch is written on the repo row the call named, beside the one
/// the repository was added with. From then on the repository needs
/// `branch`: a call without it is refused with both names, and each name
/// reaches its own branch once the new one has its worktree.
#[test]
fn an_added_branch_sits_beside_the_first_and_both_are_addressed_by_name() {
    let f = widgets();
    assert_eq!(f.start_target(None).as_deref(), Ok("fix-login"));
    let (_, ask) = f
        .ask(&params(serde_json::json!({
            "repo": "acme/widgets",
            "branch_name": "follow-up",
            "base_branch": "develop",
        })))
        .unwrap();

    let branch = f.write(ask).unwrap();

    assert_eq!(branch.branch_name, "follow-up");
    assert_eq!(branch.base_branch, "origin/develop");
    assert_eq!(branch.project_repo_id.as_deref(), Some(f.repo.id.as_str()));
    assert_eq!(branch.workspace_name, None);
    // The repo row is the one it was: nothing was attached a second time.
    assert_eq!(f.store.list_project_repos(&f.project.id).unwrap().len(), 1);

    let error = f.start_target(None).unwrap_err();
    assert!(
        error.contains("has several branches in this project: `fix-login`, `follow-up`."),
        "{error}"
    );
    assert_eq!(
        f.start_target(Some("fix-login")).as_deref(),
        Ok("fix-login")
    );
    // The write leaves the worktree to the tool's setup step, and no
    // session starts on the branch before that has made it.
    let error = f.start_target(Some("follow-up")).unwrap_err();
    assert!(
        error.contains("No worktree found for branch 'follow-up'"),
        "{error}"
    );
    f.give_worktree(&branch);
    assert_eq!(
        f.start_target(Some("follow-up")).as_deref(),
        Ok("follow-up")
    );
}

/// The shared write's refusals reach the tool: a name the repository has
/// in the project already, and a remote project. Neither writes a branch.
#[test]
fn the_shared_refusals_hold_for_the_tool() {
    let f = widgets();
    let again = || {
        f.ask(&params(
            serde_json::json!({"repo": "acme/widgets", "branch_name": "fix-login"}),
        ))
        .unwrap()
        .1
    };

    let error = f.write(again()).unwrap_err();
    assert!(error.contains("fix-login"), "{error}");
    assert_eq!(f.start_target(None).as_deref(), Ok("fix-login"));

    f.store
        .update_project(
            &f.project.id,
            &f.project.name,
            f.project.github_repo.as_deref(),
            &ProjectLocation::Remote,
            None,
        )
        .unwrap();
    let (_, ask) = f
        .ask(&params(
            serde_json::json!({"repo": "acme/widgets", "branch_name": "follow-up"}),
        ))
        .unwrap();
    let error = f.write(ask).unwrap_err();
    assert!(
        error.contains("a workspace has one checkout per repository"),
        "{error}"
    );
    assert_eq!(f.start_target(None).as_deref(), Ok("fix-login"));
}

// ---------------------------------------------------------------------------
// The reply
// ---------------------------------------------------------------------------

fn added(name: &str) -> (ProjectRepo, Branch) {
    let repo = ProjectRepo::new("project", "acme/widgets", Some("packages/api".to_string()));
    let branch = Branch::new("project", name, "origin/main").with_project_repo(&repo.id);
    (repo, branch)
}

/// The reply names the branch as `start_repo_session` takes it and says
/// that the repository's sessions need `branch` from now on. It promises
/// setup actions only when they can run.
#[test]
fn the_reply_says_how_to_address_the_new_branch() {
    let (repo, branch) = added("follow-up");

    let with_actions = added_branch_reply(
        &repo,
        &branch,
        &BranchSetup::WorktreeReady {
            runs_setup_actions: true,
        },
    );
    assert!(
        with_actions.starts_with(
            "Added branch `follow-up` to acme/widgets (subpath: packages/api) in this project \
             — the worktree is ready; setup actions are running in the background."
        ),
        "{with_actions}"
    );
    assert!(
        with_actions.contains("pass `branch` to start_repo_session: \"follow-up\" for this one"),
        "{with_actions}"
    );

    let without_actions = added_branch_reply(
        &repo,
        &branch,
        &BranchSetup::WorktreeReady {
            runs_setup_actions: false,
        },
    );
    assert!(
        without_actions.contains("the worktree is ready"),
        "{without_actions}"
    );
    assert!(
        !without_actions.contains("setup actions"),
        "{without_actions}"
    );

    // A branch that came with its open pull request says so.
    let reply = added_branch_reply(
        &repo,
        &branch.clone().with_pr(42),
        &BranchSetup::WorktreeReady {
            runs_setup_actions: false,
        },
    );
    assert!(
        reply.starts_with("Added branch `follow-up` (pull request #42) to acme/widgets"),
        "{reply}"
    );
}

/// A branch whose worktree could not be made is in the project all the
/// same. The reply says so, with the cause, and does not call it ready:
/// the agent must know that no session can start on it and that the
/// repository's other branches now have to be named.
#[test]
fn the_reply_reports_a_failed_worktree_as_one() {
    let (repo, branch) = added("follow-up");

    let reply = added_branch_reply(
        &repo,
        &branch,
        &BranchSetup::WorktreeFailed("worktree setup failed: no such base".to_string()),
    );

    assert!(
        reply.contains("(worktree setup failed: no such base)"),
        "{reply}"
    );
    assert!(!reply.contains("the worktree is ready"), "{reply}");
    assert!(
        reply.contains("in the project without a worktree"),
        "{reply}"
    );
    assert!(reply.contains("no session can start on it"), "{reply}");
    assert!(
        reply.contains("pass `branch` to start_repo_session"),
        "{reply}"
    );
}

// ---------------------------------------------------------------------------
// What the agent is told about the tool
// ---------------------------------------------------------------------------

/// `add_repo_branch` is a tool of its own with a required name, and the
/// two add tools each say which one is for what: `add_project_repo`
/// refuses a repository the project has and points here.
#[test]
fn the_tool_is_offered_beside_add_project_repo_and_each_names_the_other() {
    let router = ProjectToolsHandler::tool_router();
    let tool = router.get("add_repo_branch").expect("add_repo_branch tool");
    let required = tool.input_schema["required"]
        .as_array()
        .expect("required list");
    for field in ["repo", "branch_name"] {
        assert!(
            required.iter().any(|name| name == field),
            "{field} must be required: {required:?}"
        );
    }
    for field in ["subpath", "base_branch"] {
        assert!(
            !required.iter().any(|name| name == field),
            "{field} must stay optional: {required:?}"
        );
    }
    // No overload: the branch tool attaches no repository, and takes none
    // of the arguments that describe one.
    let properties = tool.input_schema["properties"]
        .as_object()
        .expect("properties");
    for field in ["github_repo", "reason"] {
        assert!(
            !properties.contains_key(field),
            "{field} is add_project_repo's"
        );
    }

    let description = tool.description.as_deref().expect("description");
    assert_eq!(description, DESCRIPTION);
    for phrase in [
        "a repository that is already in the current project",
        "use `add_project_repo` instead",
        "Each branch has its own worktree",
        "A name the repository already has in the project is refused",
        "Not available in a remote project",
        "`start_repo_session` calls for it must pass `branch`",
    ] {
        assert!(
            description.contains(phrase),
            "missing {phrase:?}: {description}"
        );
    }

    let add_repo = router
        .get("add_project_repo")
        .and_then(|tool| tool.description.as_deref())
        .expect("add_project_repo description");
    assert!(
        add_repo.contains("A repository the project already has is refused"),
        "{add_repo}"
    );
    assert!(add_repo.contains("use `add_repo_branch`"), "{add_repo}");
}

/// `add_project_repo`'s refusal of an attached repository carries the
/// hint, and any other refusal reads as it did.
#[test]
fn add_project_repos_refusal_points_at_the_branch_tool() {
    use super::super::add_repo_error;

    assert_eq!(add_repo_error("boom", None), "Error adding repo: boom");
    assert_eq!(
        add_repo_error(
            "Repository 'acme/widgets' is already attached to this project.",
            Some("Its branch there is `fix-login`. To work on another branch, …"),
        ),
        "Error adding repo: Repository 'acme/widgets' is already attached to this project. \
         Its branch there is `fix-login`. To work on another branch, …"
    );
}

/// The tool resolves the request before it writes, writes through the
/// shared body, and makes the worktree before it replies. Both add tools
/// set their branch up through the one helper. Pinned by source text: see
/// the module docs.
#[test]
fn the_tool_resolves_then_writes_then_sets_up() {
    let source = include_str!("../add_branch.rs");
    let start = "pub(super) async fn add_repo_branch_now(";
    let body = &source[source.find(start).expect(start)..];
    let body = &body[..body.find("#[cfg(test)]").expect("the tests module")];
    let position = |needle: &str| {
        body.find(needle)
            .unwrap_or_else(|| panic!("no `{needle}` in {body}"))
    };
    let ask = position("add_branch_ask(&handler.store, &handler.project_id, &params)");
    let resolve = position("crate::project_commands::control_add_branch_request(");
    let write = position("crate::project_commands::add_project_branch_impl(");
    let setup = position("self.set_up_added_branch(&branch, \"add_repo_branch\")");
    let reply = position("added_branch_reply(&repo, &branch, &setup)");
    assert!(ask < resolve && resolve < write && write < setup && setup < reply);
    // The write is the shared one alone: the tool attaches no repository.
    assert!(!body.contains("add_project_repo_impl"), "{body}");

    let tools = include_str!("../../project_mcp.rs");
    let start = "async fn add_project_repo(";
    let add_repo = &tools[tools.find(start).expect(start)..];
    let end = "async fn add_repo_branch(";
    let add_repo = &add_repo[..add_repo.find(end).expect(end)];
    assert!(
        add_repo.contains("self.set_up_added_branch(&branch, \"add_project_repo\")"),
        "{add_repo}"
    );
    assert!(
        add_repo.contains("repo_target::attached_repo_hint("),
        "{add_repo}"
    );
    let rest = &tools[tools.find(end).expect(end)..];
    assert!(rest.contains("self.add_repo_branch_now(p).await"));
}
