//! What a range of commits holds: the commits, and the paths they change.

use std::path::Path;

use super::super::cli::{self, GitError};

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
