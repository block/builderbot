//! What `project get` prints: a project's repos, and under each its
//! branches in the order the app shows them.
//!
//! The app derives each branch's place in the project's stacks on every
//! read of the branch list (`stack` on a branch row): the project branch it
//! is stacked on, a base the project does not have, how many project
//! branches are under it, and its position in the list. A stacked branch is
//! one whose base is another branch instead of the repo's default branch.
//!
//! Three things are made of that here:
//!
//! - **The order.** A repo's branches are sorted on the app's position, so
//!   each stack is one block with a branch after the one it is stacked on.
//!   That is the order of the cards in the project view.
//! - **`stacked on <name>`** after a stacked branch's base. The name is the
//!   parent's as `--branch` takes it, which is not always the base's: a
//!   pull request checked out under a de-duplicated name pushes to another.
//! - **`stackedOn` and `depth`** on each branch in `--json`, so a caller
//!   reads the parent's name without joining ids.
//!
//! A Staged from before stacks sends no `stack`. Its branches keep the
//! order it listed them in and get neither the text nor the fields.

use serde_json::{json, Value};

use super::{branch_summary_with, repo_address, BranchRow, CmdOutput, Project, RepoRow};

/// What a branch is stacked on, by the link the app gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StackedOn<'a> {
    /// A branch of the project, by the name `--branch` takes.
    ProjectBranch(&'a str),
    /// A branch the project does not have, by its name on origin.
    Outside(&'a str),
}

/// What `branch` is stacked on among `project_branches`. `None` for a
/// branch that is stacked on nothing, and for one with no `stack`.
pub(crate) fn stacked_on<'a>(
    branch: &'a BranchRow,
    project_branches: &'a [BranchRow],
) -> Option<StackedOn<'a>> {
    let stack = branch.stack.as_ref()?;
    if let Some(parent_id) = stack.parent_branch_id.as_deref() {
        return project_branches
            .iter()
            .find(|other| other.id == parent_id)
            .map(|parent| StackedOn::ProjectBranch(parent.branch_name.as_str()));
    }
    stack.external_base.as_deref().map(StackedOn::Outside)
}

/// The indexes in `project_branches` of the branches on `repo_id`, in the
/// order the app shows them. Branches with no `stack` keep the order they
/// were listed in, after any that have one.
fn repo_branches_in_stack_order(project_branches: &[BranchRow], repo_id: &str) -> Vec<usize> {
    let mut on_repo: Vec<usize> = project_branches
        .iter()
        .enumerate()
        .filter(|(_, branch)| branch.project_repo_id.as_deref() == Some(repo_id))
        .map(|(index, _)| index)
        .collect();
    // Stable, so a list with no positions is left as it came.
    on_repo.sort_by_key(|&index| {
        project_branches[index]
            .stack
            .as_ref()
            .map_or(u32::MAX, |stack| stack.position)
    });
    on_repo
}

/// The app's row for a branch with `stackedOn` and `depth` beside its
/// fields: the name of the project branch it is stacked on, or null, and
/// how many project branches are under it. A row with no `stack` is
/// returned as it came.
fn with_stack_fields(mut raw: Value, branch: &BranchRow, project_branches: &[BranchRow]) -> Value {
    let (Some(stack), Some(fields)) = (branch.stack.as_ref(), raw.as_object_mut()) else {
        return raw;
    };
    let name = match stacked_on(branch, project_branches) {
        Some(StackedOn::ProjectBranch(name)) => json!(name),
        Some(StackedOn::Outside(_)) | None => Value::Null,
    };
    fields.insert("stackedOn".into(), name);
    fields.insert("depth".into(), json!(stack.depth));
    raw
}

/// `project get`'s output for a project as the app returned it: its row,
/// its repo rows and its branch rows, each parsed and as they came.
pub(crate) fn render_project(
    project: &Project,
    project_raw: Value,
    repos: &[RepoRow],
    repos_raw: &Value,
    branches: &[BranchRow],
    branches_raw: &Value,
) -> CmdOutput {
    let mut joined = Vec::new();
    let mut human = vec![
        format!("project {}", project.name),
        format!("  id: {}", project.id),
        format!(
            "  location: {}",
            project.location.as_deref().unwrap_or("local")
        ),
        "  repos:".to_string(),
    ];
    if repos.is_empty() {
        human.push("    (none)".to_string());
    }
    for (i, repo) in repos.iter().enumerate() {
        let address = repo_address(&repo.github_repo, repo.subpath.as_deref());
        human.push(format!(
            "    {address}{}",
            if repo.is_primary { "  (primary)" } else { "" }
        ));
        let order = repo_branches_in_stack_order(branches, &repo.id);
        if order.is_empty() {
            human.push("      (no branch yet)".to_string());
        }
        let mut repo_branches = Vec::with_capacity(order.len());
        for index in order {
            let branch = &branches[index];
            let on = match stacked_on(branch, branches) {
                Some(StackedOn::ProjectBranch(name)) => Some(name.to_string()),
                Some(StackedOn::Outside(base)) => Some(format!("{base} (not in project)")),
                None => None,
            };
            human.push(format!(
                "      {}",
                branch_summary_with(branch, on.as_deref())
            ));
            repo_branches.push(with_stack_fields(
                branches_raw.get(index).cloned().unwrap_or(Value::Null),
                branch,
                branches,
            ));
        }
        joined.push(json!({
            "repo": repos_raw.get(i).cloned().unwrap_or(Value::Null),
            "branches": repo_branches,
        }));
    }

    CmdOutput {
        json: json!({ "project": project_raw, "repos": joined }),
        human: human.join("\n"),
    }
}

#[cfg(test)]
mod tests;
