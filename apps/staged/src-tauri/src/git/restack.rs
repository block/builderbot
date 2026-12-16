//! Restack: rebase a branch so that the commits it carries of its parent
//! stay behind. And the guard that keeps a squash from folding them in.
//!
//! A branch that is stacked on another is rebased onto its parent like any
//! branch onto its base. That is right while the parent only gains commits.
//! It is wrong in the two cases the stack flags name
//! ([`super::StackGitState`]):
//!
//! - The parent was amended or rebased and force-pushed. The branch still
//!   has the commits the parent dropped, and `git rebase origin/<parent>`
//!   replays them on top of their own rewrite.
//! - The parent was squash-merged and the branch retargeted onto the
//!   parent's base. The branch still has the parent's commits, and `git
//!   rebase origin/<base>` replays them on top of their squash.
//!
//! A rebase drops a replayed commit whose patch its target already has, so
//! a squash-merged parent of one commit does no harm. Any other case stops
//! on a conflict in a commit that is not the branch's. A squash is worse:
//! its soft reset goes to the merge base, which is below the parent's
//! commits, so they land in the branch's one commit without a word.
//!
//! What fixes the rebase is `git rebase --onto <base> <old tip>`, where the
//! old tip is the parent's last commit on the branch.
//! [`find_old_tip_statements`] looks in the two places the flags look:
//!
//! - The fork point of the branch and its base, from the base's reflog
//!   (`git merge-base --fork-point`), when it is not the merge base. Asked
//!   only for a branch whose base is a stack parent.
//! - The head of a pull request of another project branch that was merged
//!   into this branch's base, when it is in the branch's history, has
//!   commits the base lacks, and the base already has the change those
//!   commits make (see below).
//!
//! When both are found, the one that brings more commits is the upper one
//! and is the old tip. A tie goes to the merged head. That is the rule of
//! `stack_flags::stack_git_state`, so the commits a restack leaves behind
//! are the ones the branch card counts. With neither, the rebase is the
//! plain one.
//!
//! # A merged head is only where to look
//!
//! Which heads are asked about comes from the store's rows
//! (`stack::git_flag_inputs`): the base each branch has and the state of
//! its pull request. Those say where a pull request was meant to go. They
//! do not say what reached the base. With `main` <- `p` <- `q` <- `c`, the
//! rows are the same whether `q` was merged into `p` before `p` was
//! squash-merged into `main`, or into the leftover `p` after it. In the
//! first order `main` has `q`'s change, and in the second it does not.
//!
//! So the rows only name candidates, and git decides. A restack leaves the
//! commits up to a merged head behind only when the base already has
//! their change: merging the head into the base changes nothing
//! ([`CHANGE_IS_ON_BASE`]). That holds for a parent that was squash-merged
//! or rebase-merged into the base, and for whatever was merged into that
//! parent before. It does not hold for a head whose commits the base
//! never got, in part or in whole, and it cannot be shown when the merge
//! conflicts or this git cannot make it. In all of those the commits are
//! kept and replayed with the branch's own. Keeping a commit the base has
//! shows up as a conflict or as a commit that comes out empty; leaving
//! behind one it lacks loses work.
//!
//! The squash guard and the card's flag (`stack_flags`) make the same
//! check, so the three agree about a branch.
//!
//! The replay starts after the old tip, and leaves out what the base
//! already has, as a rebase always does (see [`FIND_REPLAY_FROM`] for the
//! branch that merged its base in).
//!
//! The fork point is a guess of another kind, and is not held to that
//! check: a commit the parent dropped is by its nature not on the parent.
//! A commit that was once the tip of the parent on
//! origin and is no longer on it reads as one the parent dropped, and it
//! may be one that was moved to this branch on purpose. So a restack that
//! leaves commits behind first keeps the branch's head at a ref
//! ([`PRE_RESTACK_REF_PREFIX`], see [`keep_old_head_statement`]), and its
//! output lists the commits that stay behind and the command that puts the
//! branch back as it was ([`REPORT_OLD_TIP`]). A restack that cannot keep
//! the head does not rebase.
//!
//! Unlike the flags, this is shell: it runs as a pipeline step in the
//! checkout, local or in a workspace, after the step that fetched the base.
//! The fetch is what moves `origin/<parent>` and writes the reflog entry
//! the fork point is found from, so the old tip cannot be worked out when
//! the pipeline is built. The statements are POSIX `sh` on one line, like
//! the rest of the rebase command (see `rebase`), and read their own exit
//! statuses.

