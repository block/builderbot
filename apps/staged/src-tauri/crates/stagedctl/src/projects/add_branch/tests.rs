use clap::Parser;
use serde_json::{json, Value};

use super::*;
use crate::cli::{Cli, Noun, ProjectVerb};
use crate::projects::tests::{local_branch, message, project_row, repo_row, App};
use crate::projects::{add_repo_with, RepoRequest};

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

// -----------------------------------------------------------------------
// Flag pairing
// -----------------------------------------------------------------------

#[test]
fn a_branch_or_a_pull_request_is_required() {
    let err = BranchRequest::from_flags("acme/widgets", None, None, None).unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert_eq!(
        message(&err),
        "invalid_arguments: give --branch <name> or --pr <number>: only a repo's first branch \
         is named after the project, so a branch added to it needs a name of its own"
    );
    // A base alone names no branch either.
    let err = BranchRequest::from_flags("acme/widgets", None, None, Some("develop")).unwrap_err();
    assert!(message(&err).contains("give --branch <name> or --pr <number>"));

    // `add-repo` takes the same flags without either: that is its default
    // branch, named after the project.
    assert!(RepoRequest::from_flags("acme/widgets", None, None, None, false).is_ok());
}

#[test]
fn the_pairings_are_those_of_add_repo() {
    // Either one alone, and a base with a branch.
    assert_eq!(
        by_name("acme/widgets:services/auth", "mt/part-2"),
        BranchRequest {
            address: RepoAddress {
                github_repo: "acme/widgets".into(),
                subpath: Some("services/auth".into()),
            },
            branch: Some("mt/part-2".into()),
            pr: None,
            base: None,
        }
    );
    assert_eq!(by_pr("acme/widgets", 42).pr, Some(42));
    let with_base =
        BranchRequest::from_flags("acme/widgets", Some("mt/part-2"), None, Some("develop"))
            .unwrap();
    assert_eq!(with_base.base.as_deref(), Some("develop"));

    // A pull request brings its own branch and base.
    let err = BranchRequest::from_flags("acme/widgets", Some("b"), Some(42), None).unwrap_err();
    assert!(
        message(&err).contains("--branch and --pr cannot be combined"),
        "{err}"
    );
    let err = BranchRequest::from_flags("acme/widgets", None, Some(42), Some("main")).unwrap_err();
    assert!(
        message(&err).contains("--base and --pr cannot be combined"),
        "{err}"
    );
    // A blank value is not a name, and a repo needs an owner.
    let err = BranchRequest::from_flags("acme/widgets", Some("  "), None, None).unwrap_err();
    assert_eq!(
        message(&err),
        "invalid_arguments: --branch must not be empty"
    );
    let err = BranchRequest::from_flags("acme/widgets", Some("b"), None, Some("")).unwrap_err();
    assert_eq!(message(&err), "invalid_arguments: --base must not be empty");
    let err = BranchRequest::from_flags("widgets", Some("b"), None, None).unwrap_err();
    assert!(
        message(&err).contains("--repo must look like <owner>/<repo>[:<subpath>]"),
        "{err}"
    );
}

#[test]
fn the_verb_parses_and_requires_a_project_and_a_repo() {
    let cli = Cli::try_parse_from([
        "stagedctl",
        "project",
        "add-branch",
        "Fix login",
        "--repo",
        "acme/widgets:services/auth",
        "--branch",
        "mt/part-2",
        "--base",
        "develop",
        "--json",
    ])
    .unwrap();
    assert!(cli.json);
    match cli.command {
        Noun::Project(ProjectVerb::AddBranch {
            project,
            repo,
            branch,
            pr,
            base,
        }) => {
            assert_eq!(project, "Fix login");
            assert_eq!(repo, "acme/widgets:services/auth");
            assert_eq!(branch.as_deref(), Some("mt/part-2"));
            assert_eq!(pr, None);
            assert_eq!(base.as_deref(), Some("develop"));
        }
        other => panic!("{other:?}"),
    }
    let cli = Cli::try_parse_from([
        "stagedctl",
        "projects",
        "add-branch",
        "p1",
        "--repo",
        "acme/widgets",
        "--pr",
        "42",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Noun::Project(ProjectVerb::AddBranch { pr: Some(42), .. })
    ));

    for missing in [
        vec!["stagedctl", "project", "add-branch", "p1", "--branch", "b"],
        vec![
            "stagedctl",
            "project",
            "add-branch",
            "--repo",
            "o/r",
            "--branch",
            "b",
        ],
        // A pull request number starts at 1.
        vec![
            "stagedctl",
            "project",
            "add-branch",
            "p1",
            "--repo",
            "o/r",
            "--pr",
            "0",
        ],
        // The repo row decided these when it was attached.
        vec![
            "stagedctl",
            "project",
            "add-branch",
            "p1",
            "--repo",
            "o/r",
            "--branch",
            "b",
            "--allow-monorepo-root",
        ],
        vec![
            "stagedctl",
            "project",
            "add-branch",
            "p1",
            "--repo",
            "o/r",
            "--branch",
            "b",
            "--reason",
            "why",
        ],
    ] {
        assert!(Cli::try_parse_from(&missing).is_err(), "{missing:?}");
    }
}

