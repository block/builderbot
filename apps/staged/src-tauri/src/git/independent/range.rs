//! What a range of commits holds: the commits, and the paths they change.

use std::path::Path;

use super::super::cli::{self, GitError};
use super::super::refs::is_ancestor;

/// A commit of a range, as `git log --oneline` shows one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeCommit {
    pub sha: String,
    pub subject: String,
}

/// The commits of `base..head`, newest first as `git log` lists them: the
/// ones `git cherry-pick base..head` applies, in the opposite order. With a
/// `limit`, the newest that many.
///
/// `base` need not be an ancestor of `head`. For a branch rewritten since
/// `base`, the range is everything on `head`'s side of where the two part.
pub fn list_range_commits(
    repo: &Path,
    base: &str,
    head: &str,
    limit: Option<usize>,
) -> Result<Vec<RangeCommit>, GitError> {
    let range = format!("{base}..{head}");
    let max_count = limit.map(|limit| format!("--max-count={limit}"));
    let mut args = vec!["log", "--format=%H%x1f%s"];
    args.extend(max_count.as_deref());
    args.extend([range.as_str(), "--"]);
    let output = cli::run(repo, &args)?;
    Ok(output
        .lines()
        .filter_map(|line| line.split_once('\x1f'))
        .map(|(sha, subject)| RangeCommit {
            sha: sha.to_string(),
            subject: subject.to_string(),
        })
        .collect())
}

/// The paths that differ between `base` and `head`, sorted: the files the
/// commits of `base..head` touch between them, for a `head` that descends
/// from `base`.
///
/// A rename is listed as both of its paths. The old one goes away when the
/// commits are applied, which matters to whoever has changes at it.
pub fn list_range_changed_paths(
    repo: &Path,
    base: &str,
    head: &str,
) -> Result<Vec<String>, GitError> {
    let output = cli::run(
        repo,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            base,
            head,
            "--",
        ],
    )?;
    let mut paths: Vec<String> = output
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Where the commits of `base..head` are in `tip`'s history, when every one
/// of them is there already: the commit of that history which is the last
/// of them. `None` when at least one is not there.
///
/// They are there in one of two ways:
///
/// - **As themselves**: `head` is `tip` or an ancestor of it, which is what
///   a fast-forward leaves. The commit is `head`.
/// - **As copies**: every commit of the range has a commit in `tip`'s
///   history, since `base`, that makes the same change (`git cherry`,
///   which compares patch ids). That is what a cherry-pick of the range
///   leaves. The commit is the newest of those copies.
///
/// A copy whose conflicts were resolved by hand makes a different change
/// from its original and is not recognised, and neither is a merge or an
/// empty commit, which have no patch id: with one of those in the range
/// the answer is `None`, which errs towards applying the range again.
pub fn range_landed_at(
    repo: &Path,
    base: &str,
    head: &str,
    tip: &str,
) -> Result<Option<String>, GitError> {
    let range = format!("{base}..{head}");
    let count = cli::run(repo, &["rev-list", "--count", &range, "--"])?;
    let count: usize = count.trim().parse().unwrap_or(0);
    if count == 0 {
        return Ok(None);
    }
    if is_ancestor(repo, head, tip)? {
        return Ok(Some(head.to_string()));
    }
    // `git cherry <upstream> <head> <limit>` lists the commits of `head`
    // that are in neither `upstream` nor `limit`, oldest first, each
    // marked `-` when `upstream` has a commit making the same change and
    // `+` when it does not.
    let ours = cli::run(repo, &["cherry", tip, head, base])?;
    let ours: Vec<&str> = ours.lines().filter(|line| !line.is_empty()).collect();
    if ours.len() != count || ours.iter().any(|line| !line.starts_with("- ")) {
        return Ok(None);
    }
    // The other way round, the marked ones are the copies.
    let theirs = cli::run(repo, &["cherry", head, tip, base])?;
    let newest_copy = theirs
        .lines()
        .filter_map(|line| line.strip_prefix("- "))
        .next_back()
        .map(|sha| sha.trim().to_string());
    Ok(Some(newest_copy.unwrap_or_else(|| tip.to_string())))
}
