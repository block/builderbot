use serde_json::{json, Value};

use super::super::parse;
use super::*;

const REPO_ID: &str = "repo-widgets";

/// A branch row on `acme/widgets` as the app's branch list sends one.
/// `stack` is `(parentBranchId, externalBase, depth, position)`.
fn row(name: &str, base: &str, stack: Option<(Option<&str>, Option<&str>, u32, u32)>) -> Value {
    let mut row = json!({
        "id": format!("id-{name}"),
        "projectRepoId": REPO_ID,
        "branchName": name,
        "baseBranch": base,
        "createdAt": 1,
    });
    if let Some((parent, external_base, depth, position)) = stack {
        row["stack"] = json!({
            "parentBranchId": parent,
            "externalBase": external_base,
            "depth": depth,
            "position": position,
            "cycle": false,
        });
    }
    row
}

/// `project get` for a project "Widgets" that has `acme/widgets` with
/// `branches`, in the order the app listed them.
fn render(branches: Vec<Value>) -> CmdOutput {
    let project_raw = json!({ "id": "p1", "name": "Widgets" });
    let project: Project = parse(&project_raw, "project").unwrap();
    let repos_raw = json!([
        { "id": REPO_ID, "githubRepo": "acme/widgets", "isPrimary": true },
    ]);
    let repos: Vec<RepoRow> = parse(&repos_raw, "project repo list").unwrap();
    let branches_raw = Value::Array(branches);
    let branches: Vec<BranchRow> = parse(&branches_raw, "branch list").unwrap();
    render_project(
        &project,
        project_raw,
        &repos,
        &repos_raw,
        &branches,
        &branches_raw,
    )
}

/// The branch lines of the output, without their indent.
fn branch_lines(output: &CmdOutput) -> Vec<&str> {
    output
        .human
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with("branch "))
        .collect()
}

fn json_branches(output: &CmdOutput) -> &Vec<Value> {
    output.json["repos"][0]["branches"]
        .as_array()
        .expect("the repo's branches")
}

/// The app lists a project's branches oldest first. `project get` prints
/// them on the app's positions: a stack is one block with a branch after
/// the one it is stacked on, and a stacked branch says what it is on.
#[test]
fn branches_are_printed_in_stack_order_with_what_they_are_stacked_on() {
    let output = render(vec![
        row("feat-a", "origin/main", Some((None, None, 0, 1))),
        row("docs", "origin/main", Some((None, None, 0, 4))),
        row(
            "feat-b",
            "origin/feat-a",
            Some((Some("id-feat-a"), None, 1, 2)),
        ),
        row("tidy", "origin/main", Some((None, None, 0, 0))),
        row(
            "feat-c",
            "origin/feat-b",
            Some((Some("id-feat-b"), None, 2, 3)),
        ),
    ]);

    assert_eq!(
        branch_lines(&output),
        [
            "branch tidy  base:origin/main",
            "branch feat-a  base:origin/main",
            "branch feat-b  base:origin/feat-a  stacked on feat-a",
            "branch feat-c  base:origin/feat-b  stacked on feat-b",
            "branch docs  base:origin/main",
        ]
    );
    assert!(
        output.human.starts_with(
            "project Widgets\n  id: p1\n  location: local\n  repos:\n    acme/widgets  \
             (primary)\n      branch tidy  base:origin/main\n"
        ),
        "{}",
        output.human
    );
}

