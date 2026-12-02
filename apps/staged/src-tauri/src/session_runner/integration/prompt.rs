//! The prompt of the turn that lands an independent commit session.

use std::path::Path;

use crate::git::RangeCommit;

/// The integration prompt's first sentence, the same for every session.
///
/// The app keeps prompts Staged sends on its own out of a session's
/// subtitle by matching their text, and the rest of this one is built from
/// the session's worktrees and commits, so it is recognised by how it
/// starts: this sentence is repeated in `stagedResumePrompts.ts`
/// (`STAGED_RESUME_PROMPT_PREFIXES`), and `stagedResumePrompts.test.ts`
/// reads this file to check the two agree. Keep the `…RESUME_PROMPT` name
/// for that test to find it.
pub(super) const INTEGRATION_RESUME_PROMPT: &str =
    "Your implementation is ready to land on the branch.";

/// How many commits, and how many paths, a list in the prompt names before
/// it says how many more there are.
const LISTED: usize = 50;

/// What the prompt is built from. Paths are absolute; SHAs are full.
pub(super) struct IntegrationPrompt<'a> {
    /// The branch's own worktree, where the commits are applied.
    pub(super) main_worktree: &'a Path,
    /// The directory in it that the session's working directory matches:
    /// the worktree plus the repository subpath. Checks are run from here.
    pub(super) checks_dir: &'a Path,
    /// The session's working directory, in its side worktree.
    pub(super) working_dir: &'a Path,
    pub(super) base: &'a str,
    /// `HEAD` of the side worktree.
    pub(super) side_head: &'a str,
    /// `HEAD` of the branch's worktree.
    pub(super) tip: &'a str,
    /// The commits of `base..side_head`, newest first.
    pub(super) commits: &'a [RangeCommit],
    /// The commits of `base..tip`, newest first, at most [`LISTED`] + 1 of
    /// them: one more than is shown says there are more.
    pub(super) landed: &'a [RangeCommit],
    /// The paths with uncommitted changes in the branch's worktree.
    pub(super) uncommitted: &'a [String],
    /// The paths with uncommitted changes in the side worktree.
    pub(super) leftovers: &'a [String],
    /// A message the user queued while the session waited.
    pub(super) follow_up: Option<&'a str>,
}

