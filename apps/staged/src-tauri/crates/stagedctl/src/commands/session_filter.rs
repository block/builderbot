//! Which branches `session list --repo [--branch]` keeps.

use std::collections::HashSet;

use super::{find_repo_row, repo_address, BranchRow, Project, RepoAddress, RepoRow};
use crate::client::CtlError;

/// The ids of the branches `session list --repo [--branch]` keeps: every
/// branch the project has of the repo, or the one `--branch` names.
///
/// The repo is found the way every verb finds one (see [`find_repo_row`]),
/// so an address `project add-branch` takes is one this takes.
///
/// A name the repo has no branch of is an error, not an empty filter, which
/// would print as "no sessions" for a mistyped name. A repo with no branch
/// at all and no `--branch` keeps nothing, as before.
pub(super) fn session_branch_filter(
    project: &Project,
    repos: &[RepoRow],
    branches: &[BranchRow],
    repo_flag: &str,
    branch_flag: Option<&str>,
) -> Result<HashSet<String>, CtlError> {
    let address = RepoAddress::parse(repo_flag)?;
    let repo = find_repo_row(repos, &address).ok_or_else(|| {
        CtlError::command(
            "not_found",
            format!(
                "project {:?} has no repo {}",
                project.name,
                repo_address(&address.github_repo, address.subpath.as_deref())
            ),
        )
    })?;
    let on_repo: Vec<&BranchRow> = branches
        .iter()
        .filter(|b| b.project_repo_id.as_deref() == Some(repo.id.as_str()))
        .collect();
    let Some(name) = branch_flag else {
        return Ok(on_repo.iter().map(|b| b.id.clone()).collect());
    };
    let kept: HashSet<String> = on_repo
        .iter()
        .filter(|b| b.branch_name == name)
        .map(|b| b.id.clone())
        .collect();
    if kept.is_empty() {
        let shown = repo_address(&repo.github_repo, repo.subpath.as_deref());
        let names: Vec<&str> = on_repo.iter().map(|b| b.branch_name.as_str()).collect();
        return Err(CtlError::command(
            "not_found",
            format!(
                "repo {shown} has no branch named {name:?} in project {:?}. Branches: {}",
                project.name,
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            ),
        ));
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn project() -> Project {
        serde_json::from_value(json!({ "id": "p1", "name": "Fix login" })).unwrap()
    }

    fn repos() -> Vec<RepoRow> {
        serde_json::from_value(json!([
            { "id": "r1", "githubRepo": "acme/widgets" },
            { "id": "r2", "githubRepo": "acme/widgets", "subpath": "services/auth" },
            { "id": "r3", "githubRepo": "acme/gadgets" },
        ]))
        .unwrap()
    }

    /// Two branches of `acme/widgets`, one under its subpath that shares a
    /// name with the first, and a repo with no branch.
    fn branches() -> Vec<BranchRow> {
        serde_json::from_value(json!([
            { "id": "b1", "projectRepoId": "r1", "branchName": "mt/fix-login" },
            { "id": "b2", "projectRepoId": "r1", "branchName": "mt/part-2" },
            { "id": "b3", "projectRepoId": "r2", "branchName": "mt/fix-login" },
        ]))
        .unwrap()
    }

    fn kept(repo: &str, branch: Option<&str>) -> Result<Vec<String>, CtlError> {
        let mut ids: Vec<String> =
            session_branch_filter(&project(), &repos(), &branches(), repo, branch)?
                .into_iter()
                .collect();
        ids.sort();
        Ok(ids)
    }

    #[test]
    fn a_repo_alone_keeps_every_branch_the_project_has_of_it() {
        assert_eq!(kept("acme/widgets", None).unwrap(), vec!["b1", "b2"]);
        assert_eq!(
            kept("Acme/Widgets:services/auth", None).unwrap(),
            vec!["b3"]
        );
        // A repo with no branch keeps nothing, and is no error.
        assert!(kept("acme/gadgets", None).unwrap().is_empty());
    }

    #[test]
    fn a_branch_keeps_that_branch_of_the_repo_only() {
        assert_eq!(kept("acme/widgets", Some("mt/part-2")).unwrap(), vec!["b2"]);
        // The same name under another subpath is another branch.
        assert_eq!(
            kept("acme/widgets", Some("mt/fix-login")).unwrap(),
            vec!["b1"]
        );
        assert_eq!(
            kept("acme/widgets:services/auth", Some("mt/fix-login")).unwrap(),
            vec!["b3"]
        );
    }

    /// The subpath is compared as `project add-repo` and `project
    /// add-branch` compare it: without surrounding slashes or whitespace.
    /// A hand-typed spelling of an address those verbs take is taken here.
    #[test]
    fn a_subpath_is_matched_however_it_is_typed() {
        for typed in [
            "acme/widgets:services/auth",
            "acme/widgets:/services/auth/",
            "acme/widgets:services/auth/",
            "ACME/Widgets: services/auth ",
        ] {
            assert_eq!(kept(typed, None).unwrap(), vec!["b3"], "{typed}");
            assert_eq!(
                kept(typed, Some("mt/fix-login")).unwrap(),
                vec!["b3"],
                "{typed}"
            );
        }
        // A subpath that is only slashes is the repo's root.
        assert_eq!(kept("acme/widgets:/", None).unwrap(), vec!["b1", "b2"]);
        // Another directory is still another repo row.
        let err = kept("acme/widgets:/services/", None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "not_found: project \"Fix login\" has no repo acme/widgets:/services/"
        );
    }

    #[test]
    fn a_name_the_repo_has_no_branch_of_is_an_error_that_lists_its_branches() {
        // Not an empty filter: that would print as "no sessions".
        let err = kept("acme/widgets", Some("mt/part-3")).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(
            err.to_string(),
            "not_found: repo acme/widgets has no branch named \"mt/part-3\" in project \
             \"Fix login\". Branches: mt/fix-login, mt/part-2"
        );
        // Names are exact, as they are for the other verbs' --branch.
        assert!(kept("acme/widgets", Some("MT/part-2")).is_err());
        // A branch of the subpath is not one of the root.
        let err = kept("acme/widgets:services/auth", Some("mt/part-2")).unwrap_err();
        assert!(err.to_string().ends_with("Branches: mt/fix-login"), "{err}");
        let err = kept("acme/gadgets", Some("main")).unwrap_err();
        assert!(err.to_string().ends_with("Branches: none"), "{err}");
    }

    #[test]
    fn a_repo_the_project_does_not_have_is_not_found() {
        for branch in [None, Some("mt/fix-login")] {
            let err = kept("acme/sprockets", branch).unwrap_err();
            assert_eq!(
                err.to_string(),
                "not_found: project \"Fix login\" has no repo acme/sprockets"
            );
        }
        let err = kept("widgets", None).unwrap_err();
        assert!(err.to_string().starts_with("invalid_arguments:"), "{err}");
    }
}
