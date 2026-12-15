//! The store write behind the `create_branch` command, for both transports.
//!
//! The desktop command stored the base as `origin/<name>` and the web arm
//! stored it as sent, so one base reached the store under two spellings.
//! Every reader takes either (`git::origin_ref_for_branch`,
//! `stack::bare`), but a base is also compared as stored: a base that
//! follows GitHub is written only when it differs from the stored one.
//! Both transports write through here, so both store `origin/<name>`.

use crate::git;
use crate::store::{self, Store};

/// The branch `create_branch` writes: a record only, with no worktree yet.
pub(crate) struct NewBranchRow<'a> {
    pub project_id: &'a str,
    pub branch_name: &'a str,
    /// The base, with or without `origin/`.
    pub base_branch: &'a str,
    pub pr_number: Option<u64>,
    pub project_repo_id: Option<&'a str>,
}

/// Write the branch record, with its base as `origin/<name>` whichever way
/// the caller spelled it.
pub(crate) fn create_branch_row(
    store: &Store,
    row: NewBranchRow<'_>,
) -> Result<store::Branch, String> {
    let base = git::origin_ref_for_branch(row.base_branch);
    let mut branch = store::Branch::new(row.project_id, row.branch_name, &base);
    if let Some(pr) = row.pr_number {
        branch = branch.with_pr(pr);
    }
    if let Some(repo_id) = row.project_repo_id {
        branch = branch.with_project_repo(repo_id);
    }
    store.create_branch(&branch).map_err(|e| e.to_string())?;
    Ok(branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored_base(given: &str) -> String {
        let store = Store::in_memory().unwrap();
        let project = store::Project::named("Widget fixes");
        store.create_project(&project).unwrap();
        let written = create_branch_row(
            &store,
            NewBranchRow {
                project_id: &project.id,
                branch_name: "feature",
                base_branch: given,
                pr_number: None,
                project_repo_id: None,
            },
        )
        .unwrap();
        store
            .get_branch(&written.id)
            .unwrap()
            .expect("the branch is written")
            .base_branch
    }

    #[test]
    fn either_spelling_of_a_base_is_stored_as_the_origin_ref() {
        assert_eq!(stored_base("main"), "origin/main");
        assert_eq!(stored_base("origin/main"), "origin/main");
        assert_eq!(stored_base(" main "), "origin/main");
        // A base with a slash of its own is not mistaken for a remote ref.
        assert_eq!(stored_base("feature/base"), "origin/feature/base");
        assert_eq!(stored_base("origin/feature/base"), "origin/feature/base");
    }

    #[test]
    fn the_pull_request_and_the_repo_row_are_written_with_the_branch() {
        let store = Store::in_memory().unwrap();
        let project = store::Project::named("Widget fixes");
        store.create_project(&project).unwrap();
        let repo = store::ProjectRepo::new(&project.id, "acme/widgets", None).primary();
        store.create_project_repo(&repo, "feature").unwrap();

        let written = create_branch_row(
            &store,
            NewBranchRow {
                project_id: &project.id,
                branch_name: "feature",
                base_branch: "main",
                pr_number: Some(12),
                project_repo_id: Some(&repo.id),
            },
        )
        .unwrap();

        let stored = store.get_branch(&written.id).unwrap().unwrap();
        assert_eq!(stored.pr_number, Some(12));
        assert_eq!(stored.project_repo_id.as_deref(), Some(repo.id.as_str()));
        assert_eq!(stored.base_branch, "origin/main");
    }

    /// The two transports of `create_branch`, each held to the one write.
    /// The web arm cannot be driven in a test, since `dispatch` takes an
    /// app handle, so this reads both sources.
    #[test]
    fn both_transports_write_through_the_shared_row() {
        let command = {
            let source = include_str!("../branches.rs");
            let start = source
                .find("pub async fn create_branch(")
                .expect("branches.rs should define the `create_branch` command");
            let rest = &source[start..];
            &rest[..rest.find("\n}\n").expect("the command should end")]
        };
        let arm = {
            let source = include_str!("../web_server.rs");
            let start = source
                .find("\"create_branch\" =>")
                .expect("dispatch should have a `create_branch` arm");
            let rest = &source[start..];
            &rest[..rest
                .find("\"delete_branch\" =>")
                .expect("the arm after `create_branch`")]
        };
        for (what, source) in [
            ("`create_branch` Tauri command", command),
            ("web `create_branch` arm", arm),
        ] {
            assert!(
                source.contains("create_branch_row("),
                "the {what} must write through the shared row: {source}"
            );
            for inline in ["Branch::new(", ".create_branch(", "format!(\"origin/"] {
                assert!(
                    !source.contains(inline),
                    "the {what} must not write or spell the base itself (`{inline}`): {source}"
                );
            }
        }
    }
}
