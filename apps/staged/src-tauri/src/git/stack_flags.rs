//! What git says about a stacked branch that its base name cannot: whether
//! the branch still sits on its parent, and whether it carries commits that
//! are no longer the parent's.
//!
//! Which branch is stacked on which is read off `base_branch`
//! (`crate::stack`). Git ancestry never sets a parent. It only flags a
//! branch, in [`StackGitState`], which a state build
//! ([`super::BranchGitState::stack`]) fills when it is told the branch's
//! place in its project ([`StackFlagsQuery`]):
//!
//! - `needs_restack`: the parent's tip on origin is not in the branch's
//!   history. This is the "+N" count of `base.commits_since_fork` for a
//!   branch whose base is a stack parent, and costs no git call.
//! - `parent_rewritten`: the branch forked from an earlier tip of the
//!   parent that the parent no longer contains (it was amended or rebased
//!   and force-pushed), so the branch carries commits the parent dropped.
//!   Found from the reflog of `origin/<parent>`, as `git merge-base
//!   --fork-point` finds it. A clone with no reflog for the parent has no
//!   answer, which reads as "not rewritten".
//! - `contains_merged_parent`: the head of a merged pull request of another
//!   project branch is in the branch's history and not in its base, and
//!   the base already has the change of the commits up to it. That is a
//!   parent that was squash-merged, or rebase-merged, after which the
//!   branch was retargeted onto the parent's base. Which heads to look for
//!   is the caller's to say (`stack::git_flag_inputs`), from the store's
//!   rows. Whether a head found on the branch is a parent's is git's:
//!   merging it into the base must change nothing
//!   ([`merged_heads_by_what_the_base_shows`]). A head whose commits the
//!   base lacks in part, such as a pull request that was merged into a
//!   branch after that branch had itself been squash-merged, is not
//!   flagged. That is the test a restack makes before it leaves commits
//!   behind (`restack`), so the flag says what the restack would do.
//!
//! With either of the last two set, the branch's diff, commit list and
//! review range include the parent's commits; [`ParentCommits`] says which.
//!
//! That merge can also show nothing: it conflicts, or git cannot make it.
//! The base may then have the change of the head's commits, or not. Such a
//! head is no flag, since a restack leaves nothing of it behind, and it is
//! not a clean branch either: a squash would fold commits that may be the
//! parent's into the branch's one commit, and the squash guard refuses it
//! (`restack::REBASE_FIRST`). It is reported on its own, as
//! [`StackGitState::unshown_merged_parent`], when the branch carries
//! nothing a flag is set for. That is when the guard's refusal is about
//! it.
//!
//! Every read here but one answers with exit status 0. `git merge-base
//! --fork-point` and `--is-ancestor` say "no" with status 1, which the state
//! build's runners take for a failure the captured shell env might fix: the
//! foreground build would retry behind the capture and the bounded one would
//! decline. So the fork point is computed from the reflog with a plain
//! `merge-base`, and a merged head is looked up in the branch's own commits.
//! The one is `git merge-tree`, which says "this merge has conflicts" with
//! status 1 and has no other way to say it. The local runners know that
//! exit for an answer (`state::merge_tree_answer`).
//! The batched script runs in a workspace shell, reads its own exit
//! statuses, and uses the two flags directly.

use std::collections::HashSet;

use serde::Serialize;

use super::state::rev_count;

/// How many of the newest entries of the parent's reflog a fork point is
/// looked for in. They become arguments of one `merge-base`.
const REFLOG_ENTRIES: &str = "200";

/// A date before any reflog entry. `<ref>@{<date>}` then names the value the
/// ref had before its oldest entry, which the reflog listing leaves out: a
/// ref that a clone created has no entry for its first value.
const BEFORE_THE_REFLOG: &str = "1980-01-01";

/// How many of the branch's own commits are searched for a merged parent's
/// head. A branch further from its base than this is not flagged.
const OWN_COMMITS_SEARCHED: &str = "--max-count=5000";

/// The most merged heads one build asks about. A project holds few merged
/// branches of one repository; the cap bounds the batched script's loop.
pub const MAX_MERGED_PARENTS: usize = 32;

