//! Which of a project's branches are stacked on which, and the order the
//! project's branch list is shown in.
//!
//! A stacked branch is one whose base is another branch of the project
//! instead of the repository's default branch. Nothing stores that relation.
//! It is read off each branch's `base_branch` every time the branch list is
//! read:
//!
//! - `base(B)` is `B.base_branch` without `origin/`.
//! - `parent(B)` is the other branch of the project, in the same GitHub
//!   repository, whose name on origin is `base(B)`.
//! - A trunk is never a parent: a branch that is its own base, or the
//!   repository's default branch attached to the project as a branch.
//!   Branches based on one are roots, as they are when the project does not
//!   have it.
//! - With no such branch, `B` is a root when `base(B)` is the repository's
//!   default branch, and stacked on a branch the project does not have
//!   otherwise (`external_base`).
//!
//! Git ancestry is never consulted: every branch descends from the default
//! branch, and a stack's ancestry breaks exactly when its parent is rebased.
//!
//! [`resolve_stack`] is the rule, as a pure function. [`inputs`] reads what
//! it needs from the store and from git. The result is attached to the
//! branch list as [`crate::BranchWithWorkdir::stack`], so the desktop app,
//! the web app and `stagedctl` read one answer. [`describe`] reads the same
//! answer for what agents are told about a stack.

use std::collections::HashMap;

use serde::Serialize;

use crate::git::branch_name_without_origin;

mod default_branch;
pub(crate) mod describe;
pub(crate) mod git_flag_inputs;
pub(crate) mod inputs;
pub(crate) mod moved_on_origin;
#[cfg(test)]
mod tests;
pub(crate) mod unpushed;

/// A branch's place in its project's stacks. Derived on every read of the
/// branch list and never stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StackLink {
    /// The project branch this one is stacked on; `None` for a branch that
    /// is stacked on nothing in the project.
    pub parent_branch_id: Option<String>,
    /// The branch's base, without `origin/`, when it is neither a branch of
    /// the project nor the repository's default branch: the branch is
    /// stacked on a branch the project does not have. `None` while the
    /// repository's default branch is not known, so a base is never reported
    /// as an outside parent on a guess.
    pub external_base: Option<String>,
    /// How many project branches are under this one in its stack: 0 for a
    /// branch with no parent in the project.
    pub depth: u32,
    /// The branch's index in the order the project's branches are shown in.
    /// See [`resolve_stack`].
    pub position: u32,
    /// The branch's base led back to the branch itself, directly or through
    /// other branches. One of those edges was dropped so the order stays
    /// total; every branch on the loop carries the flag.
    pub cycle: bool,
}

/// What [`resolve_stack`] reads of one branch.
#[derive(Debug, Clone)]
pub(crate) struct StackBranch {
    pub id: String,
    pub created_at: i64,
    /// The stored base branch, with or without `origin/`.
    pub base_branch: String,
    /// The `owner/repo` of the repository the branch is in; `None` when it
    /// has none, which leaves the branch out of every stack.
    pub github_repo: Option<String>,
    /// The branch's name on origin. It differs from the local name for a
    /// pull request imported under a de-duplicated name (`feature-x-2`
    /// pushing to `feature-x`) and for a branch renamed after its first push.
    pub origin_name: String,
    /// The branch's head is in a fork. A pull request's base always names a
    /// branch of the base repository, so such a branch is never a parent: a
    /// branch of that name in the fork is not the base.
    pub fork_headed: bool,
}

impl StackBranch {
    /// The branch is its own base: its name on origin is the branch it is
    /// based on. That is a long-lived branch attached to the project as a
    /// branch, and nearly always the repository's default branch (`main`
    /// based on `origin/main`). A fork-headed branch never is: its base
    /// names a branch of the base repository, and its own name one of the
    /// fork.
    pub(crate) fn is_own_base(&self) -> bool {
        !self.fork_headed && self.origin_name == bare(&self.base_branch)
    }
}

