//! What [`resolve_stack`] needs to know about a project's branches, read
//! from the store and from git, for the branch list.
//!
//! Three things are not on the branch row:
//!
//! - **The repository.** The `github_repo` of the branch's repo row, or the
//!   project's primary repository for a branch that has no row, as
//!   `branches::resolve_branch_repo_slug` resolves it.
//! - **The name on origin.** Git's upstream config in the branch's worktree
//!   (`branches::origin_name_in_worktree`). It costs up to two `git config`
//!   reads, and the list is read on every branch change, so it is asked only
//!   of a branch that could be a parent with it. See [`needs_origin_name`].
//! - **The repository's default branch.** The one stored on the
//!   repository's badge (`repo_badges.default_branch`), which the background
//!   sync and the default-branch detection fill, once a local checkout of
//!   the repository confirms it. The stored value can be the `main` that
//!   detection falls back to, so on its own it says where to look and
//!   nothing more: see [`super::default_branch`]. Until one is stored and
//!   confirmed, a base that names no project branch is not reported as an
//!   outside parent.
//!
//! A project whose repositories each have one branch based on the stored
//! default branch, which is nearly every project, makes no git call here.

use std::collections::{HashMap, HashSet};

use super::default_branch::confirmed_default_branches;
use super::{bare, repo_key, resolve_stack, DefaultBranches, StackBranch, StackLink};
use crate::branches::origin_name_in_worktree;
use crate::store::{self, Store};

/// A branch of the project with the path of its worktree, if it has one.
pub(crate) type ListedBranch = (store::Branch, Option<String>);

/// Every branch of the project, oldest first as the store lists them, each
/// with its worktree's path.
pub(crate) fn listed_project_branches(
    store: &Store,
    project_id: &str,
) -> Result<Vec<ListedBranch>, String> {
    let branches = store
        .list_branches_for_project(project_id)
        .map_err(|e| e.to_string())?;
    let mut listed = Vec::with_capacity(branches.len());
    for branch in branches {
        let workdir = store
            .get_workdir_for_branch(&branch.id)
            .map_err(|e| e.to_string())?;
        listed.push((branch, workdir.map(|w| w.path)));
    }
    Ok(listed)
}

/// The default branch of every repository that has one stored. A stored
/// default branch is not yet a known one: [`project_stack_links`] takes
/// these and gives the resolver the ones a local checkout confirms.
///
/// A repository can have a badge per subpath. They describe one repository,
/// so any of them answers. The repository's own badge (no subpath) is taken
/// over a subpath's, since it is the one the background sync keeps.
///
/// A failed read is logged and answers "none known". That costs the
/// outside-parent label and nothing else, where an error would cost the
/// branch list.
pub(crate) fn stored_default_branches(store: &Store) -> DefaultBranches {
    let mut defaults = DefaultBranches::default();
    let badges = match store.list_repo_badges() {
        Ok(badges) => badges,
        Err(error) => {
            log::warn!(
                "Could not read the repositories' default branches for the stack links: {error}"
            );
            return defaults;
        }
    };
    for badge in badges {
        let Some(default_branch) = badge.default_branch.as_deref() else {
            continue;
        };
        if badge.subpath.is_empty() || !defaults.contains(&badge.github_repo) {
            defaults.insert(&badge.github_repo, default_branch);
        }
    }
    defaults
}

/// A project's stacks as the branch list shows them.
#[derive(Debug, Default)]
pub(crate) struct ProjectStack {
    /// The stack link of each of the project's branches, by branch id.
    pub links: HashMap<String, StackLink>,
    /// The branches that are their own base
    /// ([`StackBranch::is_own_base`]), by id. The links do not say it: such
    /// a branch is a root like any other, and so is a branch based on it.
    pub own_base: HashSet<String>,
}

/// The project's stacks. `branches` is every branch of the project, and
/// `stored_default_branches` is [`stored_default_branches`]: the resolver is
/// given the ones a local checkout confirms.
pub(crate) fn project_stack(
    store: &Store,
    project_id: &str,
    branches: &[ListedBranch],
    stored_default_branches: &DefaultBranches,
) -> Result<ProjectStack, String> {
    if branches.is_empty() {
        return Ok(ProjectStack::default());
    }
    let inputs = stack_branches(store, project_id, branches, None)?;
    let default_branches = confirmed_default_branches(&inputs, branches, stored_default_branches);
    Ok(ProjectStack {
        links: resolve_stack(&inputs, &default_branches),
        own_base: inputs
            .iter()
            .filter(|branch| branch.is_own_base())
            .map(|branch| branch.id.clone())
            .collect(),
    })
}

