//! The `project add-branch` write: a branch on a repo the project already
//! has.
//!
//! `project add-repo` attaches a repo with its first branch and refuses a
//! repo the project has. This is the verb for every branch after that one.
//! It is one write followed by at most one read: the app's answer is the
//! branch it wrote, and only a pull request's note is read back.
//!
//! The app checks the branch against the repo (`project_commands::control`
//! in the app) and its refusals pass through verbatim: a name or pull
//! request the repo already has in the project, a remote project, a base
//! the repo lacks. Two things are decided here. Which flags go together,
//! and which repo row `--repo` names, since the app's command takes the
//! row's id.

use serde_json::{json, Map, Value};

use super::{
    find_attached, find_pr_note, invalid, landed_but_unread, normalize_subpath, note_json, NoteRow,
    RepoRequest, Setup,
};
use crate::client::{Client, CtlError};
use crate::commands::{
    branch_summary, find_project, parse, repo_address, BranchRow, CmdOutput, Project, RepoAddress,
    RepoRow,
};

/// The dispatch command behind the verb. A Staged from before it reached
/// the control server refuses it as not allowlisted (404), so the transport
/// appends an "update Staged" hint to it.
pub const ADD_BRANCH_COMMAND: &str = "add_project_branch";

// =============================================================================
// The branch flags
// =============================================================================

/// The branch a caller asked for: `--repo` with `--branch` or `--pr`, and
/// `--base`, once the pairing rules passed. Values are kept as typed. The
/// app trims the name and resolves it against the repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRequest {
    pub address: RepoAddress,
    pub branch: Option<String>,
    pub pr: Option<u64>,
    pub base: Option<String>,
}

impl BranchRequest {
    /// The flags of `project add-branch`. The pairings are `add-repo`'s: a
    /// pull request brings its own branch and base. One more rule holds
    /// here: a branch or a pull request must be given. `add-repo` without
    /// either names the branch after the project, and that name went to the
    /// repo's first branch.
    pub fn from_flags(
        repo: &str,
        branch: Option<&str>,
        pr: Option<u64>,
        base: Option<&str>,
    ) -> Result<Self, CtlError> {
        let RepoRequest {
            address,
            branch,
            pr,
            base,
            ..
        } = RepoRequest::from_flags(repo, branch, pr, base, false)?;
        if branch.is_none() && pr.is_none() {
            return Err(invalid(
                "give --branch <name> or --pr <number>: only a repo's first branch is named \
                 after the project, so a branch added to it needs a name of its own",
            ));
        }
        Ok(Self {
            address,
            branch,
            pr,
            base,
        })
    }
}

/// The `add_project_branch` request, under the names the control surface
/// takes. The repo is named by its row, so no `githubRepo` or `subpath` is
/// sent. A flag that was not given is left out, and `headRepo` is never
/// sent: the app refuses it from a control caller.
pub(crate) fn add_branch_args(
    project_id: &str,
    project_repo_id: &str,
    request: &BranchRequest,
) -> Value {
    let mut args = Map::new();
    args.insert("projectId".into(), json!(project_id));
    args.insert("projectRepoId".into(), json!(project_repo_id));
    if let Some(branch) = &request.branch {
        args.insert("branchName".into(), json!(branch));
    }
    if let Some(pr) = request.pr {
        args.insert("prNumber".into(), json!(pr));
    }
    if let Some(base) = &request.base {
        args.insert("defaultBranch".into(), json!(base));
    }
    Value::Object(args)
}

// =============================================================================
// The repo row
// =============================================================================

/// The refusal for a `--repo` the project does not have. It lists what the
/// project has, as the other verbs' `--repo` refusals do, and names the
/// verb that attaches a repo.
fn not_attached(project: &Project, attached: &[RepoRow], address: &RepoAddress) -> CtlError {
    let wanted = repo_address(
        address.github_repo.trim(),
        normalize_subpath(address.subpath.as_deref()),
    );
    let has: Vec<String> = attached
        .iter()
        .map(|row| repo_address(&row.github_repo, row.subpath.as_deref()))
        .collect();
    CtlError::command(
        "not_found",
        format!(
            "project {:?} has no repo {wanted}. Attached repos: {}. add-branch adds a branch \
             to a repo the project already has; attach {wanted}, with its first branch, using \
             `stagedctl project add-repo`",
            project.name,
            if has.is_empty() {
                "none".to_string()
            } else {
                has.join(", ")
            }
        ),
    )
}

/// The app's own row for `repo`, as `list_project_repos` returned it.
fn raw_repo_row(repos_raw: &Value, repo: &RepoRow) -> Value {
    repos_raw
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row.get("id").and_then(Value::as_str) == Some(repo.id.as_str()))
        })
        .cloned()
        .unwrap_or(Value::Null)
}

// =============================================================================
// project add-branch
// =============================================================================

