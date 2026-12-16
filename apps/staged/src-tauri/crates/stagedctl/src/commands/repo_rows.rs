//! Which of a project's repo rows a `--repo` address names.
//!
//! Every verb that takes `--repo` finds the row here, so an address one
//! verb takes is an address they all take: `project add-repo` (to refuse a
//! repo the project has), `project add-branch`, `session list` and the
//! verbs that address one branch (`timeline show`, `session start` and the
//! rest).

use super::{repo_address, Project, RepoAddress, RepoRow};
use crate::client::CtlError;

/// A subpath as the app stores it: without surrounding whitespace or
/// slashes, and `None` when nothing is left.
pub(crate) fn normalize_subpath(subpath: Option<&str>) -> Option<&str> {
    let normalized = subpath?.trim().trim_matches('/').trim();
    (!normalized.is_empty()).then_some(normalized)
}

/// The repo row `address` names, if the project has it. Repo names compare
/// without case, as GitHub's do. Subpaths compare exactly, once both are
/// normalised, so `o/r:sub`, `o/r:/sub/` and `o/r: sub ` are one row.
pub(crate) fn find_repo_row<'a>(
    repos: &'a [RepoRow],
    address: &RepoAddress,
) -> Option<&'a RepoRow> {
    let wanted_repo = address.github_repo.trim();
    let wanted_subpath = normalize_subpath(address.subpath.as_deref());
    repos.iter().find(|row| {
        row.github_repo.trim().eq_ignore_ascii_case(wanted_repo)
            && normalize_subpath(row.subpath.as_deref()) == wanted_subpath
    })
}

/// [`find_repo_row`] for a verb that needs the row: a repo the project does
/// not have is `not_found`, and the error lists the ones it has.
pub(super) fn repo_at_address<'a>(
    project: &Project,
    repos: &'a [RepoRow],
    address: &RepoAddress,
) -> Result<&'a RepoRow, CtlError> {
    find_repo_row(repos, address).ok_or_else(|| {
        let attached: Vec<String> = repos
            .iter()
            .map(|r| repo_address(&r.github_repo, r.subpath.as_deref()))
            .collect();
        CtlError::command(
            "not_found",
            format!(
                "project {:?} has no repo {}. Attached repos: {}",
                project.name,
                repo_address(&address.github_repo, address.subpath.as_deref()),
                if attached.is_empty() {
                    "none".to_string()
                } else {
                    attached.join(", ")
                }
            ),
        )
    })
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
            // A row stored with a slash, as an older app could write one.
            { "id": "r3", "githubRepo": "acme/gadgets", "subpath": "/apps/web/" },
        ]))
        .unwrap()
    }

    fn row_of(typed: &str) -> Option<String> {
        let address = RepoAddress::parse(typed).unwrap();
        find_repo_row(&repos(), &address).map(|row| row.id.clone())
    }

    #[test]
    fn a_subpath_is_normalised() {
        assert_eq!(normalize_subpath(None), None);
        assert_eq!(normalize_subpath(Some("")), None);
        assert_eq!(normalize_subpath(Some(" / ")), None);
        assert_eq!(normalize_subpath(Some("apps/web")), Some("apps/web"));
        assert_eq!(normalize_subpath(Some(" /apps/web/ ")), Some("apps/web"));
    }

    /// One row, however the address is typed. `find_repo_row` is the one
    /// matcher, so this holds for every verb that takes `--repo`.
    #[test]
    fn an_address_names_one_row_however_its_subpath_is_typed() {
        for typed in [
            "acme/widgets:services/auth",
            "acme/widgets:/services/auth",
            "acme/widgets:services/auth/",
            "acme/widgets:/services/auth/",
            "acme/widgets: services/auth ",
            "ACME/Widgets:services/auth",
        ] {
            assert_eq!(row_of(typed).as_deref(), Some("r2"), "{typed}");
        }
        for typed in [
            "acme/widgets",
            "acme/widgets:",
            "acme/widgets:/",
            "Acme/Widgets",
        ] {
            assert_eq!(row_of(typed).as_deref(), Some("r1"), "{typed}");
        }
        // The stored subpath is normalised too.
        for typed in ["acme/gadgets:apps/web", "acme/gadgets:/apps/web/"] {
            assert_eq!(row_of(typed).as_deref(), Some("r3"), "{typed}");
        }
        // Subpaths are otherwise exact: case, and every directory.
        for typed in [
            "acme/widgets:services",
            "acme/widgets:Services/Auth",
            "acme/widgets:services/auth/src",
            "acme/gadgets",
            "acme/sprockets",
        ] {
            assert_eq!(row_of(typed), None, "{typed}");
        }
    }

    /// What the verbs that address one branch (`timeline show`, `session
    /// start`, ...) resolve `--repo` with.
    #[test]
    fn the_branch_verbs_take_a_hand_typed_subpath() {
        let repos = repos();
        let address = RepoAddress::parse("acme/widgets:/services/auth/").unwrap();
        let row = repo_at_address(&project(), &repos, &address).unwrap();
        assert_eq!(row.id, "r2");
    }

    /// The verbs reach the matcher: none of them compares a subpath on its
    /// own. Pinned by source text, since the branch verbs resolve through a
    /// connected client.
    #[test]
    fn every_verb_finds_its_repo_row_through_the_one_matcher() {
        let commands = include_str!("../commands.rs");
        let session_filter = include_str!("session_filter.rs");
        let projects = include_str!("../projects.rs");
        let add_branch = include_str!("../projects/add_branch.rs");
        for (file, source) in [
            ("commands.rs", commands),
            ("commands/session_filter.rs", session_filter),
            ("projects.rs", projects),
            ("projects/add_branch.rs", add_branch),
        ] {
            let code = source.split("#[cfg(test)]").next().unwrap();
            assert!(
                !code.contains("subpath.as_deref() =="),
                "{file} compares a subpath itself"
            );
        }
        let start = "fn resolve_branch(";
        let resolve = &commands[commands.find(start).expect(start)..];
        let resolve = &resolve[..resolve.find("\n}\n").expect("the end of resolve_branch")];
        assert!(
            resolve.contains("repo_at_address(project, &repos, &address)?"),
            "{resolve}"
        );
        assert!(session_filter.contains("find_repo_row(repos, &address)"));
        assert!(projects.contains("find_repo_row(attached, address)"));
    }

    #[test]
    fn a_repo_the_project_lacks_is_not_found_and_lists_the_ones_it_has() {
        let repos = repos();
        let address = RepoAddress::parse("acme/widgets:/services/").unwrap();
        let err = repo_at_address(&project(), &repos, &address).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(
            err.to_string(),
            "not_found: project \"Fix login\" has no repo acme/widgets:/services/. Attached \
             repos: acme/widgets, acme/widgets:services/auth, acme/gadgets:/apps/web/"
        );
        let err = repo_at_address(&project(), &[], &address).unwrap_err();
        assert!(err.to_string().ends_with("Attached repos: none"), "{err}");
    }
}