/// The stack flags of a branch, from git. All clear for a branch that is
/// stacked on nothing, and for a build that was not told the branch's place
/// in its project.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StackGitState {
    /// The branch is stacked and its parent's tip on origin is not in its
    /// history: the parent gained commits or was rewritten.
    pub needs_restack: bool,
    /// The branch forked from a tip of its parent that the parent no longer
    /// contains.
    pub parent_rewritten: bool,
    /// The branch carries the head of a merged pull request of another
    /// project branch. Its base does not have that commit, and does have
    /// the change of the commits up to it.
    pub contains_merged_parent: bool,
    /// The parent's commits the branch carries. Set when `parent_rewritten`
    /// or `contains_merged_parent` is.
    pub parent_commits: Option<ParentCommits>,
    /// Commits up to the head of a merged pull request of another project
    /// branch, which the branch has and its base's history lacks, when git
    /// could not show whether the base already has their change: merging
    /// the head into the base does not come out clean. They may be a
    /// parent's commits whose lines the base has since changed again, or
    /// commits the base never got.
    ///
    /// Set only while no flag is: a restack leaves none of these commits
    /// behind, the branch's rebase replays them, and its squash is refused
    /// until then. Left off the wire when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unshown_merged_parent: Option<ParentCommits>,
}

impl StackGitState {
    /// The branch's diff and commit list include commits that are a
    /// parent's.
    pub fn carries_parent_commits(&self) -> bool {
        self.parent_rewritten || self.contains_merged_parent
    }
}

/// Commits in a branch's range (`origin/<base>..HEAD`) that belong to a
/// parent: the ones reachable from `tip_sha` and not from the base. As
/// [`StackGitState::unshown_merged_parent`], commits that may belong to
/// one.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ParentCommits {
    /// The parent's last commit on the branch. Everything above it is the
    /// branch's own.
    pub tip_sha: String,
    pub count: u32,
    /// The pull request the commits were merged as, and the name of its
    /// branch in the project. `None` for a rewritten parent's old commits.
    pub merged_pr_number: Option<u64>,
    pub merged_branch_name: Option<String>,
}

/// The head of a merged pull request of a project branch: a commit that may
/// be on another branch of the same repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedParentHead {
    pub pr_number: u64,
    pub branch_name: String,
    pub head_sha: String,
}

/// What a state build is told about the branch's place in its project. The
/// default asks nothing: no flag is set and git is not asked.
#[derive(Debug, Clone, Copy, Default)]
pub struct StackFlagsQuery<'a> {
    /// The branch's base is a stack parent, in the project or outside it,
    /// and not the repository's default branch.
    pub stacked: bool,
    /// Heads of pull requests that the store's rows say were merged into
    /// the branch's base, which could be on the branch. They are where to
    /// look and no more: one that is on the branch, with commits the base
    /// lacks, is read as a parent's only when git shows that the base has
    /// the change of those commits.
    pub merged_parents: &'a [MergedParentHead],
}

impl StackFlagsQuery<'_> {
    /// Whether the build has anything to read from git for the flags.
    pub fn asks_git(&self) -> bool {
        self.stacked || !self.merged_parents.is_empty()
    }

    /// The merged heads as the batched script takes them: commit ids only,
    /// separated by spaces. The script expands the list unquoted, and a
    /// commit id has nothing a shell would expand.
    pub(super) fn merged_heads_arg(&self) -> String {
        self.merged_parents
            .iter()
            .map(|parent| parent.head_sha.as_str())
            .filter(|sha| is_commit_id(sha))
            .take(MAX_MERGED_PARENTS)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// [`StackFlagsQuery`] with its merged heads owned, for a caller that reads
/// them from the store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackFlagsInputs {
    pub stacked: bool,
    pub merged_parents: Vec<MergedParentHead>,
}

impl StackFlagsInputs {
    pub fn query(&self) -> StackFlagsQuery<'_> {
        StackFlagsQuery {
            stacked: self.stacked,
            merged_parents: &self.merged_parents,
        }
    }
}

/// What git found of a parent's commits on a branch, before it is matched
/// against the query. The per-command build reads it with
/// [`read_carried_tips`]; the batched build parses it from the script's
/// output with [`CarriedTips::parse_script_line`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct CarriedTips {
    /// The earlier tip of the base the branch forked from, when it is not
    /// the fork point with the base as it is now, and how many of its
    /// commits the base no longer has.
    pub rewritten: Option<(String, u32)>,
    /// Each merged head that is on the branch and whose change the base
    /// already has, as it was asked about, and how many of its commits the
    /// base does not have.
    pub merged: Vec<(String, u32)>,
    /// Each merged head that is on the branch, with commits the base does
    /// not have, of which git could not show whether the base has their
    /// change, and how many those commits are.
    pub unshown: Vec<(String, u32)>,
}