use super::rebase::{
    rebase_preserving_merge_edits_command, restack_preserving_merge_edits_command,
    shell_single_quote,
};
use super::stack_flags::{is_commit_id, StackFlagsQuery, MAX_MERGED_PARENTS};

/// How the squash guard's refusal starts. The pipeline step's output is all
/// the user is shown of it.
pub const RESTACK_FIRST: &str = "Restack first";

/// Where a restack that leaves commits behind keeps the branch as it was:
/// this, then the branch's name. The ref is in the clone the restack ran
/// in, is written over by the branch's next restack, and is not pushed.
pub const PRE_RESTACK_REF_PREFIX: &str = "refs/staged/pre-restack/";

/// Where the head is kept, by commit id, when the ref named after the
/// branch cannot be written. Git refuses `<prefix>a` while `<prefix>a/b`
/// exists and the other way round, and the refs of deleted branches stay.
pub const PRE_RESTACK_REF_BY_COMMIT_PREFIX: &str = "refs/staged/pre-restack-at/";

/// The merged heads the statements ask about: commit ids only, in pull
/// request order. The loop keeps the first of several heads that bring the
/// same number of commits, so this is the lowest pull request number, as
/// `stack_flags::stack_git_state` picks.
fn merged_heads(query: StackFlagsQuery<'_>) -> Vec<&str> {
    let mut heads: Vec<(u64, &str)> = query
        .merged_parents
        .iter()
        .filter(|parent| is_commit_id(&parent.head_sha))
        .take(MAX_MERGED_PARENTS)
        .map(|parent| (parent.pr_number, parent.head_sha.as_str()))
        .collect();
    heads.sort();
    heads.into_iter().map(|(_, sha)| sha).collect()
}

/// The test that the base (`$onto`) already has the change the commits up
/// to `$merged_head` make: merging the head into the base gives the base's
/// own tree, which is in `$onto_tree`.
///
/// `git merge-tree --write-tree` makes the merge in the object database
/// and touches neither the index nor the work tree. A clean merge prints
/// the tree alone. A merge with conflicts prints the tree and then the
/// conflicted paths, and exits 1; a git older than 2.38 has no
/// `--write-tree`. Neither output equals a tree id, so both read as "not
/// shown", like a base that has no tree to compare with.
///
/// The same merge is the card's check
/// (`stack_flags::heads_whose_change_the_base_has`) and the batched state
/// script's.
const CHANGE_IS_ON_BASE: &str = concat!(
    "[ -n \"$onto_tree\" ] && ",
    "[ \"$(git merge-tree --write-tree --no-messages \"$onto\" \"$merged_head\" 2>/dev/null)\" = \"$onto_tree\" ]"
);

/// Complete `sh` commands that leave the parent's last commit on the branch
/// in `$old_tip`, or leave it empty, and the number of the parent's commits
/// the branch carries in `$carried`. They read `$onto`, the ref the branch
/// is compared with, and change nothing.
///
/// A merged head is the old tip only when `$onto` already has the change
/// of the commits up to it ([`CHANGE_IS_ON_BASE`]). The heads that are on
/// the branch with commits `$onto` lacks and fail that test are left in
/// `$kept_heads`, each after a space: their commits are the branch's to
/// keep.
///
/// Every read that can fail is given a fallback, so the statements never
/// fail the command they are part of. A head the clone does not have, a
/// base with no reflog and a base that does not resolve all read as "no old
/// tip". The heads are commit ids, which a shell does not expand.
fn find_old_tip_statements(query: StackFlagsQuery<'_>) -> Vec<String> {
    let mut statements = vec![
        "old_tip=''".to_string(),
        "carried=0".to_string(),
        "kept_heads=''".to_string(),
    ];
    let heads = merged_heads(query);
    if !heads.is_empty() {
        statements.push(
            "onto_tree=$(git rev-parse --verify --quiet \"$onto^{tree}\" 2>/dev/null) || onto_tree=''"
                .to_string(),
        );
        statements.push(format!(
            concat!(
                "for merged_head in {heads}; do ",
                "if git merge-base --is-ancestor \"$merged_head\" HEAD 2>/dev/null; then ",
                "n=$(git rev-list --count \"$onto..$merged_head\" 2>/dev/null) || n=0; ",
                "if [ \"$n\" -gt \"$carried\" ]; then ",
                "if {change_is_on_base}; then old_tip=$merged_head; carried=$n; ",
                "else kept_heads=\"$kept_heads $merged_head\"; fi; ",
                "fi; ",
                "fi; ",
                "done"
            ),
            heads = heads.join(" "),
            change_is_on_base = CHANGE_IS_ON_BASE,
        ));
    }
    if query.stacked {
        statements.push(
            "fork=$(git merge-base --fork-point \"$onto\" HEAD 2>/dev/null) || fork=''".to_string(),
        );
        // Strictly more than a merged head brings: a tie is the merged
        // head's.
        statements.push(
            concat!(
                "if [ -n \"$fork\" ] && [ \"$fork\" != \"$(git merge-base \"$onto\" HEAD 2>/dev/null)\" ]; then ",
                "n=$(git rev-list --count \"$onto..$fork\" 2>/dev/null) || n=0; ",
                "if [ \"$n\" -gt \"$carried\" ]; then old_tip=$fork; carried=$n; fi; ",
                "fi"
            )
            .to_string(),
        );
    }
    statements
}

