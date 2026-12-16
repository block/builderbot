//! Which branch `repo` + `subpath` + `branch` names: one branch needs no
//! name, several need one, and the refusals say what the project has.

use std::sync::Arc;

use super::*;
use crate::store::{Project, ProjectRepo, Workdir};

/// A local project with `acme/widgets` attached, and the branches named on
/// its repo row, each with a worktree, created in the order given.
struct Fixture {
    store: Arc<Store>,
    project: Project,
    repo: ProjectRepo,
}

fn fixture(branch_names: &[&str]) -> Fixture {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = Project::new("acme/widgets");
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, "acme/widgets", None).primary();
    store
        .create_project_repo(&repo, branch_names.first().copied().unwrap_or("first"))
        .unwrap();
    let fixture = Fixture {
        store,
        project,
        repo,
    };
    for (index, name) in branch_names.iter().enumerate() {
        fixture.add_branch(&fixture.repo, name, index as i64, true);
    }
    fixture
}

impl Fixture {
    /// A branch on `repo`, created `age` ms after the fixture's first, with
    /// a worktree or without one.
    fn add_branch(&self, repo: &ProjectRepo, name: &str, age: i64, worktree: bool) -> Branch {
        let mut branch =
            Branch::new(&self.project.id, name, "origin/main").with_project_repo(&repo.id);
        branch.created_at = 1_000 + age;
        self.store.create_branch(&branch).unwrap();
        if worktree {
            let workdir = Workdir::new(&self.project.id, &format!("/tmp/staged-target-{name}"))
                .with_branch(&branch.id);
            self.store.create_workdir(&workdir).unwrap();
        }
        branch
    }

    fn resolve(
        &self,
        repo: &str,
        subpath: Option<&str>,
        branch: Option<&str>,
    ) -> Result<ResolvedRepoTarget, String> {
        resolve_repo_target(&self.store, &self.project.id, repo, subpath, branch)
    }
}

/// A repository with one branch in the project is named by `repo` +
/// `subpath` alone, as it always was.
#[test]
fn one_branch_resolves_without_a_branch_name() {
    let f = fixture(&["fix-login"]);

    let target = f.resolve("acme/widgets", None, None).unwrap();

    assert_eq!(target.repo.id, f.repo.id);
    assert_eq!(target.branch.branch_name, "fix-login");
    // Blank is the same as not given.
    let blank = f.resolve("acme/widgets", None, Some("  ")).unwrap();
    assert_eq!(blank.branch.id, target.branch.id);
    // Naming the one branch works too.
    let named = f.resolve("acme/widgets", None, Some("fix-login")).unwrap();
    assert_eq!(named.branch.id, target.branch.id);
}

/// With several branches and none named, the call is refused and the
/// message lists every name, oldest first. It does not pick one.
#[test]
fn several_branches_without_a_name_is_an_error_naming_them() {
    let f = fixture(&["fix-login", "follow-up", "docs"]);

    let error = f.resolve("acme/widgets", None, None).unwrap_err();

    assert_eq!(
        error,
        "Repository 'acme/widgets' has several branches in this project: `fix-login`, \
         `follow-up`, `docs`. Pass `branch` with the name of the one to work on."
    );
}

/// Each of several branches is reached by its name, also the ones added
/// after the first.
#[test]
fn several_branches_resolve_by_name() {
    let f = fixture(&["fix-login", "follow-up"]);

    for name in ["fix-login", "follow-up"] {
        let target = f.resolve("acme/widgets", None, Some(name)).unwrap();
        assert_eq!(target.branch.branch_name, name);
        assert_eq!(target.repo.id, f.repo.id);
    }
    // Surrounding whitespace is not part of a name.
    let padded = f
        .resolve("acme/widgets", None, Some(" follow-up "))
        .unwrap();
    assert_eq!(padded.branch.branch_name, "follow-up");
}