impl CarriedTips {
    /// Take one line of the batched script's output. Returns whether the
    /// line was one of the script's stack lines.
    pub(super) fn parse_script_line(&mut self, line: &str) -> bool {
        let tip_and_count = |value: &str| {
            let mut parts = value.split_whitespace();
            let tip = parts.next()?.to_string();
            let count = parts.next()?.parse::<u32>().ok()?;
            Some((tip, count))
        };
        if let Some(value) = line.strip_prefix("STACK_FORK=") {
            self.rewritten = tip_and_count(value);
            true
        } else if let Some(value) = line.strip_prefix("STACK_MERGED=") {
            self.merged.extend(tip_and_count(value));
            true
        } else if let Some(value) = line.strip_prefix("STACK_UNSHOWN=") {
            self.unshown.extend(tip_and_count(value));
            true
        } else {
            false
        }
    }
}

/// A full commit id, SHA-1 or SHA-256.
pub(super) fn is_commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Read what [`stack_git_state`] needs from git, for a branch whose head and
/// base both resolve. `base_merge_base` is `merge-base HEAD <base_ref>` as
/// the build found it.
///
/// Spawns: for a stacked branch, the parent's reflog; when it has entries,
/// one `rev-parse` for the tip before them and one `merge-base`; then one
/// `rev-list --count` when that names a rewritten parent. For merged heads,
/// one `rev-list` of the branch's own commits however many heads are asked
/// about, then one `rev-list --count` per head found there. When any of
/// those brings commits the base lacks, one `rev-parse` for the base's
/// tree and one `merge-tree` per such head.
pub(super) fn read_carried_tips<F>(
    run_git: &F,
    query: StackFlagsQuery<'_>,
    base_ref: &str,
    base_sha: &str,
    base_merge_base: Option<&str>,
) -> CarriedTips
where
    F: Fn(&[&str]) -> Result<String, String>,
{
    let rewritten = match base_merge_base {
        Some(merge_base) if query.stacked => {
            rewritten_parent_tip(run_git, base_ref, base_sha, merge_base)
        }
        _ => None,
    };
    let heads = merged_heads_on_branch(run_git, query.merged_parents, base_ref, base_sha);
    CarriedTips {
        rewritten,
        merged: heads.on_base,
        unshown: heads.unshown,
    }
}

/// The tip of `base_ref` that HEAD forked from, when the base has since
/// been rewritten away from it, with the number of its commits the base no
/// longer has.
///
/// This is `git merge-base --fork-point <base_ref> HEAD` computed by hand:
/// the best common ancestor of HEAD and every tip the base's reflog
/// records, kept only when it is one of those tips. The tips are the value
/// each entry set and the value the ref had before the oldest one. The
/// base's current tip is always among them, so the `merge-base` has an
/// answer whenever HEAD and the base share history. A base with no reflog
/// has no earlier tip and is not read further.
fn rewritten_parent_tip<F>(
    run_git: &F,
    base_ref: &str,
    base_sha: &str,
    merge_base: &str,
) -> Option<(String, u32)>
where
    F: Fn(&[&str]) -> Result<String, String>,
{
    let reflog = run_git(&[
        "reflog",
        "show",
        "--format=%H",
        "-n",
        REFLOG_ENTRIES,
        base_ref,
    ])
    .ok()?;
    let entries: Vec<&str> = reflog
        .lines()
        .map(str::trim)
        .filter(|entry| is_commit_id(entry))
        .collect();
    if entries.is_empty() {
        return None;
    }
    // Resolves for any ref that has a reflog entry. `--quiet` drops git's
    // warning that the log does not go back that far.
    let before_the_reflog = format!("{base_ref}@{{{BEFORE_THE_REFLOG}}}");
    let oldest = run_git(&["rev-parse", "--verify", "--quiet", &before_the_reflog]).ok();

    let mut tips = vec![base_sha];
    let mut seen = HashSet::from([base_sha]);
    let earlier = entries.into_iter().chain(oldest.as_deref().map(str::trim));
    for tip in earlier {
        if is_commit_id(tip) && seen.insert(tip) {
            tips.push(tip);
        }
    }
    if tips.len() == 1 {
        return None;
    }

    let mut args = vec!["merge-base", "--all", "HEAD"];
    args.extend(&tips);
    let output = run_git(&args).ok()?;
    let mut bases = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let fork_point = bases.next()?;
    // Several best common ancestors: git reports no fork point.
    if bases.next().is_some() || fork_point == merge_base || !seen.contains(fork_point) {
        return None;
    }
    let count = rev_count(run_git, &format!("{base_ref}..{fork_point}"));
    (count > 0).then(|| (fork_point.to_string(), count))
}