pub fn project_add_branch(
    client: &Client,
    needle: &str,
    request: &BranchRequest,
) -> Result<CmdOutput, CtlError> {
    add_branch_with(
        |command, args| client.invoke(command, args),
        needle,
        request,
    )
}

/// [`project_add_branch`] over any `invoke`, so it can be tested without a
/// Client.
///
/// `<PROJECT>` resolves as it does for `add-repo`, among the projects
/// `list_projects` returns. `--repo` resolves among the project's repo
/// rows the way `add-repo`'s duplicate check compares them, so the address
/// `add-repo` refuses as `already_attached` is the one this verb takes.
///
/// The name is not checked against the project's branches first. The app
/// refuses a branch in use before it asks GitHub anything, and it alone
/// knows a pull request's branch.
pub(crate) fn add_branch_with(
    mut invoke: impl FnMut(&str, Value) -> Result<Value, CtlError>,
    needle: &str,
    request: &BranchRequest,
) -> Result<CmdOutput, CtlError> {
    let projects_raw = invoke("list_projects", json!({}))?;
    let projects: Vec<Project> = parse(&projects_raw, "project list")?;
    let project = find_project(&projects, needle)?.clone();

    let repos_raw = invoke("list_project_repos", json!({ "projectId": project.id }))?;
    let repos: Vec<RepoRow> = parse(&repos_raw, "project repo list")?;
    let Some(repo) = find_attached(&repos, &request.address) else {
        return Err(not_attached(&project, &repos, &request.address));
    };
    let shown = repo_address(&repo.github_repo, repo.subpath.as_deref());

    let args = add_branch_args(&project.id, &repo.id, request);
    let added = invoke(ADD_BRANCH_COMMAND, args.clone())?;

    let reread = parse::<BranchRow>(&added, "added branch").and_then(|branch| {
        let note = match branch.pr_number {
            Some(number) => find_pr_note(&mut invoke, &project.id, number)?,
            None => None,
        };
        Ok((branch, note))
    });
    match reread {
        Ok((branch, note)) => Ok(render_branch_added(
            &project,
            &shown,
            raw_repo_row(&repos_raw, repo),
            &branch,
            added,
            note.as_ref(),
        )),
        Err(error) => {
            // The app's name for the branch where its answer has one: a
            // pull request's branch was never typed.
            let name = added
                .get("branchName")
                .and_then(Value::as_str)
                .or(request.branch.as_deref());
            let what = match (name, request.pr) {
                (Some(name), _) => format!("branch {name}"),
                (None, Some(number)) => format!("the branch of pull request #{number}"),
                (None, None) => "a branch".to_string(),
            };
            let human = format!(
                "{what} added to {shown} in project {:?}\n  (added; re-reading it failed)\n\
                 next: stagedctl project get {}",
                project.name, project.id
            );
            Err(landed_but_unread(
                ADD_BRANCH_COMMAND,
                args,
                added,
                human,
                error,
            ))
        }
    }
}

/// `project add-branch`'s output: the new branch as `project get` prints
/// one, the pull request note if one was saved, the setup the app started,
/// and the flags that address the branch from now on. `--json` is
/// `{ ok, projectId, repo, branch }` with the app's rows, plus the note's
/// id and title.
///
/// `shown` is the repo's address as the project has it, which is what the
/// other verbs' `--repo` takes.
pub(crate) fn render_branch_added(
    project: &Project,
    shown: &str,
    repo_raw: Value,
    branch: &BranchRow,
    branch_raw: Value,
    note: Option<&NoteRow>,
) -> CmdOutput {
    let mut human = vec![
        format!(
            "branch {} added to {shown} in project {:?}",
            branch.branch_name, project.name
        ),
        format!("  {}", branch_summary(branch)),
    ];
    if let Some(note) = note {
        human.push(format!(
            "  note: #project-note:{}  {}",
            note.id,
            note.title.trim()
        ));
    }
    // The app adds a branch to a local project only. Should it ever answer
    // with a workspace branch, nothing here knows what it started for it.
    let setup = Setup::of(branch, &[]);
    if setup == Setup::Worktree {
        human.push(format!("  setup: {}", setup.line()));
    }
    // A repo with several branches is no longer named by --repo alone.
    human.push(format!(
        "  address: --repo {shown} --branch {}",
        branch.branch_name
    ));
    human.push(format!("next: stagedctl project get {}", project.id));

    let mut json = Map::new();
    json.insert("ok".into(), json!(true));
    json.insert("projectId".into(), json!(project.id));
    json.insert("repo".into(), repo_raw);
    json.insert("branch".into(), branch_raw);
    if let Some(note) = note {
        json.insert("note".into(), note_json(note));
    }
    CmdOutput {
        json: Value::Object(json),
        human: human.join("\n"),
    }
}

#[cfg(test)]
mod tests;