/// `--json` lists the branches in the same order, each with `stackedOn`
/// (the parent's name, or null) and `depth` beside the app's own fields.
#[test]
fn json_branches_carry_stacked_on_and_depth() {
    let output = render(vec![
        row("feat-a", "origin/main", Some((None, None, 0, 0))),
        row(
            "feat-b",
            "origin/feat-a",
            Some((Some("id-feat-a"), None, 1, 1)),
        ),
        row(
            "feat-c",
            "origin/feat-b",
            Some((Some("id-feat-b"), None, 2, 2)),
        ),
    ]);

    let fields: Vec<_> = json_branches(&output)
        .iter()
        .map(|branch| {
            (
                branch["branchName"].as_str().unwrap(),
                branch["stackedOn"].clone(),
                branch["depth"].clone(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            ("feat-a", Value::Null, json!(0)),
            ("feat-b", json!("feat-a"), json!(1)),
            ("feat-c", json!("feat-b"), json!(2)),
        ]
    );
    // The app's row is otherwise as it came, its `stack` included.
    let top = &json_branches(&output)[2];
    assert_eq!(top["id"], "id-feat-c");
    assert_eq!(top["baseBranch"], "origin/feat-b");
    assert_eq!(top["stack"]["parentBranchId"], "id-feat-b");
    assert_eq!(output.json["project"]["id"], "p1");
    assert_eq!(
        output.json["repos"][0]["repo"]["githubRepo"],
        "acme/widgets"
    );
}

/// A parent checked out under a de-duplicated name is named as `--branch`
/// takes it, which is not the name in the child's base.
#[test]
fn the_parent_goes_by_its_name_in_the_project() {
    let output = render(vec![
        row("feature-x-2", "origin/main", Some((None, None, 0, 0))),
        row(
            "child",
            "origin/feature-x",
            Some((Some("id-feature-x-2"), None, 1, 1)),
        ),
    ]);

    assert_eq!(
        branch_lines(&output)[1],
        "branch child  base:origin/feature-x  stacked on feature-x-2"
    );
    assert_eq!(json_branches(&output)[1]["stackedOn"], "feature-x-2");
}

/// A base the project does not have is printed as one. `stackedOn` names
/// project branches only, so it is null; the base is in the app's `stack`.
#[test]
fn a_base_outside_the_project_is_marked() {
    let output = render(vec![row(
        "hotfix",
        "origin/release",
        Some((None, Some("release"), 0, 0)),
    )]);

    assert_eq!(
        branch_lines(&output),
        ["branch hotfix  base:origin/release  stacked on release (not in project)"]
    );
    let branch = &json_branches(&output)[0];
    assert_eq!(branch["stackedOn"], Value::Null);
    assert_eq!(branch["depth"], 0);
    assert_eq!(branch["stack"]["externalBase"], "release");
}

/// What a stacked branch's line has after `stacked on` is what every
/// branch's line has: its pull request and its worktree.
#[test]
fn stacked_on_follows_the_base_and_precedes_the_pull_request() {
    let mut child = row(
        "feat-b",
        "origin/feat-a",
        Some((Some("id-feat-a"), None, 1, 1)),
    );
    child["prNumber"] = json!(102);
    child["prState"] = json!("OPEN");
    child["worktreePath"] = json!("/work/feat-b");
    let output = render(vec![
        row("feat-a", "origin/main", Some((None, None, 0, 0))),
        child,
    ]);

    assert_eq!(
        branch_lines(&output)[1],
        "branch feat-b  base:origin/feat-a  stacked on feat-a  PR #102 OPEN  \
         worktree:/work/feat-b"
    );
}

/// A Staged from before stacks sends no `stack`: the branches keep the
/// order it listed them in, with no stack text and no added fields.
#[test]
fn an_app_without_stacks_is_printed_as_before() {
    let output = render(vec![
        row("feat-a", "origin/main", None),
        row("feat-b", "origin/feat-a", None),
    ]);

    assert_eq!(
        branch_lines(&output),
        [
            "branch feat-a  base:origin/main",
            "branch feat-b  base:origin/feat-a",
        ]
    );
    for branch in json_branches(&output) {
        let fields = branch.as_object().unwrap();
        assert!(!fields.contains_key("stackedOn"), "{branch}");
        assert!(!fields.contains_key("depth"), "{branch}");
    }
}

/// A parent the list does not have (a link to a branch that was just
/// deleted) leaves the branch unmarked instead of naming an id.
#[test]
fn a_parent_the_list_lacks_is_not_named() {
    let output = render(vec![row(
        "feat-b",
        "origin/feat-a",
        Some((Some("id-gone"), None, 1, 0)),
    )]);

    assert_eq!(branch_lines(&output), ["branch feat-b  base:origin/feat-a"]);
    assert_eq!(json_branches(&output)[0]["stackedOn"], Value::Null);
}

/// A repo with no branch yet, and a project with no repo, read as before.
#[test]
fn a_repo_with_no_branch_and_a_project_with_no_repo() {
    let output = render(Vec::new());
    assert!(
        output
            .human
            .ends_with("    acme/widgets  (primary)\n      (no branch yet)"),
        "{}",
        output.human
    );
    assert_eq!(json_branches(&output).len(), 0);

    let project_raw = json!({ "id": "p1", "name": "Widgets", "location": "remote" });
    let project: Project = parse(&project_raw, "project").unwrap();
    let none = json!([]);
    let output = render_project(&project, project_raw, &[], &none, &[], &none);
    assert_eq!(
        output.human,
        "project Widgets\n  id: p1\n  location: remote\n  repos:\n    (none)"
    );
    assert_eq!(output.json["repos"], json!([]));
}

// -----------------------------------------------------------------------
// The help, held to the app and to the output
// -----------------------------------------------------------------------

/// One verb's section of the rendered help, on one line.
fn flat_help_of(verb: &str) -> String {
    let help = crate::cli::render_all_help();
    help.split(&format!("=== stagedctl {verb} --help ==="))
        .nth(1)
        .and_then(|rest| rest.split("\n=== ").next())
        .unwrap_or_else(|| panic!("{verb} has no help"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `project get`'s help says what the output above shows: the order, the
/// two marks and the two `--json` fields.
#[test]
fn the_help_describes_the_stack_order_and_fields() {
    let help = flat_help_of("project get");
    for expected in [
        "A repo's branches are listed in the order the app shows them.",
        "Each stack is one block, a branch after the one it is stacked on",
        "marked `stacked on <branch>`, with the name --branch takes",
        "`stacked on <base> (not in project)`",
        "`stackedOn`, the name of the project branch it is stacked on or null",
        "`depth`, the number of project branches under it in its stack",
    ] {
        assert!(help.contains(expected), "help lacks {expected:?}: {help}");
    }
}

/// The fields read here are the ones the app sends, under its names.
#[test]
fn the_stack_fields_are_the_apps() {
    let app = include_str!("../../../../../src/stack.rs");
    let link = &app[app.find("pub struct StackLink {").expect("StackLink")..];
    let link = &link[..link.find("\n}\n").expect("the struct's end")];
    for field in ["parent_branch_id", "external_base", "depth", "position"] {
        assert!(
            link.contains(&format!("pub {field}: ")),
            "the app's stack link has no {field}"
        );
    }
    assert!(app.contains("#[serde(rename_all = \"camelCase\")]\npub struct StackLink {"));
}

/// `project add-branch`'s help says `--base` is how a branch is stacked,
/// and that the app refuses a project branch that is not pushed, as the
/// app words it.
#[test]
fn add_branchs_help_says_base_is_how_a_branch_is_stacked() {
    let help = flat_help_of("project add-branch");
    for expected in [
        "To stack the new branch on a branch the project already has, give that branch as \
         --base, by the name it has on origin.",
        "`stagedctl project get` marks it `stacked on <branch>`.",
        "a --base that is a project branch with commits that are not on origin, or that was \
         never pushed",
    ] {
        assert!(help.contains(expected), "help lacks {expected:?}: {help}");
    }
    let refusal = include_str!("../../../../../src/project_commands/add_branch/unpushed_parent.rs");
    assert!(
        refusal.contains("first: it has commits that are not on origin"),
        "the app no longer refuses an unpushed parent in these words"
    );
}

/// The guide every session's prompt names says what a stack is, how
/// `project get` shows one, how to add to one, and what stays in the app.
#[test]
fn the_guide_explains_stacks() {
    let guide = include_str!("../../../../../resources/stagedctl/guide.md");
    let flat = guide.split_whitespace().collect::<Vec<_>>().join(" ");
    for expected in [
        "A branch whose base is another branch of the project is stacked on it",
        "lists a repo's branches in stack order, a branch after the one it is stacked on",
        "marks a stacked branch `stacked on <branch>`",
        "each branch has `stackedOn` (the name of the project branch under it, or null) and \
         `depth`",
        "To stack a new branch, pass the branch it goes on as `--base` to `add-branch`",
        "That branch must be pushed, with no commits that are not on origin",
        "only when it is restacked, which the user does in the app",
        "a session on a stacked branch must not rebase it onto another branch",
    ] {
        assert!(flat.contains(expected), "the guide lacks {expected:?}");
    }
}