/// The merged heads on a branch with commits its base does not have, by
/// what merging each into the base shows. A head whose merge is clean and
/// changes the base is in neither list: the base lacks its change, and its
/// commits are the branch's own.
#[derive(Debug, Default, PartialEq, Eq)]
struct MergedHeadsOnBranch {
    /// The base already has the change of the commits up to the head.
    on_base: Vec<(String, u32)>,
    /// Nothing was shown either way.
    unshown: Vec<(String, u32)>,
}

/// The merged heads that are among the branch's own commits
/// (`<base_ref>..HEAD`), each with the number of commits it brings that
/// the base does not have, by what git shows of their change
/// ([`merged_heads_by_what_the_base_shows`]).
///
/// A head in that range is an ancestor of HEAD and not of the base. A head
/// the clone does not have is never named to git.
fn merged_heads_on_branch<F>(
    run_git: &F,
    parents: &[MergedParentHead],
    base_ref: &str,
    base_sha: &str,
) -> MergedHeadsOnBranch
where
    F: Fn(&[&str]) -> Result<String, String>,
{
    let candidates: Vec<&str> = parents
        .iter()
        .map(|parent| parent.head_sha.as_str())
        .filter(|sha| is_commit_id(sha))
        .take(MAX_MERGED_PARENTS)
        .collect();
    if candidates.is_empty() {
        return MergedHeadsOnBranch::default();
    }
    let range = format!("{base_ref}..HEAD");
    let Ok(own) = run_git(&["rev-list", OWN_COMMITS_SEARCHED, range.as_str()]) else {
        return MergedHeadsOnBranch::default();
    };
    let own: HashSet<&str> = own.lines().map(str::trim).collect();
    let on_branch: Vec<(String, u32)> = candidates
        .into_iter()
        .filter(|sha| own.contains(sha.to_ascii_lowercase().as_str()))
        .map(|sha| {
            let count = rev_count(run_git, &format!("{base_ref}..{sha}"));
            (sha.to_string(), count)
        })
        .filter(|(_, count)| *count > 0)
        .collect();
    merged_heads_by_what_the_base_shows(run_git, on_branch, base_sha)
}