/// The stack link of each of a project's branches, by branch id: the links
/// of [`project_stack`].
pub(crate) fn project_stack_links(
    store: &Store,
    project_id: &str,
    branches: &[ListedBranch],
    stored_default_branches: &DefaultBranches,
) -> Result<HashMap<String, StackLink>, String> {
    project_stack(store, project_id, branches, stored_default_branches).map(|stack| stack.links)
}

/// Whether `branch_id` would be its own ancestor with `base` as its base:
/// `base` names the branch itself, or a branch stacked on it at any depth.
/// `branches` is every branch of the project, as stored.
///
/// The project is resolved as it would be with that base. The branch must
/// not be its own base, which the resolver reads as a trunk and not as a
/// loop, and must not come out on a loop. A branch has one parent, so any
/// loop it is on runs through its base.
pub(crate) fn base_would_loop(
    store: &Store,
    project_id: &str,
    branches: &[ListedBranch],
    branch_id: &str,
    base: &str,
) -> Result<bool, String> {
    let inputs = stack_branches(store, project_id, branches, Some((branch_id, base)))?;
    if inputs
        .iter()
        .any(|branch| branch.id == branch_id && branch.is_own_base())
    {
        return Ok(true);
    }
    let links = resolve_stack(&inputs, &DefaultBranches::default());
    Ok(links.get(branch_id).is_some_and(|link| link.cycle))
}

/// The branch `branch_id` would be stacked on with `base` as its base: its
/// index in `branches`, which is every branch of the project, and its name
/// on origin. `None` when that base names no branch of the project the
/// resolver takes for a parent, which is the case for a branch outside the
/// project and for the trunk.
///
/// The project is resolved as it would be with that base, like
/// [`base_would_loop`], so the answer is the parent the branch list shows
/// once the base is written.
pub(crate) fn parent_with_base(
    store: &Store,
    project_id: &str,
    branches: &[ListedBranch],
    branch_id: &str,
    base: &str,
) -> Result<Option<(usize, String)>, String> {
    let inputs = stack_branches(store, project_id, branches, Some((branch_id, base)))?;
    let links = resolve_stack(&inputs, &DefaultBranches::default());
    let Some(parent_id) = links
        .get(branch_id)
        .and_then(|link| link.parent_branch_id.as_deref())
    else {
        return Ok(None);
    };
    Ok(branches
        .iter()
        .position(|(branch, _)| branch.id == parent_id)
        .map(|index| (index, inputs[index].origin_name.clone())))
}

/// A branch that is not in the project yet, as the stack resolver would
/// read it once it is.
pub(crate) struct NewBranch<'a> {
    /// The `owner/repo` of the repository the branch is added to.
    pub github_repo: &'a str,
    pub branch_name: &'a str,
    /// The base it is added with, with or without `origin/`.
    pub base: &'a str,
}

/// The branch a new branch would be stacked on: its index in `branches`,
/// which is every branch of the project, and its name on origin. `None` when
/// the new branch's base names no branch of the project.
///
/// The project is resolved as it would be with the new branch in it, so the
/// answer is the parent the branch list shows once the branch is written.
/// The name on origin is the base the new branch has to be given for that:
/// it differs from the parent's local name for a de-duplicated checkout.
pub(crate) fn parent_of_new_branch(
    store: &Store,
    project_id: &str,
    branches: &[ListedBranch],
    new: &NewBranch<'_>,
) -> Result<Option<(usize, String)>, String> {
    // An id no stored branch has, and the newest of them, so it takes
    // nothing from the others' order.
    const NEW_ID: &str = "\0new-branch";
    let mut inputs = stack_branch_rows(store, project_id, branches, None)?;
    inputs.push(StackBranch {
        id: NEW_ID.to_string(),
        created_at: i64::MAX,
        base_branch: new.base.to_string(),
        github_repo: Some(new.github_repo.to_string()),
        origin_name: new.branch_name.to_string(),
        fork_headed: false,
    });
    read_origin_names(&mut inputs, branches);

    let links = resolve_stack(&inputs, &DefaultBranches::default());
    let Some(parent_id) = links
        .get(NEW_ID)
        .and_then(|link| link.parent_branch_id.as_deref())
    else {
        return Ok(None);
    };
    Ok(branches
        .iter()
        .position(|(branch, _)| branch.id == parent_id)
        .map(|index| (index, inputs[index].origin_name.clone())))
}