/// Leaves in `$replay_from` the commit a restack replays from, or nothing
/// when there is no old tip. That is the old tip, but for one case.
///
/// A branch that merged its base in after the old tip has commits of the
/// base above it. `git rebase --onto <base> <old tip>` would replay them
/// too, onto a base that has them, and stop wherever the base has since
/// changed the same lines. The plain rebase never lists them, since they
/// are on the base. So for such a branch the replay starts from a commit
/// made for the purpose, with the old tip and the base as its parents:
/// what is after it is what the branch has that neither has. The commit is
/// never on a branch.
///
/// The branch is such a branch when a merge base of it and the base is not
/// in the old tip's history.
const FIND_REPLAY_FROM: &str = concat!(
    "replay_from=$old_tip; ",
    "if [ -n \"$old_tip\" ]; then ",
    "for common in $(git merge-base --all \"$onto\" HEAD 2>/dev/null); do ",
    "if ! git merge-base --is-ancestor \"$common\" \"$old_tip\" 2>/dev/null; then ",
    "replay_from=$(git commit-tree \"$old_tip^{tree}\" -p \"$old_tip\" -p \"$onto\" ",
    "-m 'Staged restack: what the restacked branch leaves behind' 2>&1) ",
    "|| fail \"cannot record the commits the restack leaves behind: $replay_from\"; ",
    "break; ",
    "fi; ",
    "done; ",
    "fi"
);

/// Keeps the branch as it is before a restack that leaves commits behind:
/// its head is written to [`PRE_RESTACK_REF_PREFIX`]`<branch>`, and the ref
/// is left in `$recover_ref` with the head in `$old_head`. A detached HEAD
/// goes by `HEAD`, which is no branch's name.
///
/// When that ref cannot be written, the head is kept under
/// [`PRE_RESTACK_REF_BY_COMMIT_PREFIX`] by its commit id, which no other
/// ref can be in the way of. When that fails too, the command fails with
/// the branch untouched: the commits a restack leaves behind are on no
/// branch, and without the ref only the reflog has them.
fn keep_old_head_statement() -> String {
    format!(
        concat!(
            "if [ -n \"$old_tip\" ]; then ",
            "old_head=$(git rev-parse --verify --quiet 'HEAD^{{commit}}') || fail \"cannot resolve HEAD\"; ",
            "restack_branch=$(git symbolic-ref --quiet --short HEAD 2>/dev/null) || restack_branch=HEAD; ",
            "recover_ref=\"{by_branch}$restack_branch\"; ",
            "if ! git update-ref \"$recover_ref\" \"$old_head\" 2>/dev/null; then ",
            "recover_ref=\"{by_commit}$old_head\"; ",
            "kept=$(git update-ref \"$recover_ref\" \"$old_head\" 2>&1) ",
            "|| fail \"cannot keep this branch as it is at $recover_ref before the restack, so nothing was rebased: $kept\"; ",
            "fi; ",
            "fi"
        ),
        by_branch = PRE_RESTACK_REF_PREFIX,
        by_commit = PRE_RESTACK_REF_BY_COMMIT_PREFIX,
    )
}