/// The merged heads on the branch, sorted by what merging each into the
/// base shows of the change its commits make. There are three answers:
///
/// - The merge is clean and gives the base's own tree: the base already
///   has the change (`on_base`).
/// - The merge is clean and gives another tree: the base lacks some of the
///   change. The head is dropped. Its commits are the branch's own.
/// - Anything else shows nothing either way (`unshown`): the merge
///   conflicts, git cannot make it, or the base has no tree to compare
///   with.
///
/// Where a pull request's commits ended up is not in the store's rows. A
/// head they name can be on the branch with commits the base never got:
/// with `main` <- `p` <- `q` <- `c`, `q`'s head when `q` was merged into
/// the leftover `p` after `p` had been squash-merged into `main`. Flagged,
/// those commits would be counted as a parent's, and the restack the card
/// then offers would leave them on no branch. So a head is a parent's only
/// when git shows that the base has what its commits change.
///
/// A head that shows nothing is not a parent's by that rule, and is not
/// the branch's own by it either. A squash-merged parent ends there as
/// soon as the base touches its lines again, and a line added right after
/// one of the parent's is enough. So it is kept apart, for the card to say
/// and the squash guard to refuse.
///
/// `git merge-tree --write-tree` makes the merge in the object database. A
/// clean merge prints the tree alone. A merge with conflicts prints the
/// tree and then the conflicted paths, and exits 1; a git older than 2.38
/// has no `--write-tree` and fails. A runner hands a conflict over as an
/// error or, through `state::merge_tree_answer`, as that longer output.
/// Either way an answer that is not one line is no clean merge. This is
/// the test of `restack::CLASSIFY_MERGED_HEAD` and of the batched script.
fn merged_heads_by_what_the_base_shows<F>(
    run_git: &F,
    heads: Vec<(String, u32)>,
    base_sha: &str,
) -> MergedHeadsOnBranch
where
    F: Fn(&[&str]) -> Result<String, String>,
{
    let mut sorted = MergedHeadsOnBranch::default();
    if heads.is_empty() {
        return sorted;
    }
    let base_tree_rev = format!("{base_sha}^{{tree}}");
    let Some(base_tree) = run_git(&["rev-parse", "--verify", "--quiet", &base_tree_rev])
        .ok()
        .map(|tree| tree.trim().to_string())
        .filter(|tree| !tree.is_empty())
    else {
        sorted.unshown = heads;
        return sorted;
    };
    for (head, count) in heads {
        let merged = run_git(&[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            base_sha,
            &head,
        ]);
        let clean_tree = merged
            .as_deref()
            .ok()
            .map(str::trim)
            .filter(|tree| !tree.is_empty() && !tree.contains(char::is_whitespace));
        match clean_tree {
            Some(tree) if tree == base_tree => sorted.on_base.push((head, count)),
            Some(_) => {}
            None => sorted.unshown.push((head, count)),
        }
    }
    sorted
}

/// The flags, from what git found. `base_moved` is whether the base has
/// commits the branch does not (`base.commits_since_fork > 0`).
///
/// When the branch carries both a rewritten parent's old commits and a
/// merged parent's, `parent_commits` is the larger set, which contains the
/// other: both tips are on the branch, above its fork from the base. A tie
/// goes to the merged parent, which has a pull request to name. Of several
/// merged parents the one that brings the most commits is the topmost.
///
/// A head that showed nothing is reported only when the branch carries
/// neither: the one that brings the most commits, then the lowest pull
/// request number. That is when the squash guard's refusal is about it,
/// and the head the guard names (`restack::find_old_tip_statements`).
pub(super) fn stack_git_state(
    query: StackFlagsQuery<'_>,
    base_moved: bool,
    carried: CarriedTips,
) -> StackGitState {
    let rewritten = carried.rewritten.filter(|(_, count)| *count > 0);
    // The most commits; then the lowest pull request number, so the answer
    // does not depend on the order the heads were given in.
    let topmost = |heads: &[(String, u32)]| {
        heads
            .iter()
            .filter(|(_, count)| *count > 0)
            .filter_map(|(sha, count)| {
                query
                    .merged_parents
                    .iter()
                    .find(|parent| parent.head_sha.eq_ignore_ascii_case(sha))
                    .map(|parent| (parent, *count))
            })
            .max_by_key(|(parent, count)| (*count, std::cmp::Reverse(parent.pr_number)))
    };
    let commits_of = |(parent, count): (&MergedParentHead, u32)| ParentCommits {
        tip_sha: parent.head_sha.to_ascii_lowercase(),
        count,
        merged_pr_number: Some(parent.pr_number),
        merged_branch_name: Some(parent.branch_name.clone()),
    };
    let merged = topmost(&carried.merged);
    let merged_commits = merged.map(commits_of);
    let unshown_merged_parent = if rewritten.is_none() && merged.is_none() {
        topmost(&carried.unshown).map(commits_of)
    } else {
        None
    };
    let rewritten_commits = rewritten.as_ref().map(|(tip, count)| ParentCommits {
        tip_sha: tip.clone(),
        count: *count,
        merged_pr_number: None,
        merged_branch_name: None,
    });
    let parent_commits = match (rewritten_commits, merged_commits) {
        (Some(rewritten), Some(merged)) if rewritten.count > merged.count => Some(rewritten),
        (rewritten, merged) => merged.or(rewritten),
    };

    StackGitState {
        needs_restack: query.stacked && base_moved,
        parent_rewritten: rewritten.is_some(),
        contains_merged_parent: merged.is_some(),
        parent_commits,
        unshown_merged_parent,
    }
}

#[cfg(test)]
mod tests;