/// A name no branch of the repo has is refused with the names it does
/// have, for one branch and for several, and with the tool that adds one.
#[test]
fn an_unknown_branch_name_is_refused_with_the_names_the_repo_has() {
    let one = fixture(&["fix-login"]);
    let error = one.resolve("acme/widgets", None, Some("nope")).unwrap_err();
    assert!(
        error.contains("Branch 'nope' not found for repository 'acme/widgets'"),
        "{error}"
    );
    assert!(error.contains("Its branches here: `fix-login`."), "{error}");
    assert!(error.contains("add_repo_branch"), "{error}");

    let two = fixture(&["fix-login", "follow-up"]);
    let error = two.resolve("acme/widgets", None, Some("nope")).unwrap_err();
    assert!(
        error.contains("Its branches here: `fix-login`, `follow-up`."),
        "{error}"
    );
}

/// The same repository under two subpaths is two repo rows. A branch name
/// is looked up on the row the subpath names, and only that row's branches
/// count toward "several".
#[test]
fn a_branch_is_looked_up_on_the_row_the_subpath_names() {
    let f = fixture(&["fix-login"]);
    let api = ProjectRepo::new(
        &f.project.id,
        "acme/widgets",
        Some("packages/api".to_string()),
    );
    f.store.create_project_repo(&api, "api-work").unwrap();
    f.add_branch(&api, "api-work", 10, true);
    f.add_branch(&api, "api-docs", 20, true);

    // The root row still has one branch, so it needs no name.
    let root = f.resolve("acme/widgets", None, None).unwrap();
    assert_eq!(root.branch.branch_name, "fix-login");

    let error = f
        .resolve("acme/widgets", Some("packages/api"), None)
        .unwrap_err();
    assert!(
        error.contains(
            "Repository 'acme/widgets (subpath: packages/api)' has several branches in this \
             project: `api-work`, `api-docs`."
        ),
        "{error}"
    );
    let docs = f
        .resolve("acme/widgets", Some("packages/api"), Some("api-docs"))
        .unwrap();
    assert_eq!(docs.repo.id, api.id);
    // A sibling row's branch is not this row's.
    let error = f
        .resolve("acme/widgets", None, Some("api-docs"))
        .unwrap_err();
    assert!(error.contains("Branch 'api-docs' not found"), "{error}");
}

/// A repo the project does not have is refused with the ones it has, as
/// before.
#[test]
fn an_unknown_repo_lists_the_projects_repos() {
    let f = fixture(&["fix-login"]);

    let error = f.resolve("acme/gadgets", None, None).unwrap_err();
    assert!(
        error.contains("Repository 'acme/gadgets' with subpath None not found in project"),
        "{error}"
    );
    assert!(error.contains("Available repos: acme/widgets"), "{error}");
    // The subpath is part of the address.
    let error = f.resolve("acme/widgets", Some("nope"), None).unwrap_err();
    assert!(error.contains("not found in project"), "{error}");
}

/// A local branch with no worktree cannot take a session. The refusal
/// names the branch, since its siblings may be ready, and they still
/// resolve.
#[test]
fn a_branch_without_a_worktree_is_refused_by_name() {
    let f = fixture(&["fix-login"]);
    f.add_branch(&f.repo, "follow-up", 10, false);

    let error = f
        .resolve("acme/widgets", None, Some("follow-up"))
        .unwrap_err();
    assert!(
        error.contains("No worktree found for branch 'follow-up' of repo 'acme/widgets'"),
        "{error}"
    );
    assert!(error.contains("add_repo_branch"), "{error}");
    assert!(f.resolve("acme/widgets", None, Some("fix-login")).is_ok());
}

/// A repo row whose last branch is gone has nothing to run a session on.
#[test]
fn a_repo_with_no_branch_is_refused() {
    let f = fixture(&[]);

    let error = f.resolve("acme/widgets", None, None).unwrap_err();
    assert!(
        error.contains("No branch found for repo 'acme/widgets'"),
        "{error}"
    );
}