/// Each repository's default branch, for the repositories where it is known.
/// Keyed by `owner/repo` without case, as GitHub compares them.
///
/// "Known" is for the caller to decide. The branch list passes only a
/// default branch that a local checkout confirms
/// ([`inputs::project_stack_links`]), since a name the resolver is given
/// here is what turns another base into an outside parent.
#[derive(Debug, Clone, Default)]
pub(crate) struct DefaultBranches(HashMap<String, String>);

impl DefaultBranches {
    /// Record `github_repo`'s default branch, with or without `origin/`. A
    /// blank name is ignored. A second name for one repository replaces the
    /// first.
    pub(crate) fn insert(&mut self, github_repo: &str, default_branch: &str) {
        let name = bare(default_branch);
        if !name.is_empty() {
            self.0.insert(repo_key(github_repo), name.to_string());
        }
    }

    pub(crate) fn contains(&self, github_repo: &str) -> bool {
        self.0.contains_key(&repo_key(github_repo))
    }

    pub(crate) fn get(&self, github_repo: &str) -> Option<&str> {
        self.0.get(&repo_key(github_repo)).map(String::as_str)
    }
}

/// The identity of a repository: its `owner/repo`, compared without case.
/// The subpath is not part of it. Two subpaths of one repository are one git
/// repository, and a branch under one can be stacked on a branch under the
/// other.
pub(crate) fn repo_key(github_repo: &str) -> String {
    github_repo.trim().to_ascii_lowercase()
}

/// A stored base branch or default branch as a bare name.
pub(crate) fn bare(branch: &str) -> &str {
    branch_name_without_origin(branch.trim())
}

/// The stack link of every branch in `branches`, which are the branches of
/// one project.
///
/// **Parent.** A branch's parent is the other branch in the same repository
/// whose name on origin is the branch's base and whose head is not in a
/// fork. Should several qualify, the oldest is taken. A branch can have any
/// number of children.
///
/// **Trunks.** Two kinds of branch are never a parent: one that is its own
/// base ([`StackBranch::is_own_base`]), and one whose name on origin is the
/// repository's default branch, where `default_branches` knows it. A branch
/// based on either is a root, with no outside base: its base is in the
/// project, and it is not a branch to be stacked on.
///
/// **Cycles.** Two branches based on each other, or a longer loop, lose the
/// parent edge of their oldest member, which becomes a root. All of them
/// are flagged `cycle`. A branch that is its own base is not on a loop: it
/// has no parent to lead back to it.
///
/// **Order.** The branches form a forest. A tree is a branch with no parent
/// in the project and everything stacked on it; a branch in no stack is a
/// tree of one.
///
/// 1. Trees run newest first, by their newest member. Without stacks that is
///    the branches newest first.
/// 2. Inside a tree a parent comes before its children and each child's
///    subtree is contiguous, so a stack is one block.
/// 3. Children of one parent run oldest first.
///
/// Every comparison is on `(created_at, id)`, so the order is total and does
/// not depend on the order of `branches`.
pub(crate) fn resolve_stack(
    branches: &[StackBranch],
    default_branches: &DefaultBranches,
) -> HashMap<String, StackLink> {
    let age = |index: usize| (branches[index].created_at, branches[index].id.as_str());

    // Who can be a parent, by repository and name on origin.
    let mut by_origin_name: HashMap<(String, &str), Vec<usize>> = HashMap::new();
    for (index, branch) in branches.iter().enumerate() {
        if branch.fork_headed {
            continue;
        }
        if let Some(repo) = &branch.github_repo {
            by_origin_name
                .entry((repo_key(repo), branch.origin_name.as_str()))
                .or_default()
                .push(index);
        }
    }

    // A trunk is in `by_origin_name`, so a base that names it is a base the
    // project has, and is passed over when a parent is picked.
    let is_trunk = |index: usize| {
        let branch = &branches[index];
        branch.is_own_base()
            || branch
                .github_repo
                .as_deref()
                .and_then(|repo| default_branches.get(repo))
                .is_some_and(|default_branch| default_branch == branch.origin_name)
    };

    let mut parent: Vec<Option<usize>> = vec![None; branches.len()];
    let mut cycle = vec![false; branches.len()];
    // The base names a branch of the project, whether or not that edge was
    // kept. Such a base is never an outside parent.
    let mut base_in_project = vec![false; branches.len()];
    for (index, branch) in branches.iter().enumerate() {
        let Some(repo) = &branch.github_repo else {
            continue;
        };
        let Some(candidates) = by_origin_name.get(&(repo_key(repo), bare(&branch.base_branch)))
        else {
            continue;
        };
        base_in_project[index] = true;
        parent[index] = candidates
            .iter()
            .copied()
            .filter(|&candidate| candidate != index && !is_trunk(candidate))
            .min_by_key(|&candidate| age(candidate));
    }

    break_cycles(&mut parent, &mut cycle, age);

    let mut children: Vec<Vec<usize>> = vec![Vec::new(); branches.len()];
    let mut roots = Vec::new();
    for index in 0..branches.len() {
        match parent[index] {
            Some(parent) => children[parent].push(index),
            None => roots.push(index),
        }
    }
    for siblings in &mut children {
        siblings.sort_by_key(|&index| age(index));
    }

    // Each tree parent first, and the newest member it holds.
    let mut trees: Vec<(Vec<(usize, u32)>, usize)> = roots
        .into_iter()
        .map(|root| {
            let mut members = Vec::new();
            let mut pending = vec![(root, 0u32)];
            while let Some((index, depth)) = pending.pop() {
                members.push((index, depth));
                // Reversed, so the oldest child is taken off the stack first.
                pending.extend(
                    children[index]
                        .iter()
                        .rev()
                        .map(|&child| (child, depth + 1)),
                );
            }
            let newest = members
                .iter()
                .map(|&(index, _)| index)
                .max_by_key(|&index| age(index))
                .unwrap_or(root);
            (members, newest)
        })
        .collect();
    trees.sort_by(|(_, a), (_, b)| age(*b).cmp(&age(*a)));

    let mut links = HashMap::with_capacity(branches.len());
    let ordered = trees.iter().flat_map(|(members, _)| members);
    for (position, &(index, depth)) in ordered.enumerate() {
        let branch = &branches[index];
        let external_base = if base_in_project[index] {
            None
        } else {
            external_base(branch, default_branches)
        };
        links.insert(
            branch.id.clone(),
            StackLink {
                parent_branch_id: parent[index].map(|parent| branches[parent].id.clone()),
                external_base,
                depth,
                position: position as u32,
                cycle: cycle[index],
            },
        );
    }
    links
}