/// What [`resolve_stack`] reads of each branch in `branches`, in their
/// order. With `rebased`, the branch of that id is given that base in place
/// of its stored one.
///
/// A name on origin is read from git for the branch as it is stored, under
/// its stored base, whichever base it is resolved with here. Git's upstream
/// is read as "nothing" when it is the branch's base, and that is a fact
/// about the checkout as it stands.
fn stack_branches(
    store: &Store,
    project_id: &str,
    branches: &[ListedBranch],
    rebased: Option<(&str, &str)>,
) -> Result<Vec<StackBranch>, String> {
    let mut inputs = stack_branch_rows(store, project_id, branches, rebased)?;
    read_origin_names(&mut inputs, branches);
    Ok(inputs)
}

/// [`stack_branches`] from the store alone: each branch goes by its local
/// name until [`read_origin_names`] has asked git.
fn stack_branch_rows(
    store: &Store,
    project_id: &str,
    branches: &[ListedBranch],
    rebased: Option<(&str, &str)>,
) -> Result<Vec<StackBranch>, String> {
    let github_repos = branch_github_repos(store, project_id, branches)?;
    Ok(branches
        .iter()
        .zip(github_repos)
        .map(|((branch, _), github_repo)| StackBranch {
            id: branch.id.clone(),
            created_at: branch.created_at,
            base_branch: match rebased {
                Some((id, base)) if id == branch.id => base.to_string(),
                _ => branch.base_branch.clone(),
            },
            fork_headed: match (&branch.head_repo, &github_repo) {
                (Some(head), Some(repo)) => !head.eq_ignore_ascii_case(repo),
                _ => false,
            },
            github_repo,
            origin_name: branch.branch_name.clone(),
        })
        .collect())
}

/// Give each of `branches` that could be a parent under a name only git
/// knows its name on origin. `inputs` starts with one entry per branch, in
/// their order; entries after those are judged against and left as given.
fn read_origin_names(inputs: &mut [StackBranch], branches: &[ListedBranch]) {
    for (index, (branch, worktree)) in branches.iter().enumerate() {
        if needs_origin_name(inputs, index) {
            inputs[index].origin_name = origin_name_in_worktree(branch, worktree.as_deref());
        }
    }
}

/// The `owner/repo` each branch is in, in the order of `branches`.
pub(super) fn branch_github_repos(
    store: &Store,
    project_id: &str,
    branches: &[ListedBranch],
) -> Result<Vec<Option<String>>, String> {
    let repos: HashMap<String, String> = store
        .list_project_repos(project_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|repo| (repo.id, repo.github_repo))
        .collect();
    let on_row = |branch: &store::Branch| {
        branch
            .project_repo_id
            .as_ref()
            .and_then(|repo_id| repos.get(repo_id))
            .cloned()
    };

    // Read only for a branch with no repo row, which predates repo rows.
    let mut primary: Option<Option<String>> = None;
    let mut github_repos = Vec::with_capacity(branches.len());
    for (branch, _) in branches {
        let github_repo = match on_row(branch) {
            Some(github_repo) => Some(github_repo),
            None => match &primary {
                Some(primary) => primary.clone(),
                None => {
                    let read = store
                        .get_project(project_id)
                        .map_err(|e| e.to_string())?
                        .and_then(|project| project.primary_repo().map(str::to_string));
                    primary = Some(read.clone());
                    read
                }
            },
        };
        github_repos.push(github_repo);
    }
    Ok(github_repos)
}

/// Whether the branch at `index` could be another branch's parent under a
/// name on origin that only git knows.
///
/// A branch is a parent when its name on origin is another branch's base.
/// Git's answer is either the branch's local name or an upstream that is not
/// the branch's own base (`git::upstream_branch_name` reads a branch
/// tracking its base as tracking nothing). So when every other branch of the
/// repository has the same base as this one, the upstream cannot be their
/// base, and the local name stands in for it without a read. That covers
/// the usual case of several branches that all start from the default
/// branch.
///
/// The exception is a branch whose local name is that shared base. It is
/// read like any other candidate, so that an upstream elsewhere is seen.
fn needs_origin_name(branches: &[StackBranch], index: usize) -> bool {
    let branch = &branches[index];
    if branch.fork_headed {
        return false;
    }
    let Some(repo) = branch.github_repo.as_deref().map(repo_key) else {
        return false;
    };
    let base = bare(&branch.base_branch);
    branches.iter().enumerate().any(|(other_index, other)| {
        other_index != index
            && other.github_repo.as_deref().map(repo_key).as_deref() == Some(repo.as_str())
            && (bare(&other.base_branch) != base || bare(&other.base_branch) == branch.origin_name)
    })
}

#[cfg(test)]
mod tests;