/// `add_project_repo` refuses a repository the project has. The hint
/// names the branches it has there and the tool that adds another, and
/// there is none for a repository the project does not have.
#[test]
fn the_attached_repo_hint_names_the_branches_and_the_add_branch_tool() {
    let f = fixture(&["fix-login"]);
    let hint = |repo: &str, subpath: Option<&str>| {
        attached_repo_hint(&f.store, &f.project.id, repo, subpath)
    };

    let one = hint("acme/widgets", None).expect("a hint for an attached repo");
    assert!(one.starts_with("Its branch there is `fix-login`."), "{one}");
    assert!(
        one.contains("To work on another branch of 'acme/widgets', add it with add_repo_branch"),
        "{one}"
    );
    // A blank subpath is the row without one, as it is to the index that
    // refused the add.
    assert_eq!(hint("acme/widgets", Some("")), Some(one));

    f.add_branch(&f.repo, "follow-up", 10, true);
    let two = hint("acme/widgets", None).unwrap();
    assert!(
        two.starts_with("Its branches there are `fix-login`, `follow-up`."),
        "{two}"
    );

    assert_eq!(hint("acme/gadgets", None), None);
    assert_eq!(hint("acme/widgets", Some("packages/api")), None);
}

/// The hint follows the refusal of a repository the project already has
/// and no other. The review's case: the repository is attached and the
/// project is being transferred, so `add_project_repo` is refused for the
/// transfer. `add_repo_branch` would be refused for it too, so the error
/// stands as it is.
#[test]
fn only_the_already_attached_refusal_gets_the_hint() {
    let f = fixture(&["fix-login"]);
    let add = |subpath: Option<&str>| {
        tauri::async_runtime::block_on(crate::project_commands::add_project_repo_impl(
            Arc::clone(&f.store),
            f.project.id.clone(),
            "acme/widgets".to_string(),
            Some("follow-up".to_string()),
            subpath.map(str::to_string),
            None,
            None,
            None,
            // Given, so GitHub is not asked for the default branch.
            Some("main".to_string()),
            None,
            false,
        ))
        .map(|added| added.branch.branch_name)
    };
    let hint = |error: &str| refused_add_hint(&f.store, &f.project.id, "acme/widgets", None, error);

    // The add as the tool makes it, refused because the repo is attached.
    let attached = add(None).unwrap_err();
    assert_eq!(
        attached,
        "Repository 'acme/widgets' is already attached to this project."
    );
    let hinted = hint(&attached).expect("a hint for the already-attached refusal");
    assert!(hinted.contains("add it with add_repo_branch"), "{hinted}");

    // The same add while the project is being transferred.
    let transfer = crate::project_transfer::begin(
        &f.project.id,
        "transfer",
        crate::project_transfer::TransferDirection::ToRemote,
        Vec::new(),
    )
    .unwrap();
    let transferring = add(None).unwrap_err();
    assert_eq!(transferring, crate::project_transfer::TRANSFER_IN_PROGRESS);
    assert_eq!(hint(&transferring), None);
    drop(transfer);

    // Any other failure on the attached repo, likewise.
    for other in [
        "Project not found: p1",
        "The project moved while the repository was being added; add it again.",
        "Branch 'fix-login' is already tracked for this repository in the project.",
    ] {
        assert_eq!(hint(other), None, "{other}");
    }

    // The refusal names the subpath when the row has one, and is told all
    // the same.
    let api = ProjectRepo::new(
        &f.project.id,
        "acme/widgets",
        Some("packages/api".to_string()),
    );
    f.store.create_project_repo(&api, "api").unwrap();
    let attached = add(Some("packages/api")).unwrap_err();
    assert_eq!(
        attached,
        "Repository 'acme/widgets' at subpath 'packages/api' is already attached to this project."
    );
    assert!(refused_add_hint(
        &f.store,
        &f.project.id,
        "acme/widgets",
        Some("packages/api"),
        &attached
    )
    .is_some());
}

/// A remote project cannot take a second branch of a repository, so the
/// hint says that instead of naming a tool that would refuse.
#[test]
fn the_attached_repo_hint_names_no_tool_in_a_remote_project() {
    let f = fixture(&["fix-login"]);
    f.store
        .update_project(
            &f.project.id,
            &f.project.name,
            f.project.github_repo.as_deref(),
            &crate::store::ProjectLocation::Remote,
            None,
        )
        .unwrap();

    let hint = attached_repo_hint(&f.store, &f.project.id, "acme/widgets", None).unwrap();
    assert_eq!(
        hint,
        "Its branch there is `fix-login`. This is a remote project, where a workspace has one \
         checkout per repository, so 'acme/widgets' cannot have another branch here."
    );
    assert!(!hint.contains("add_repo_branch"), "{hint}");
}