/// Drop one parent edge from every loop of parent pointers, and flag the
/// loop's members.
///
/// Each branch has at most one parent, so a walk up from any branch either
/// ends at a root or runs into a branch it has already passed. In the second
/// case the branches from that one onwards are a loop. The edge dropped is
/// the oldest member's, by `age`.
fn break_cycles<'a>(
    parent: &mut [Option<usize>],
    cycle: &mut [bool],
    age: impl Fn(usize) -> (i64, &'a str),
) {
    /// Not walked yet, on the walk in progress, or walked and settled.
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        New,
        OnPath,
        Done,
    }

    let mut marks = vec![Mark::New; parent.len()];
    for start in 0..parent.len() {
        let mut path = Vec::new();
        let mut at = Some(start);
        while let Some(index) = at {
            match marks[index] {
                Mark::Done => break,
                Mark::OnPath => {
                    let from = path.iter().position(|&passed| passed == index).unwrap_or(0);
                    let members = &path[from..];
                    for &member in members {
                        cycle[member] = true;
                    }
                    if let Some(&oldest) = members.iter().min_by_key(|&&member| age(member)) {
                        parent[oldest] = None;
                    }
                    break;
                }
                Mark::New => {
                    marks[index] = Mark::OnPath;
                    path.push(index);
                    at = parent[index];
                }
            }
        }
        for index in path {
            marks[index] = Mark::Done;
        }
    }
}

/// The base of a branch that has no parent in the project, when that base is
/// known not to be the repository's default branch.
fn external_base(branch: &StackBranch, default_branches: &DefaultBranches) -> Option<String> {
    let base = bare(&branch.base_branch);
    let default_branch = default_branches.get(branch.github_repo.as_deref()?)?;
    (!base.is_empty() && base != default_branch).then(|| base.to_string())
}