/// What a restack prints before it rebases, when it found an old tip: how
/// many commits stay behind, which ones (newest first, 50 at most, then how
/// to list the rest), where the branch is kept as it was, and the
/// command that puts it back. The command names the commit and not the ref,
/// so it needs no quoting and still says the same thing after the branch's
/// next restack has written over the ref.
const REPORT_OLD_TIP: &str = concat!(
    "if [ -n \"$old_tip\" ]; then ",
    "printf 'Restack: %s commit(s) up to %s belong to the parent of this branch and stay behind. ",
    "The commits after it are replayed onto %s.\\n' ",
    "\"$carried\" \"$(git rev-parse --short \"$old_tip\")\" \"$onto\"; ",
    "printf 'The commits that stay behind:\\n'; ",
    "git log --format='  %h %s' --max-count=50 \"$onto..$old_tip\" 2>&1 || true; ",
    "if [ \"$carried\" -gt 50 ]; then ",
    "printf '  ... and %s more: git log %s..%s\\n' \"$((carried - 50))\" \"$onto\" \"$old_tip\"; ",
    "fi; ",
    "printf 'This branch as it was before the restack, with those commits, is kept at %s. ",
    "To put it back: git reset --hard %s\\n\\n' \"$recover_ref\" \"$old_head\"; ",
    "fi"
);

/// What a restack prints for each merged head it did not take for the old
/// tip because the base lacks some of the change up to it (`$kept_heads`):
/// the commits are replayed, so a conflict in one of them, or one that
/// comes out empty, has its reason on screen. A head under the old tip is
/// passed over: its commits stay behind with the old tip's, whose change
/// as a whole the base has.
const REPORT_KEPT_HEADS: &str = concat!(
    "for kept_head in $kept_heads; do ",
    "if [ -z \"$old_tip\" ] || ! git merge-base --is-ancestor \"$kept_head\" \"$old_tip\" 2>/dev/null; then ",
    "printf 'Restack: %s is the head of a merged pull request and is on this branch, ",
    "but %s does not have all of the changes up to it. ",
    "Its commits are kept and replayed with the rest of this branch.\\n' ",
    "\"$(git rev-parse --short \"$kept_head\" 2>/dev/null || printf '%s' \"$kept_head\")\" \"$onto\"; ",
    "fi; ",
    "done"
);

/// The statements a restack runs before it rebases, once `$onto` and HEAD
/// are known to resolve: find the old tip and where the replay starts, keep
/// the branch as it is when commits will be left behind, and say so.
fn restack_statements(query: StackFlagsQuery<'_>) -> Vec<String> {
    let mut statements = find_old_tip_statements(query);
    statements.push(FIND_REPLAY_FROM.to_string());
    statements.push(keep_old_head_statement());
    statements.push(REPORT_KEPT_HEADS.to_string());
    statements.push(REPORT_OLD_TIP.to_string());
    statements
}

/// The shell command that rebases the current branch onto `onto_ref` and
/// leaves behind the commits it carries of its parent.
///
/// For a `query` that asks nothing (a branch that is stacked on nothing, in
/// a project with no merged pull request head to look for) this is
/// [`rebase_preserving_merge_edits_command`], byte for byte. Otherwise it
/// is that command with the statements that find the old tip in front of
/// the rebase. With an old tip, the branch's head is first kept at a ref
/// (see [`PRE_RESTACK_REF_PREFIX`]), the commits after the old tip that
/// `onto_ref` lacks are replayed onto `onto_ref`, and the command lists the
/// commits that stay behind with the command that puts the branch back.
/// With none, it runs the same `git rebase` as the plain command, writes no
/// ref and prints what that prints.
pub fn restack_command(onto_ref: &str, query: StackFlagsQuery<'_>) -> String {
    if !query.asks_git() {
        return rebase_preserving_merge_edits_command(onto_ref);
    }
    restack_preserving_merge_edits_command(onto_ref, &restack_statements(query))
}

