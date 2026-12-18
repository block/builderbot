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
///
/// `feat-a` is checked out under a de-duplicated name. Its child names it
/// as `--branch` takes it, which is not the name in the child's base, and
/// says so between its base and its pull request.
///
/// `--json` has the branches in the same order, each with `stackedOn` (the
/// parent's name, or null) and `depth` beside the app's own fields.
#[test]
fn branches_are_listed_in_stack_order_with_what_they_are_stacked_on() {
    let mut feat_b = row(
        "feat-b",
        "origin/feat-a",
        Some((Some("id-feat-a-2"), None, 1, 2)),
    );
    feat_b["prNumber"] = json!(102);
    feat_b["prState"] = json!("OPEN");
    let output = render(vec![
        row("feat-a-2", "origin/main", Some((None, None, 0, 1))),
        row("docs", "origin/main", Some((None, None, 0, 4))),
        feat_b,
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
            "branch feat-a-2  base:origin/main",
            "branch feat-b  base:origin/feat-a  stacked on feat-a-2  PR #102 OPEN",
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
            ("tidy", Value::Null, json!(0)),
            ("feat-a-2", Value::Null, json!(0)),
            ("feat-b", json!("feat-a-2"), json!(1)),
            ("feat-c", json!("feat-b"), json!(2)),
            ("docs", Value::Null, json!(0)),
        ]
    );
    // The app's row is otherwise as it came, its `stack` included.
    let top = &json_branches(&output)[3];
    assert_eq!(top["id"], "id-feat-c");
    assert_eq!(top["baseBranch"], "origin/feat-b");
    assert_eq!(top["stack"]["parentBranchId"], "id-feat-b");
    assert_eq!(output.json["project"]["id"], "p1");
    assert_eq!(
        output.json["repos"][0]["repo"]["githubRepo"],
        "acme/widgets"
    );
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

/// A repo with no branch yet reads as before.
#[test]
fn a_repo_with_no_branch_says_so() {
    let output = render(Vec::new());
    assert!(
        output
            .human
            .ends_with("    acme/widgets  (primary)\n      (no branch yet)"),
        "{}",
        output.human
    );
    assert_eq!(json_branches(&output).len(), 0);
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
