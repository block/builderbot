use serde_json::{json, Value};

use super::*;
use crate::projects::tests::{local_branch, message, project_row, repo_row, App};

/// A project with one repo that has one branch, which is where every
/// `add-branch` starts.
fn app_with_one_repo() -> App {
    App::default()
        .answer(
            "list_projects",
            json!([project_row("p1", "Fix login", "local")]),
        )
        .answer(
            "list_project_repos",
            json!([repo_row("r1", "acme/widgets", None, true)]),
        )
}

fn by_name(repo: &str, branch: &str) -> BranchRequest {
    BranchRequest::from_flags(repo, Some(branch), None, None).unwrap()
}

fn by_pr(repo: &str, number: u64) -> BranchRequest {
    BranchRequest::from_flags(repo, None, Some(number), None).unwrap()
}

// Which flags go together is held, one case per rule, by the table in
// `commands::tests::validate_enforces_flag_pairings_before_discovery`.

// -----------------------------------------------------------------------
// The request
// -----------------------------------------------------------------------

#[test]
fn the_flags_map_onto_the_control_surfaces_argument_names() {
    // The repo is named by its row: its name and subpath are not sent. The
    // values are sent as typed. `--pr` is in the requests the tests of the
    // verb below read back.
    let with_base = BranchRequest::from_flags(
        "Acme/Widgets:/services/auth/",
        Some(" mt/part-2"),
        None,
        Some("origin/develop"),
    )
    .unwrap();
    assert_eq!(
        add_branch_args("p1", "r1", &with_base),
        json!({
            "projectId": "p1",
            "projectRepoId": "r1",
            "branchName": " mt/part-2",
            "defaultBranch": "origin/develop",
        })
    );
}

#[test]
fn the_request_uses_only_arguments_the_control_surface_takes() {
    // The app's rules for a control caller's `add_project_branch`. Every
    // key the CLI can send must be one that function reads.
    let rules = include_str!("../../../../../src/web_server/control_project_args.rs");
    let start = rules
        .find("pub(super) fn add_project_branch(")
        .expect("the control surface parses add_project_branch");
    let end = start + rules[start..].find("\n}\n").unwrap();
    let parser = &rules[start..end];
    assert!(parser.contains("refuse_head_repo(\"add_project_branch\""));

    let with_base =
        BranchRequest::from_flags("acme/widgets:api", Some("b"), None, Some("develop")).unwrap();
    for request in [
        add_branch_args("p1", "r1", &with_base),
        add_branch_args("p1", "r1", &by_pr("acme/widgets", 42)),
    ] {
        for key in request.as_object().unwrap().keys() {
            assert!(
                parser.contains(&format!("\"{key}\"")),
                "the control surface does not read {key} for add_project_branch"
            );
            assert_ne!(key, "headRepo", "refused from a control caller");
        }
    }
}

// -----------------------------------------------------------------------
// project add-branch
// -----------------------------------------------------------------------

#[test]
fn a_branch_is_added_to_the_repo_row_and_printed_with_its_address() {
    let added = local_branch("b2", "r1", "mt/part-2");
    let app = app_with_one_repo().answer("add_project_branch", added.clone());
    let out = add_branch_with(
        app.invoke(),
        "Fix login",
        &by_name("acme/widgets", "mt/part-2"),
    )
    .unwrap();
    // Two reads to find the row, then the write. The app's answer is the
    // branch, and it has no pull request, so nothing is read back.
    assert_eq!(
        app.commands(),
        vec!["list_projects", "list_project_repos", "add_project_branch"]
    );
    assert_eq!(
        app.args_of("list_project_repos"),
        json!({ "projectId": "p1" })
    );
    assert_eq!(
        app.args_of("add_project_branch"),
        json!({ "projectId": "p1", "projectRepoId": "r1", "branchName": "mt/part-2" })
    );
    assert_eq!(
        out.human,
        "branch mt/part-2 added to acme/widgets in project \"Fix login\"\n\
         \x20 branch mt/part-2  base:origin/main\n\
         \x20 setup: worktree and setup actions are running in the background\n\
         \x20 address: --repo acme/widgets --branch mt/part-2\n\
         next: stagedctl project get p1"
    );
    // The app's rows, untouched.
    assert_eq!(
        out.json,
        json!({
            "ok": true,
            "projectId": "p1",
            "repo": repo_row("r1", "acme/widgets", None, true),
            "branch": added,
        })
    );
}