// ---------------------------------------------------------------------------
// The tool that takes the address
// ---------------------------------------------------------------------------

/// `start_repo_session` takes the branch as an optional `branch`, says in
/// its schema and its description when it is needed, and answers with the
/// branch it queued the session on. The tool holds a concrete app handle
/// and cannot be driven under the mock runtime, so the call and the reply
/// are pinned on its source.
#[test]
fn start_repo_session_takes_an_optional_branch_and_reports_it() {
    use super::super::{ProjectToolsHandler, StartRepoSessionParams};

    let base = serde_json::json!({
        "repo": "acme/widgets",
        "instructions": "x",
        "expected_outcome": "commit",
    });
    let without: StartRepoSessionParams = serde_json::from_value(base.clone()).unwrap();
    assert_eq!(without.branch, None);
    let mut arguments = base;
    arguments["branch"] = serde_json::json!("follow-up");
    let with: StartRepoSessionParams = serde_json::from_value(arguments).unwrap();
    assert_eq!(with.branch.as_deref(), Some("follow-up"));

    let router = ProjectToolsHandler::tool_router();
    let tool = router.get("start_repo_session").expect("start tool");
    let schema = &tool.input_schema;
    let required = schema["required"].as_array().expect("required list");
    assert!(
        !required.iter().any(|field| field == "branch"),
        "branch must stay optional: {required:?}"
    );
    let branch_doc = schema["properties"]["branch"]["description"]
        .as_str()
        .expect("branch description");
    for phrase in [
        "by its name in the project",
        "Omit it when the repository has one branch in the project",
        "A repository with several branches needs it",
        "fails and lists the names",
    ] {
        assert!(
            branch_doc.contains(phrase),
            "missing {phrase:?}: {branch_doc}"
        );
    }
    let description = tool.description.as_deref().expect("start tool description");
    for phrase in [
        "on a branch of one of the project's repositories",
        "A repository with one branch in the project needs no `branch`",
        "one with several needs the name of the branch to work on",
        "a call without it fails with the list of names",
        // The queue is a branch's, so the serial rule is too.
        "Commit sessions on one branch run one at a time",
        "sessions on different branches run side by side",
    ] {
        assert!(
            description.contains(phrase),
            "missing {phrase:?}: {description}"
        );
    }
    assert!(!description.contains("Commit sessions in one repository"));
    assert!(!description.contains("the repo's branch"));

    let source = include_str!("../../project_mcp.rs");
    let start = "async fn start_repo_session(";
    let body = &source[source.find(start).expect(start)..];
    let end = "async fn wait_for_repo_session(";
    let body = &body[..body.find(end).expect(end)];
    assert!(
        body.contains("handler.resolve_repo_target(&repo, subpath.as_deref(), branch.as_deref())"),
        "the call's `branch` must reach the resolver: {body}"
    );
    assert!(
        body.contains(r#""branch": target.branch.branch_name,"#),
        "the reply must name the branch the session was queued on: {body}"
    );
    // Everything the call does after resolving is done to that branch.
    assert!(body.contains("crate::session_queue::kick(\n            &self.app_handle,\n            &target.branch.id,"));
}

/// The handler's resolver is the shared one, with the project the handler
/// serves.
#[test]
fn the_handler_resolves_through_the_shared_rules() {
    let source = include_str!("../../project_mcp.rs");
    let start = "fn resolve_repo_target(\n        &self,";
    let body = &source[source.find(start).expect(start)..];
    let end = "fn encode_repo_session_handle(";
    let body = &body[..body.find(end).expect(end)];
    assert!(
        body.contains(
            "repo_target::resolve_repo_target(&self.store, &self.project_id, repo_slug, subpath, branch)"
        ),
        "{body}"
    );
}