impl IntegrationPrompt<'_> {
    /// How many landed commits to ask git for.
    pub(super) const LANDED_LIMIT: usize = LISTED + 1;

    pub(super) fn build(&self) -> String {
        let main = self.main_worktree.display();
        let base = self.base;
        let side_head = self.side_head;
        let tip = self.tip;
        let count = match self.commits.len() {
            1 => "1 commit".to_string(),
            n => format!("{n} commits"),
        };

        let mut prompt = String::new();
        prompt.push_str(INTEGRATION_RESUME_PROMPT);
        prompt.push_str(
            " You have been working in a private worktree. The branch is checked out in a \
             different worktree",
        );
        prompt.push_str(if self.landed.is_empty() {
            ", and nothing has landed on it since your base."
        } else {
            ", and it has moved on while you worked."
        });
        prompt.push_str(" Your working directory has not changed.\n\n");

        prompt.push_str(&format!("Branch worktree (integrate here):  {main}\n"));
        prompt.push_str(&format!(
            "Your worktree (working directory):  {}\n",
            self.working_dir.display()
        ));
        prompt.push_str(&format!("Base you branched from:             {base}\n"));
        prompt.push_str(&format!(
            "Your commits:                       {base}..{side_head}   ({count})\n"
        ));
        prompt.push_str(&commit_lines(self.commits));
        prompt.push_str(&format!("Branch tip now:                     {tip}\n"));
        if self.landed.is_empty() {
            prompt.push_str("Landed on the branch since your base: nothing\n");
        } else {
            prompt.push_str("Landed on the branch since your base:\n");
            prompt.push_str(&commit_lines(self.landed));
            prompt.push_str(&format!(
                "    Full detail: git -C {main} log -p {base}..{tip}\n"
            ));
        }
        if self.uncommitted.is_empty() {
            prompt.push_str("Uncommitted changes already in the branch worktree: none\n");
        } else {
            prompt.push_str(
                "Uncommitted changes already in the branch worktree. They are not yours.\n\
                 Leave them exactly as they are:\n",
            );
            prompt.push_str(&path_lines(self.uncommitted));
        }

        prompt.push_str("\nDo this:\n");
        let mut step = 0;
        let mut next = || {
            step += 1;
            step
        };
        if !self.leftovers.is_empty() {
            prompt.push_str(&format!(
                "{}. Your worktree has uncommitted changes:\n{}   Commit what is meant to land, \
                 or discard it, in your worktree first. If that\n   moves your worktree's HEAD, \
                 use the new HEAD in place of {side_head} below.\n",
                next(),
                path_lines(self.leftovers)
            ));
        }
        prompt.push_str(&format!(
            "{}. Apply your commits to the branch, in the branch worktree:\n       \
             git -C {main} cherry-pick {base}..{side_head}\n   \
             Run every git command for the branch worktree as `git -C {main} ...`.\n   \
             Edit files there by absolute path.\n",
            next()
        ));
        prompt.push_str(&format!(
            "{}. If a pick stops on a conflict, resolve it in the branch worktree so that\n   \
             both your change and what landed are kept. Then `git -C {main} add` the\n   \
             files and run `git -C {main} cherry-pick --continue`. Do not use `--skip`,\n   \
             and do not drop someone else's change to make yours apply.\n",
            next()
        ));
        prompt.push_str(&format!(
            "{}. Read what landed and check it against your change even where git reported\n   \
             no conflict: things you call that were renamed or removed, changed\n   \
             signatures, work that is now duplicated. Fix what needs fixing in the\n   \
             branch worktree.\n",
            next()
        ));
        prompt.push_str(&format!(
            "{}. Re-run the checks you ran during implementation, from {}.\n   \
             Dependencies and build output are already there, and your own worktree no\n   \
             longer matches the branch.\n",
            next(),
            self.checks_dir.display()
        ));
        prompt.push_str(&format!(
            "{}. Commit any fixes in the branch worktree: amend the commit they belong to,\n   \
             or add a commit. Use the same conventions as before (conventional message,\n   \
             the user's git identity, `--signoff`).\n",
            next()
        ));

        prompt.push_str(&format!(
            "\nFinish with all of these true in the branch worktree:\n\
             - HEAD descends from {tip} and contains your work.\n\
             - Nothing is uncommitted apart from the changes listed above, and no new\n  \
             untracked file is left behind.\n\
             - No cherry-pick, rebase or merge is in progress.\n\n\
             The branch worktree and the repository's git directory are outside your\n\
             working directory. If a command there is blocked or refused, ask for the\n\
             permission it needs and run the same command again.\n\n\
             Do not push. Do not create, switch or delete branches. Do not move the branch\n\
             below {tip}. Do not stash, and do not run `git clean`. If you cannot finish, run\n\
             `git -C {main} cherry-pick --abort` and say what blocked you. Staged will put\n\
             the branch worktree back.\n"
        ));

        if let Some(follow_up) = self.follow_up.map(str::trim).filter(|m| !m.is_empty()) {
            prompt.push_str(
                "\nThe user sent this while you were waiting to land. Take it into account:\n\n",
            );
            prompt.push_str(follow_up);
            prompt.push('\n');
        }
        prompt
    }
}

/// `commits` as `git log --oneline` lists them, indented.
fn commit_lines(commits: &[RangeCommit]) -> String {
    let mut lines: String = commits
        .iter()
        .take(LISTED)
        .map(|commit| {
            let short = commit.sha.get(..12).unwrap_or(&commit.sha);
            format!("    {short} {}\n", commit.subject)
        })
        .collect();
    if commits.len() > LISTED {
        lines.push_str(&format!(
            "    … and more: only the newest {LISTED} are listed\n"
        ));
    }
    lines
}

fn path_lines(paths: &[String]) -> String {
    let mut lines: String = paths
        .iter()
        .take(LISTED)
        .map(|path| format!("    {path}\n"))
        .collect();
    if paths.len() > LISTED {
        lines.push_str(&format!("    … and {} more\n", paths.len() - LISTED));
    }
    lines
}