// -----------------------------------------------------------------------
// The request
// -----------------------------------------------------------------------

#[test]
fn the_flags_map_onto_the_control_surfaces_argument_names() {
    // The repo is named by its row. Its name and subpath are not sent.
    assert_eq!(
        add_branch_args(
            "p1",
            "r1",
            &by_name("Acme/Widgets:/services/auth/", " mt/part-2")
        ),
        json!({ "projectId": "p1", "projectRepoId": "r1", "branchName": " mt/part-2" })
    );
    assert_eq!(
        add_branch_args("p1", "r1", &by_pr("acme/widgets", 42)),
        json!({ "projectId": "p1", "projectRepoId": "r1", "prNumber": 42 })
    );
    let with_base = BranchRequest::from_flags(
        "acme/widgets",
        Some("mt/part-2"),
        None,
        Some("origin/develop"),
    )
    .unwrap();
    assert_eq!(
        add_branch_args("p1", "r1", &with_base),
        json!({
            "projectId": "p1",
            "projectRepoId": "r1",
            "branchName": "mt/part-2",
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

#[test]
fn the_command_is_allowlisted_and_scoped_by_its_project() {
    let server = include_str!("../../../../../src/control_server.rs");
    let start = server.find("pub const ALLOWED_COMMANDS").unwrap();
    let end = start + server[start..].find("];").unwrap();
    assert!(
        server[start..end].contains(&format!("\"{ADD_BRANCH_COMMAND}\"")),
        "{ADD_BRANCH_COMMAND} is not allowlisted"
    );
    // The verb's help says a grant approved for another project is refused.
    // That holds while the command is scoped by the `projectId` it sends.
    let scope = include_str!("../../../../../src/web_server/control_scope.rs");
    let flat = scope.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("( \"add_project_branch\", ScopeKey::ProjectArg, Access::ReadWrite, )"),
        "add_project_branch is no longer a read-write projectId command"
    );
}

// -----------------------------------------------------------------------
// project add-branch
// -----------------------------------------------------------------------

#[test]
fn a_branch_is_added_to_the_repo_row_and_printed_with_its_address() {
    let added = local_branch("b2", "r1", "mt/part-2");
    for needle in ["Fix login", "fix login", "p1"] {
        let app = app_with_one_repo().answer("add_project_branch", added.clone());
        let out =
            add_branch_with(app.invoke(), needle, &by_name("Acme/Widgets", "mt/part-2")).unwrap();
        // Two reads to find the row, then the write. The app's answer is
        // the branch, so nothing is read back.
        assert_eq!(
            app.commands(),
            vec!["list_projects", "list_project_repos", "add_project_branch"],
            "{needle}"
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
             next: stagedctl project get p1",
            "{needle}"
        );
        // The app's rows, untouched.
        assert_eq!(
            out.json,
            json!({
                "ok": true,
                "projectId": "p1",
                "repo": repo_row("r1", "acme/widgets", None, true),
                "branch": added,
            }),
            "{needle}"
        );
    }
}

/// The address line is what the other verbs take from then on. It carries
/// the name the app stored, which for a pull request was never typed, and
/// the repo's address as the project has it.
#[test]
fn the_printed_address_is_what_the_other_verbs_take() {
    let mut added = local_branch("b2", "r2", "feature/login-form");
    added["prNumber"] = json!(42);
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
        .answer("add_project_branch", added)
        .answer("list_project_notes", json!([]));
    let out = add_branch_with(
        app.invoke(),
        "p1",
        &by_pr("ACME/Widgets:/services/auth/", 42),
    )
    .unwrap();
    // The row under the subpath, not the repo's root.
    assert_eq!(
        app.args_of("add_project_branch"),
        json!({ "projectId": "p1", "projectRepoId": "r2", "prNumber": 42 })
    );
    let address = out
        .human
        .lines()
        .find_map(|line| line.strip_prefix("  address: "))
        .expect("an address line");
    assert_eq!(
        address,
        "--repo acme/widgets:services/auth --branch feature/login-form"
    );
    // The flags parse on a verb that addresses a branch.
    let mut args = vec!["stagedctl", "timeline", "show", "p1"];
    args.extend(address.split(' '));
    let cli = Cli::try_parse_from(&args).unwrap();
    match cli.command {
        Noun::Timeline(crate::cli::TimelineVerb::Show { repo, branch, .. }) => {
            assert_eq!(repo.as_deref(), Some("acme/widgets:services/auth"));
            assert_eq!(branch.as_deref(), Some("feature/login-form"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_pull_request_adds_the_note_its_description_was_saved_as() {
    let mut added = local_branch("b2", "r1", "feature/login-form");
    added["prNumber"] = json!(42);
    added["baseBranch"] = json!("origin/develop");
    let app = app_with_one_repo()
        .answer("add_project_branch", added.clone())
        .answer(
            "list_project_notes",
            json!([
                { "id": "n0", "title": "PR #4: Unrelated", "createdAt": 50 },
                { "id": "n1", "title": "PR #42: Rework the login form", "createdAt": 100 },
                { "id": "n2", "title": "Plan", "createdAt": 200 },
            ]),
        );
    let out = add_branch_with(app.invoke(), "p1", &by_pr("acme/widgets", 42)).unwrap();
    assert_eq!(
        app.commands(),
        vec![
            "list_projects",
            "list_project_repos",
            "add_project_branch",
            "list_project_notes",
        ]
    );
    assert_eq!(
        app.args_of("list_project_notes"),
        json!({ "projectId": "p1" })
    );
    assert_eq!(
        out.human,
        "branch feature/login-form added to acme/widgets in project \"Fix login\"\n\
         \x20 branch feature/login-form  base:origin/develop  PR #42\n\
         \x20 note: #project-note:n1  PR #42: Rework the login form\n\
         \x20 setup: worktree and setup actions are running in the background\n\
         \x20 address: --repo acme/widgets --branch feature/login-form\n\
         next: stagedctl project get p1"
    );
    assert_eq!(
        out.json,
        json!({
            "ok": true,
            "projectId": "p1",
            "repo": repo_row("r1", "acme/widgets", None, true),
            "branch": added,
            "note": { "id": "n1", "title": "PR #42: Rework the login form" },
        })
    );
}

/// `--branch` for a branch with an open pull request links it, and the app
/// saves its description too. The note is looked up by the pull request on
/// the app's answer, not by the flag.
#[test]
fn a_branch_whose_pull_request_the_app_found_gets_its_note_too() {
    let mut added = local_branch("b2", "r1", "feature/login-form");
    added["prNumber"] = json!(42);
    let app = app_with_one_repo()
        .answer("add_project_branch", added)
        .answer(
            "list_project_notes",
            json!([{ "id": "n1", "title": "PR #42: Rework the login form", "createdAt": 100 }]),
        );
    let out = add_branch_with(
        app.invoke(),
        "p1",
        &by_name("acme/widgets", "feature/login-form"),
    )
    .unwrap();
    assert!(
        out.human
            .contains("  note: #project-note:n1  PR #42: Rework the login form"),
        "{}",
        out.human
    );
    assert_eq!(out.json["note"]["id"], "n1");

    // No pull request, no note read; and one without a saved note prints
    // none.
    let app =
        app_with_one_repo().answer("add_project_branch", local_branch("b2", "r1", "mt/part-2"));
    let out = add_branch_with(app.invoke(), "p1", &by_name("acme/widgets", "mt/part-2")).unwrap();
    assert!(!app.commands().contains(&"list_project_notes".to_string()));
    assert!(out.json.get("note").is_none());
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
    // The repo's root is not the subpath the project has, and neither is
    // another subpath.
    for (typed, wanted) in [
        ("acme/widgets", "acme/widgets"),
        (
            "acme/widgets:/services/billing/",
            "acme/widgets:services/billing",
        ),
        ("acme/sprockets", "acme/sprockets"),
    ] {
        let err = add_branch_with(app.invoke(), "p1", &by_name(typed, "mt/part-2")).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{typed}");
        assert_eq!(
            message(&err),
            format!(
                "not_found: project \"Fix login\" has no repo {wanted}. Attached repos: \
                 acme/widgets:services/auth, acme/gadgets. add-branch adds a branch to a repo \
                 the project already has; attach {wanted}, with its first branch, using \
                 `stagedctl project add-repo`"
            ),
            "{typed}"
        );
    }
    assert!(
        !app.commands().contains(&"add_project_branch".to_string()),
        "{:?}",
        app.commands()
    );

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

/// The two verbs split one question between them: the address `add-repo`
/// refuses as attached is the one `add-branch` takes, however it is typed,
/// and the address `add-branch` refuses is one `add-repo` goes on to write.
#[test]
fn add_repo_and_add_branch_agree_on_which_repos_a_project_has() {
    let repos = json!([repo_row("r1", "acme/widgets", Some("services/auth"), true)]);
    let app = || {
        App::default()
            .answer(
                "list_projects",
                json!([project_row("p1", "Fix login", "local")]),
            )
            .answer("list_project_repos", repos.clone())
            .answer("list_branches_for_project", json!([]))
            .answer("add_project_branch", local_branch("b2", "r1", "b"))
    };
    for typed in [
        "acme/widgets:services/auth",
        "ACME/Widgets:/services/auth/",
        "acme/widgets: services/auth ",
    ] {
        let scripted = app();
        let repo = RepoRequest::from_flags(typed, None, None, None, false).unwrap();
        let err = add_repo_with(scripted.invoke(), "p1", &repo, None).unwrap_err();
        assert!(message(&err).starts_with("already_attached:"), "{typed}");

        let scripted = app();
        add_branch_with(scripted.invoke(), "p1", &by_name(typed, "b")).unwrap();
        assert_eq!(
            scripted.args_of("add_project_branch")["projectRepoId"],
            "r1",
            "{typed}"
        );
    }
    for typed in ["acme/widgets", "acme/widgets:services"] {
        let scripted = app();
        let err = add_branch_with(scripted.invoke(), "p1", &by_name(typed, "b")).unwrap_err();
        assert!(message(&err).starts_with("not_found:"), "{typed}");

        // `add-repo` gets past its duplicate check and reaches the write,
        // which this script does not answer.
        let scripted = app();
        let repo = RepoRequest::from_flags(typed, None, None, None, false).unwrap();
        let err = add_repo_with(scripted.invoke(), "p1", &repo, None).unwrap_err();
        assert_eq!(
            message(&err),
            "transport: add_project_repo: connection reset",
            "{typed}"
        );
    }
}

#[test]
fn a_project_outside_the_credentials_reach_is_not_found_by_name() {
    let app = App::default().answer("list_projects", json!([project_row("p1", "Mine", "local")]));
    let err = add_branch_with(
        app.invoke(),
        "Someone else's",
        &by_name("acme/widgets", "b"),
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert_eq!(
        message(&err),
        "not_found: no project named \"Someone else's\". Projects: Mine"
    );
    assert_eq!(app.commands(), vec!["list_projects"]);
}

#[test]
fn the_apps_refusals_pass_through() {
    for refusal in [
        // A name the repo already has in the project.
        "Branch 'mt/fix-login' of 'acme/widgets' is already attached to this project at the \
         repository root.",
        "Cannot add another branch of 'acme/widgets' to 'Fix login': it is a remote project, \
         and a workspace has one checkout per repository.",
        "Pull request #42 is in 'acme/upstream', not in 'acme/widgets', the repository the \
         branch would be added to. Add 'acme/upstream' to the project to check it out.",
    ] {
        let app = app_with_one_repo().refuse("add_project_branch", refusal);
        let err = add_branch_with(app.invoke(), "p1", &by_name("acme/widgets", "mt/fix-login"))
            .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(message(&err), format!("app_error: {refusal}"));
        // Nothing landed, so there is nothing partial to report.
        assert_eq!(err.partial_output(false), None);
    }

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

// -----------------------------------------------------------------------
// What the help promises, held to the app
// -----------------------------------------------------------------------

/// One section of the rendered help: `verb` is the path after `stagedctl`,
/// and empty for the root.
fn help_of(verb: &str) -> String {
    let help = crate::cli::render_all_help();
    let path = format!("stagedctl {verb}");
    help.split(&format!("=== {} --help ===", path.trim_end()))
        .nth(1)
        .and_then(|rest| rest.split("\n=== ").next())
        .unwrap_or_else(|| panic!("{verb} has no help"))
        .to_string()
}

#[test]
fn help_states_the_apps_limits_as_the_app_has_them() {
    let help = help_of("project add-branch");
    let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");

    // The note's title, which is how the note is found afterwards.
    let note = include_str!("../../../../../src/project_commands/pr_note.rs");
    assert!(note.contains("format!(\"PR #{number}: {title}\")"));
    assert!(flat.contains("PR #<number>: <title>"), "{help}");

    // The app's rules for a control caller's branch, as the help has them.
    let rules = include_str!("../../../../../src/project_commands/control.rs");
    for (in_app, in_help) in [
        // Neither a branch nor a pull request.
        (
            "Give a branch name or a pull request",
            "One of them is required.",
        ),
        // A pull request the repo row's repository does not have.
        (
            "Pull request #{} is in '{}', not in '{}'",
            "The pull request must be one the repo itself has",
        ),
    ] {
        assert!(rules.contains(in_app), "the app no longer says {in_app:?}");
        assert!(flat.contains(in_help), "{help}");
    }
    // A remote project, and why.
    let body = include_str!("../../../../../src/project_commands/add_branch.rs");
    assert!(body.contains("workspace has one checkout per repository"));
    assert!(
        flat.contains("a remote project, where a workspace has one checkout per repository"),
        "{help}"
    );
    // The row's subpath and the monorepo rule are not asked about again,
    // so the verb has neither flag.
    assert!(rules.contains("allow_monorepo_root: true"));
    for absent in ["--allow-monorepo-root", "--reason", "--location"] {
        assert!(!help.contains(absent), "{absent} in: {help}");
    }

    // What the caller does next: the other verbs need the branch named.
    for expected in [
        "Once a repo has several branches, --repo alone no longer names one",
        "(exit 1, `ambiguous`, listing the names)",
        "A session may add branches to any project.",
        "where the user can delete it. stagedctl has no delete.",
    ] {
        assert!(flat.contains(expected), "help lacks {expected:?}");
    }
}

#[test]
fn the_other_verbs_help_points_at_the_new_one() {
    let add_repo = help_of("project add-repo");
    let flat = add_repo.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains(
            "(exit 1, `already_attached`), naming the branches it has there. Another branch of \
             that repo is added with `stagedctl project add-branch`."
        ),
        "{add_repo}"
    );
    // The root teaches --branch beside --repo, and the project noun lists
    // the verb.
    let root = help_of("");
    assert!(
        root.contains("  --branch    with --repo, a branch name"),
        "{root}"
    );
    let project = help_of("project");
    assert!(
        project.contains("add-branch  Add a branch to a repo a project already has"),
        "{project}"
    );
}

#[test]
fn the_guide_describes_the_verb_and_what_several_branches_change() {
    let guide = include_str!("../../../../../resources/stagedctl/guide.md");
    // One paragraph per line of thought, whatever the wrapping.
    let flat = guide.split_whitespace().collect::<Vec<_>>().join(" ");
    for expected in [
        "`stagedctl project add-branch`",
        // Reversible in the app, like every verb.
        "where the user can delete it with Delete Branch",
        // What it starts.
        "a worktree is checked out for the branch and the repo's setup actions run in it",
        // Local projects only, in the app's words.
        "a workspace has one checkout per repository",
        // Addressing, which is what changes for every other verb.
        "`--repo` alone no longer names one",
        "pass `--branch <name>`",
        "What one branch's sessions wrote is not in another branch's history",
        // The MCP tools stay the way for a project session.
        "`add_project_repo`, `add_repo_branch`",
    ] {
        assert!(flat.contains(expected), "the guide lacks {expected:?}");
    }
    // The tool the guide names is one the app has.
    let tool = include_str!("../../../../../src/project_mcp/add_branch.rs");
    assert!(tool.contains("add_repo_branch"));
}
