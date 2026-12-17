//! What a worktree setup says when the branch's base is not on origin.
//!
//! A worktree starts from `origin/<base>`, and the setup fetches the base
//! first. Git's own words for a base origin does not have are "couldn't
//! find remote ref", which names neither the branch that needs it nor what
//! to do. The usual cause is a branch stacked on a project branch that was
//! never pushed, so the message names that branch.

use crate::git::branch_name_without_origin;
use crate::stack::inputs::{listed_project_branches, project_stack_links};
use crate::stack::DefaultBranches;
use crate::store::{self, Store};

/// The setup error for `branch`, whose base origin does not have.
///
/// The base is looked up among the project's branches the way the stack
/// reads it. A failed lookup costs the parent's name and nothing else.
pub(super) fn base_not_on_origin(store: &Store, branch: &store::Branch, repo_slug: &str) -> String {
    let base = branch_name_without_origin(branch.base_branch.trim());
    let parent = stack_parent(store, branch).unwrap_or_else(|error| {
        log::warn!(
            "Could not look up the project branch '{}' is based on: {error}",
            branch.branch_name
        );
        None
    });
    base_not_on_origin_message(&branch.branch_name, base, repo_slug, parent.as_ref())
}

/// The project branch `branch` is stacked on, if its base names one.
fn stack_parent(store: &Store, branch: &store::Branch) -> Result<Option<store::Branch>, String> {
    let listed = listed_project_branches(store, &branch.project_id)?;
    let links = project_stack_links(
        store,
        &branch.project_id,
        &listed,
        &DefaultBranches::default(),
    )?;
    let Some(parent_id) = links
        .get(&branch.id)
        .and_then(|link| link.parent_branch_id.clone())
    else {
        return Ok(None);
    };
    Ok(listed
        .into_iter()
        .map(|(listed, _)| listed)
        .find(|listed| listed.id == parent_id))
}

fn base_not_on_origin_message(
    branch: &str,
    base: &str,
    repo_slug: &str,
    parent: Option<&store::Branch>,
) -> String {
    let lead = format!(
        "'{branch}' is based on '{base}', which is not on origin ({repo_slug}), so its \
         worktree has nothing to start from."
    );
    match parent {
        Some(parent) if parent.pr_state.as_deref() == Some("MERGED") => {
            let merged = match parent.pr_number {
                Some(number) => format!("pull request #{number} of '{}'", parent.branch_name),
                None => format!("the pull request of '{}'", parent.branch_name),
            };
            format!(
                "{lead} That is {merged} in this project, which is merged and whose branch \
                 is gone from origin. Change the base of '{branch}', then retry."
            )
        }
        Some(parent) => format!(
            "{lead} That is '{}' in this project, which has not been pushed. Push it, then \
             retry.",
            parent.branch_name
        ),
        None => format!("{lead} Push '{base}', or change the base of '{branch}', then retry."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        store: Store,
        project: store::Project,
        repo: store::ProjectRepo,
    }

    fn fixture() -> Fixture {
        let store = Store::in_memory().unwrap();
        let project = store::Project::named("Widget fixes");
        store.create_project(&project).unwrap();
        let repo = store::ProjectRepo::new(&project.id, "acme/widgets", None).primary();
        store.create_project_repo(&repo, "feat-a").unwrap();
        Fixture {
            store,
            project,
            repo,
        }
    }

    impl Fixture {
        fn branch(&self, name: &str, base: &str) -> store::Branch {
            let branch =
                store::Branch::new(&self.project.id, name, base).with_project_repo(&self.repo.id);
            self.store.create_branch(&branch).unwrap();
            branch
        }
    }

    #[test]
    fn a_base_that_is_an_unpushed_project_branch_is_named_with_the_remedy() {
        let f = fixture();
        f.branch("feat-a", "origin/main");
        let child = f.branch("feat-b", "origin/feat-a");

        assert_eq!(
            base_not_on_origin(&f.store, &child, "acme/widgets"),
            "'feat-b' is based on 'feat-a', which is not on origin (acme/widgets), so its \
             worktree has nothing to start from. That is 'feat-a' in this project, which has \
             not been pushed. Push it, then retry."
        );
    }

    #[test]
    fn a_base_whose_pull_request_is_merged_says_to_change_the_base() {
        let f = fixture();
        let mut parent = store::Branch::new(&f.project.id, "feat-a", "origin/main")
            .with_project_repo(&f.repo.id)
            .with_pr(12);
        parent.pr_state = Some("MERGED".to_string());
        f.store.create_branch(&parent).unwrap();
        let child = f.branch("feat-b", "feat-a");

        let message = base_not_on_origin(&f.store, &child, "acme/widgets");
        assert!(
            message.ends_with(
                "That is pull request #12 of 'feat-a' in this project, which is merged and \
                 whose branch is gone from origin. Change the base of 'feat-b', then retry."
            ),
            "{message}"
        );
        assert!(!message.contains("Push"), "{message}");
    }

    #[test]
    fn a_base_the_project_does_not_have_offers_both_remedies() {
        let f = fixture();
        let lone = f.branch("feat-b", "origin/elsewhere");

        assert_eq!(
            base_not_on_origin(&f.store, &lone, "acme/widgets"),
            "'feat-b' is based on 'elsewhere', which is not on origin (acme/widgets), so its \
             worktree has nothing to start from. Push 'elsewhere', or change the base of \
             'feat-b', then retry."
        );
    }

    /// A branch of the same name in another repository is not the base.
    #[test]
    fn a_namesake_in_another_repository_is_not_the_parent() {
        let f = fixture();
        let other = store::ProjectRepo::new(&f.project.id, "acme/gadgets", None);
        f.store.create_project_repo(&other, "feat-a").unwrap();
        let namesake =
            store::Branch::new(&f.project.id, "feat-a", "origin/main").with_project_repo(&other.id);
        f.store.create_branch(&namesake).unwrap();
        let child = f.branch("feat-b", "origin/feat-a");

        let message = base_not_on_origin(&f.store, &child, "acme/widgets");
        assert!(
            message.contains("Push 'feat-a', or change the base"),
            "{message}"
        );
    }
}