/// A branch with a pull request, on a repo under a subpath.
///
/// `--repo` names the project's row however it is typed, through the
/// matcher every verb shares (`commands::repo_rows`), and the row's id is
/// what is sent. The address line is what the other verbs take from then
/// on: the repo's address as the project has it.
///
/// The note is looked up by the pull request on the app's answer, not by
/// the flag: `--branch` for a branch with an open pull request links it,
/// and the app saves its description too. `--pr` is in the requests of the
/// partial outcomes below.
#[test]
fn a_branch_with_a_pull_request_is_added_to_the_row_its_address_names() {
    let mut added = local_branch("b2", "r2", "feature/login-form");
    added["prNumber"] = json!(42);
    added["baseBranch"] = json!("origin/develop");
    let app = App::default()
        .answer(
            "list_projects",
            json!([project_row("p1", "Fix login", "local")]),
        )
        .answer(
            "list_project_repos",
            json!([
                repo_row("r1", "acme/widgets", None, true),
                repo_row("r2", "acme/widgets", Some("services/auth"), false),
            ]),
        )
        .answer("add_project_branch", added.clone())
        .answer(
            "list_project_notes",
            json!([
                { "id": "n0", "title": "PR #4: Unrelated", "createdAt": 50 },
                { "id": "n1", "title": "PR #42: Rework the login form", "createdAt": 100 },
                { "id": "n2", "title": "Plan", "createdAt": 200 },
            ]),
        );
    let out = add_branch_with(
        app.invoke(),
        "p1",
        &by_name("ACME/Widgets:/services/auth/", "feature/login-form"),
    )
    .unwrap();
    assert_eq!(
        app.commands(),
        vec![
            "list_projects",
            "list_project_repos",
            "add_project_branch",
            "list_project_notes",
        ]
    );
    // The row under the subpath, not the repo's root.
    assert_eq!(
        app.args_of("add_project_branch"),
        json!({ "projectId": "p1", "projectRepoId": "r2", "branchName": "feature/login-form" })
    );
    assert_eq!(
        app.args_of("list_project_notes"),
        json!({ "projectId": "p1" })
    );
    assert_eq!(
        out.human,
        "branch feature/login-form added to acme/widgets:services/auth in project \
         \"Fix login\"\n\
         \x20 branch feature/login-form  base:origin/develop  PR #42\n\
         \x20 note: #project-note:n1  PR #42: Rework the login form\n\
         \x20 setup: worktree and setup actions are running in the background\n\
         \x20 address: --repo acme/widgets:services/auth --branch feature/login-form\n\
         next: stagedctl project get p1"
    );
    assert_eq!(
        out.json,
        json!({
            "ok": true,
            "projectId": "p1",
            "repo": repo_row("r2", "acme/widgets", Some("services/auth"), false),
            "branch": added,
            "note": { "id": "n1", "title": "PR #42: Rework the login form" },
        })
    );
}

// -----------------------------------------------------------------------
// Refusals
// -----------------------------------------------------------------------