/// The shell command that refuses, with exit status 1 and a message that
/// starts with [`RESTACK_FIRST`], when the current branch carries commits
/// of its parent that `base_ref` does not have. A squash of such a branch
/// would fold them into its commit.
///
/// It judges against `base_ref` as the clone has it, so it is for after a
/// fetch of the base. Before one, a parent that was merged with a merge
/// commit reads as carried: the stale base lacks the parent's commits, and
/// the fetched one has them.
///
/// `None` for a `query` that asks nothing: such a branch gets no guard. The
/// command changes nothing and exits 0 whenever it finds no old tip, so the
/// refusal is its only failure.
pub fn carried_parent_guard_command(base_ref: &str, query: StackFlagsQuery<'_>) -> Option<String> {
    if !query.asks_git() {
        return None;
    }
    let mut statements = vec![format!("onto={}", shell_single_quote(base_ref))];
    statements.extend(find_old_tip_statements(query));
    statements.push(format!(
        concat!(
            "if [ -n \"$old_tip\" ]; then ",
            "printf '{restack_first}: %s commit(s) up to %s on this branch belong to its parent, ",
            "and a squash would fold them into the one commit it makes. ",
            "Rebase this branch, which leaves them behind, then squash.\\n' ",
            "\"$carried\" \"$(git rev-parse --short \"$old_tip\" 2>/dev/null || printf '%s' \"$old_tip\")\"; ",
            "exit 1; ",
            "fi"
        ),
        restack_first = RESTACK_FIRST
    ));
    statements.push("printf 'No commits of a parent on this branch.\\n'".to_string());
    Some(statements.join("; "))
}

/// Where an agent finds the old tip by hand, as the statements find it.
/// `None` for a `query` that asks nothing.
fn old_tip_places(onto_ref: &str, query: StackFlagsQuery<'_>) -> Option<String> {
    let mut places = Vec::new();
    if query.stacked {
        places.push(format!(
            "the commit `git merge-base --fork-point {onto_ref} HEAD` prints, when it is not the one `git merge-base {onto_ref} HEAD` prints"
        ));
    }
    let heads = merged_heads(query);
    if !heads.is_empty() {
        let heads = heads
            .iter()
            .map(|sha| format!("`{sha}`"))
            .collect::<Vec<_>>()
            .join(", ");
        places.push(format!(
            "a merged pull request head among {heads} that is an ancestor of HEAD, has commits `{onto_ref}` lacks (`git rev-list --count {onto_ref}..<head>` is above 0), and whose changes `{onto_ref}` already has (`git merge-tree --write-tree --no-messages {onto_ref} <head>` prints exactly what `git rev-parse {onto_ref}^{{tree}}` prints, and nothing else)"
        ));
    }
    (!places.is_empty()).then(|| places.join("; or "))
}

/// A paragraph for an agent that has to do the rebase by hand (the fetch
/// failed, so the restack command never ran): how to find the old tip and
/// what to run with it. Empty for a `query` that asks nothing. It starts
/// with a space, to follow a sentence.
pub fn restack_by_hand_note(onto_ref: &str, query: StackFlagsQuery<'_>) -> String {
    let Some(places) = old_tip_places(onto_ref, query) else {
        return String::new();
    };
    format!(
        " This branch may carry commits that belong to the branch it was stacked on, because that branch was rewritten or squash-merged. A plain rebase would replay them. Before you rebase, look for the parent's last commit on this branch: {places}. With several candidates, take the one with the most commits `{onto_ref}` lacks. If there is one, first keep the branch as it is, since the commits up to that one will be on no branch afterwards: `git update-ref {PRE_RESTACK_REF_PREFIX}<this branch's name> HEAD`. Then replay only the commits after it: `git rebase --signoff --onto {onto_ref} <that commit>`. In your report, list the commits that were left behind (`git log --oneline {onto_ref}..<that commit>`) and say that `git reset --hard <the branch's head from before the rebase>` puts the branch back with them. If there is none, rebase as usual."
    )
}

/// A paragraph for an agent that has to do the squash by hand (the fetch
/// failed, and the guard runs only after a fetch that worked): how to make
/// the guard's check once the fetch works, and to stop when it finds
/// something.
/// Empty for a `query` that asks nothing. It starts with a space, to follow
/// a sentence.
pub fn squash_by_hand_note(base_ref: &str, query: StackFlagsQuery<'_>) -> String {
    let Some(places) = old_tip_places(base_ref, query) else {
        return String::new();
    };
    format!(
        " This branch may carry commits that belong to the branch it was stacked on, because that branch was rewritten or squash-merged. A squash would fold them into this branch's commit. Once the fetch works and before you reset, look for the parent's last commit on this branch: {places}. If there is one, do not squash: change nothing and report \"{RESTACK_FIRST}\" to the user, who has to rebase the branch before it can be squashed."
    )
}

#[cfg(test)]
mod tests;