#[test]
fn a_repo_the_project_does_not_have_is_refused_before_anything_is_written() {
    let app = App::default()
        .answer(
            "list_projects",
            json!([project_row("p1", "Fix login", "local")]),
        )
        .answer(
            "list_project_repos",
            json!([
                repo_row("r1", "acme/widgets", Some("services/auth"), true),
                repo_row("r2", "acme/gadgets", None, false),
            ]),
        );
    // Another subpath of a repo the project has. The refusal names it
    // normalised.
    let request = by_name("acme/widgets:/services/billing/", "mt/part-2");
    let err = add_branch_with(app.invoke(), "p1", &request).unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert_eq!(
        message(&err),
        "not_found: project \"Fix login\" has no repo acme/widgets:services/billing. Attached \
         repos: acme/widgets:services/auth, acme/gadgets. add-branch adds a branch to a repo \
         the project already has; attach acme/widgets:services/billing, with its first branch, \
         using `stagedctl project add-repo`"
    );
    assert_eq!(app.commands(), vec!["list_projects", "list_project_repos"]);

    // A project with no repo at all.
    let app = App::default()
        .answer(
            "list_projects",
            json!([project_row("p1", "Fix login", "local")]),
        )
        .answer("list_project_repos", json!([]));
    let err = add_branch_with(app.invoke(), "p1", &by_name("acme/widgets", "b")).unwrap_err();
    assert!(
        message(&err).contains("has no repo acme/widgets. Attached repos: none."),
        "{err}"
    );
}

#[test]
fn the_apps_refusals_pass_through() {
    // Whatever the app refuses with: here, a name the repo already has in
    // the project.
    let refusal = "Branch 'mt/fix-login' of 'acme/widgets' is already attached to this project \
                   at the repository root.";
    let app = app_with_one_repo().refuse("add_project_branch", refusal);
    let err =
        add_branch_with(app.invoke(), "p1", &by_name("acme/widgets", "mt/fix-login")).unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert_eq!(message(&err), format!("app_error: {refusal}"));
    // Nothing landed, so there is nothing partial to report.
    assert_eq!(err.partial_output(false), None);

    // A read-only credential reads the project and is refused the write.
    let app = app_with_one_repo().deny("add_project_branch", "this credential is read-only");
    let err = add_branch_with(app.invoke(), "p1", &by_name("acme/widgets", "b")).unwrap_err();
    assert_eq!(err.exit_code(), 4);
    assert_eq!(message(&err), "scope_denied: this credential is read-only");
}

// -----------------------------------------------------------------------
// A write that landed and a read that did not
// -----------------------------------------------------------------------

#[test]
fn an_add_that_landed_is_reported_when_the_note_cannot_be_read() {
    let mut added = local_branch("b2", "r1", "feature/login-form");
    added["prNumber"] = json!(42);
    // No answer scripted for the note read: it fails in transport.
    let app = app_with_one_repo().answer("add_project_branch", added.clone());
    let err = add_branch_with(app.invoke(), "p1", &by_pr("acme/widgets", 42)).unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert_eq!(
        message(&err),
        "transport: list_project_notes: connection reset"
    );
    // The branch is named as the app stored it. `--pr` typed no name.
    assert_eq!(
        err.partial_output(false).unwrap(),
        "branch feature/login-form added to acme/widgets in project \"Fix login\"\n\
         \x20 (added; re-reading it failed)\n\
         next: stagedctl project get p1"
    );
    let partial: Value = serde_json::from_str(&err.partial_output(true).unwrap()).unwrap();
    assert_eq!(partial["ok"], false);
    assert_eq!(
        partial["applied"],
        json!([{
            "command": "add_project_branch",
            "args": { "projectId": "p1", "projectRepoId": "r1", "prNumber": 42 },
            "result": added,
        }])
    );
}

#[test]
fn an_add_whose_answer_cannot_be_read_is_still_reported_as_landed() {
    // An answer with no branch in it. The write is not retried or doubted.
    for (request, what) in [
        (by_name("acme/widgets", "mt/part-2"), "branch mt/part-2"),
        (by_pr("acme/widgets", 42), "the branch of pull request #42"),
    ] {
        let app = app_with_one_repo().answer("add_project_branch", json!({ "ok": true }));
        let err = add_branch_with(app.invoke(), "p1", &request).unwrap_err();
        assert_eq!(
            err.partial_output(false).unwrap(),
            format!(
                "{what} added to acme/widgets in project \"Fix login\"\n\
                 \x20 (added; re-reading it failed)\n\
                 next: stagedctl project get p1"
            )
        );
        assert_eq!(
            app.commands(),
            vec!["list_projects", "list_project_repos", "add_project_branch"]
        );
    }
}
