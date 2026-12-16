//! The stack flags against scratch repositories: a bare origin, a clone the
//! parent branch is written and pushed from, and the clone the stacked
//! branch is checked out in, which only ever fetches.

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use super::super::cli::{self, run_bounded_while_capturing};
use super::super::state::{
    compute_branch_git_state_batched_with, compute_branch_git_state_settled,
    compute_branch_git_state_with, local_git_bounded_with, BatchedGitStateQuery, BranchGitState,
    BranchGitStateQuery, FetchMode, WorktreeStatusScope,
};
use super::*;
use crate::test_utils::run_git_in;
use crate::test_utils::stack_repos::{clone_of, commit, Stack};

fn stacked() -> StackFlagsInputs {
    StackFlagsInputs {
        stacked: true,
        merged_parents: Vec::new(),
    }
}

fn query<'a>(base_branch: &'a str, inputs: &'a StackFlagsInputs) -> BranchGitStateQuery<'a> {
    BranchGitStateQuery {
        branch_name: "child",
        remote_branch: "child",
        base_branch,
        fetch_mode: FetchMode::Never,
        worktree_scope: WorktreeStatusScope::Full,
        stack: inputs.query(),
    }
}

/// The per-command build's state of `child` in `repo`, with every git
/// invocation it made.
fn state_and_calls(
    repo: &Path,
    base_branch: &str,
    inputs: &StackFlagsInputs,
) -> (BranchGitState, Vec<String>) {
    let calls = Mutex::new(Vec::new());
    let (state, ()) = compute_branch_git_state_with(
        &format!("stack-flags:{}:{base_branch}", repo.display()),
        |args| {
            calls.lock().unwrap().push(args.join(" "));
            cli::run(repo, args).map_err(|e| e.to_string())
        },
        query(base_branch, inputs),
        |_| (),
    );
    (state, calls.into_inner().unwrap())
}

fn flags(repo: &Path, base_branch: &str, inputs: &StackFlagsInputs) -> StackGitState {
    state_and_calls(repo, base_branch, inputs).0.stack
}

/// The shells the batched script is run through: the system `sh`, and
/// `dash` where the machine has one, which is what a workspace's `sh` is.
fn shells() -> Vec<&'static str> {
    let mut shells = vec!["sh"];
    if Path::new("/bin/dash").exists() {
        shells.push("/bin/dash");
    }
    shells
}

/// The batched build's flags for `child` in `repo`, with the script run
/// through `shell` the way a workspace runs it (`sh -c <script> _ <args…>`).
fn batched_flags(
    shell: &str,
    repo: &Path,
    base_branch: &str,
    inputs: &StackFlagsInputs,
) -> StackGitState {
    let repo_str = repo.to_str().unwrap();
    compute_branch_git_state_batched_with(
        &format!("stack-flags-batched:{shell}:{repo_str}:{base_branch}"),
        |script, args| {
            let mut command = std::process::Command::new(shell);
            command.arg("-c").arg(script).arg("_").args(args);
            crate::git::strip_git_env(&mut command);
            let output = command.output().map_err(|e| e.to_string())?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).into_owned());
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        },
        BatchedGitStateQuery {
            repo_path: repo_str,
            branch_name: "child",
            base_branch,
            fetch_mode: FetchMode::Never,
            worktree_scope: WorktreeStatusScope::Full,
            stack: inputs.query(),
        },
    )
    .stack
}

/// Both builds' flags, which must agree.
fn flags_from_every_build(
    repo: &Path,
    base_branch: &str,
    inputs: &StackFlagsInputs,
) -> StackGitState {
    let local = flags(repo, base_branch, inputs);
    for shell in shells() {
        assert_eq!(
            batched_flags(shell, repo, base_branch, inputs),
            local,
            "the batched script under {shell} disagrees with the per-command build"
        );
    }
    local
}

fn needs_restack_only() -> StackGitState {
    StackGitState {
        needs_restack: true,
        ..StackGitState::default()
    }
}

/// A child on its parent's tip: nothing to flag.
#[test]
fn an_intact_stack_has_no_flags() {
    let stack = Stack::new();

    assert_eq!(
        flags_from_every_build(stack.clone.path(), "parent", &stacked()),
        StackGitState::default()
    );
}

/// The parent gained a commit: the child is behind it and carries nothing
/// that is not its own.
#[test]
fn a_parent_that_gained_commits_needs_a_restack_and_nothing_else() {
    let stack = Stack::new();
    stack.parent_gains_a_commit();

    let (state, _) = state_and_calls(stack.clone.path(), "parent", &stacked());

    assert_eq!(state.base.commits_since_fork, 1);
    assert_eq!(state.stack, needs_restack_only());
    assert_eq!(
        flags_from_every_build(stack.clone.path(), "parent", &stacked()),
        needs_restack_only()
    );
    // Git's own fork point is the parent's first tip, which is still the
    // merge base.
    assert_eq!(stack.git_fork_point(), Some(stack.parent_tip.clone()));
}

/// The parent was amended and force-pushed: the child still carries the
/// commit the parent dropped.
#[test]
fn an_amended_and_force_pushed_parent_is_rewritten() {
    let stack = Stack::new();
    let amended = stack.parent_is_amended();
    assert_ne!(amended, stack.parent_tip);

    let found = flags_from_every_build(stack.clone.path(), "parent", &stacked());

    assert_eq!(
        found,
        StackGitState {
            needs_restack: true,
            parent_rewritten: true,
            contains_merged_parent: false,
            parent_commits: Some(ParentCommits {
                tip_sha: stack.parent_tip.clone(),
                count: 1,
                merged_pr_number: None,
                merged_branch_name: None,
            }),
            unshown_merged_parent: None,
        }
    );
    assert!(found.carries_parent_commits());
    // The tip is the one `git merge-base --fork-point` names.
    assert_eq!(stack.git_fork_point(), Some(stack.parent_tip.clone()));
}

/// Restacked onto the rewritten parent, the child is intact again, with the
/// parent's old tip still in the reflog.
#[test]
fn a_child_restacked_onto_the_rewritten_parent_is_clear() {
    let stack = Stack::new();
    stack.parent_is_amended();
    stack.clone(&[
        "rebase",
        "--onto",
        "origin/parent",
        &stack.parent_tip,
        "child",
    ]);

    assert_eq!(
        flags_from_every_build(stack.clone.path(), "parent", &stacked()),
        StackGitState::default()
    );
}

/// The parent was squash-merged and the child retargeted onto `main`: the
/// child is a root now, and carries the merged pull request's head.
#[test]
fn a_squash_merged_parent_is_contained_by_its_retargeted_child() {
    let stack = Stack::new();
    stack.parent_is_squash_merged();
    let inputs = StackFlagsInputs {
        stacked: false,
        merged_parents: vec![stack.merged_parent()],
    };

    let found = flags_from_every_build(stack.clone.path(), "main", &inputs);

    assert_eq!(
        found,
        StackGitState {
            needs_restack: false,
            parent_rewritten: false,
            contains_merged_parent: true,
            parent_commits: Some(ParentCommits {
                tip_sha: stack.parent_tip.clone(),
                count: 1,
                merged_pr_number: Some(101),
                merged_branch_name: Some("parent".to_string()),
            }),
            unshown_merged_parent: None,
        }
    );
    assert!(found.carries_parent_commits());
}

/// The parent was merged with a merge commit: its head is in `main`, so the
/// retargeted child carries nothing that `main` lacks.
#[test]
fn a_parent_merged_with_a_merge_commit_is_not_contained() {
    let stack = Stack::new();
    stack.author(&["checkout", "main"]);
    stack.author(&["merge", "--no-ff", "-m", "Merge parent (#101)", "parent"]);
    stack.author(&["push", "origin", "main"]);
    stack.fetch();
    let inputs = StackFlagsInputs {
        stacked: false,
        merged_parents: vec![stack.merged_parent()],
    };

    assert_eq!(
        flags_from_every_build(stack.clone.path(), "main", &inputs),
        StackGitState::default()
    );
}

/// A merged head the rows name, on the child, whose change `main` never
/// got: a commit above the parent's, as a pull request merged into the
/// parent's leftover branch after the parent was squash-merged is.
fn late_head(stack: &Stack) -> MergedParentHead {
    let head_sha = commit(stack.clone.path(), "late.txt", "late 1");
    commit(stack.clone.path(), "child-2.txt", "child 2");
    MergedParentHead {
        pr_number: 102,
        branch_name: "late".to_string(),
        head_sha,
    }
}

fn not_stacked(merged_parents: Vec<MergedParentHead>) -> StackFlagsInputs {
    StackFlagsInputs {
        stacked: false,
        merged_parents,
    }
}

/// A merged head is on the branch and brings three commits `main` lacks,
/// but merging it into `main` would change `main`: the base does not have
/// the change. A restack would keep those commits, so nothing is flagged
/// for them. With the parent's head named too, the flag is for the
/// parent's one commit, which `main` has, and not for the three.
#[test]
fn a_merged_head_whose_change_the_base_lacks_is_not_contained() {
    let stack = Stack::new();
    let late = late_head(&stack);
    stack.parent_is_squash_merged();
    assert_eq!(
        stack.clone(&[
            "rev-list",
            "--count",
            &format!("origin/main..{}", late.head_sha)
        ]),
        "3"
    );

    assert_eq!(
        flags_from_every_build(stack.clone.path(), "main", &not_stacked(vec![late.clone()])),
        StackGitState::default()
    );

    let found = flags_from_every_build(
        stack.clone.path(),
        "main",
        &not_stacked(vec![late, stack.merged_parent()]),
    );
    assert_eq!(
        found.parent_commits,
        Some(ParentCommits {
            tip_sha: stack.parent_tip.clone(),
            count: 1,
            merged_pr_number: Some(101),
            merged_branch_name: Some("parent".to_string()),
        })
    );
    assert!(found.contains_merged_parent);
}

/// A branch that carries nothing a flag is set for, and has `head` with
/// `count` commits of which git could not show whether the base has their
/// change.
fn shows_nothing_about(head: &MergedParentHead, count: u32) -> StackGitState {
    StackGitState {
        unshown_merged_parent: Some(ParentCommits {
            tip_sha: head.head_sha.clone(),
            count,
            merged_pr_number: Some(head.pr_number),
            merged_branch_name: Some(head.branch_name.clone()),
        }),
        ..StackGitState::default()
    }
}

/// The parent's first commit, an earlier head of its pull request, against
/// the squash of both: the two write one line differently, so the merge
/// conflicts and shows nothing. No flag, since a restack would leave
/// nothing behind, and the head is reported as one that shows nothing, in
/// the per-command build (where `git merge-tree` exits with status 1) and
/// in the script.
///
/// With the pull request's last head named too, that one is a parent's and
/// the branch carries its two commits. The earlier head is under it, and
/// is not reported beside a flag.
#[test]
fn a_merged_head_whose_merge_with_the_base_conflicts_shows_nothing() {
    let stack = Stack::with_two_parent_commits();
    stack.parent_is_squash_merged();
    let earlier = MergedParentHead {
        pr_number: 100,
        branch_name: "parent".to_string(),
        head_sha: stack.clone(&["rev-parse", &format!("{}~1", stack.parent_tip)]),
    };

    let found = flags_from_every_build(
        stack.clone.path(),
        "main",
        &not_stacked(vec![earlier.clone()]),
    );
    assert_eq!(found, shows_nothing_about(&earlier, 1));
    assert!(!found.carries_parent_commits());

    let found = flags_from_every_build(
        stack.clone.path(),
        "main",
        &not_stacked(vec![earlier, stack.merged_parent()]),
    );
    assert!(found.contains_merged_parent);
    assert_eq!(
        found
            .parent_commits
            .as_ref()
            .map(|commits| (commits.tip_sha.clone(), commits.count)),
        Some((stack.parent_tip.clone(), 2))
    );
    assert_eq!(found.unshown_merged_parent, None);
}

/// The review's case. The parent appends a line to a list and is
/// squash-merged; another change then appends its own line right after
/// it. `main` has all of the parent's change, but merging the parent's
/// head into it conflicts, since both added lines at the one place. That
/// shows nothing. The card must not look clean: the branch has two commits
/// that a squash would fold in, and the squash guard refuses it. They are
/// reported as showing nothing, not as carried, since a restack leaves
/// none of them behind.
#[test]
fn a_line_added_right_after_the_parents_shows_nothing_and_is_reported() {
    let stack = Stack::with_a_parent_that_appends_to_a_list();
    stack.another_change_appends_after_the_parents_line();
    // `main` has every line of the parent's change.
    assert_eq!(
        stack.clone(&["show", "origin/main:base.txt"]),
        "base\nfrom parent\nfrom another"
    );
    assert_eq!(stack.clone(&["show", "origin/main:parent.txt"]), "parent 1");
    let parent = stack.merged_parent();

    let found = flags_from_every_build(
        stack.clone.path(),
        "main",
        &not_stacked(vec![parent.clone()]),
    );

    assert_eq!(found, shows_nothing_about(&parent, 2));
    assert!(!found.carries_parent_commits());
    assert!(!found.contains_merged_parent);
    assert_eq!(found.parent_commits, None);
}

/// `main` moved on after the parent landed, in another file. Merging the
/// parent's head into it still changes nothing, so the flag stands.
#[test]
fn a_base_that_moved_on_elsewhere_still_contains_the_merged_parent() {
    let stack = Stack::with_two_parent_commits();
    stack.squash_merge_parent_on_origin();
    commit(stack.author.path(), "later.txt", "later on main");
    stack.author(&["push", "origin", "main"]);
    stack.fetch();

    let found = flags_from_every_build(
        stack.clone.path(),
        "main",
        &not_stacked(vec![stack.merged_parent()]),
    );

    assert!(found.contains_merged_parent);
    assert_eq!(
        found
            .parent_commits
            .map(|commits| (commits.tip_sha, commits.count)),
        Some((stack.parent_tip.clone(), 2))
    );
}

/// `main` changed the parent's own line again after it took the parent's
/// change, so the merge conflicts and cannot show that `main` has it. No
/// flag, as nothing would be left behind, and the parent's two commits are
/// reported as showing nothing.
#[test]
fn a_base_that_changed_the_parents_lines_again_shows_nothing_and_is_reported() {
    let stack = Stack::with_two_parent_commits();
    stack.the_base_edits_the_parents_line_again();
    let parent = stack.merged_parent();

    let found = flags_from_every_build(
        stack.clone.path(),
        "main",
        &not_stacked(vec![parent.clone()]),
    );

    assert_eq!(found, shows_nothing_about(&parent, 2));
    assert!(!found.carries_parent_commits());
}

/// A head that shows nothing is reported only while the branch carries
/// nothing a flag is set for. Here the parent was amended and
/// force-pushed, so the branch carries the commit the parent dropped, and
/// a merged head on the branch conflicts with the base. The branch is
/// "parent rewritten", which is what its restack and its squash guard go
/// by.
#[test]
fn a_head_that_shows_nothing_is_not_reported_beside_a_rewritten_parent() {
    let stack = Stack::new();
    let amended = stack.parent_is_amended();
    assert_ne!(amended, stack.parent_tip);
    // The old tip of the parent, named as a merged head: against the
    // amended parent it writes `parent.txt` differently.
    let inputs = StackFlagsInputs {
        stacked: true,
        merged_parents: vec![stack.merged_parent()],
    };

    let found = flags_from_every_build(stack.clone.path(), "parent", &inputs);

    assert!(found.parent_rewritten);
    assert_eq!(
        found
            .parent_commits
            .as_ref()
            .map(|commits| (commits.tip_sha.clone(), commits.merged_pr_number)),
        Some((stack.parent_tip.clone(), None))
    );
    assert_eq!(found.unshown_merged_parent, None);

    // Without the rewrite to go by, the same head is the one reported.
    let found = flags_from_every_build(
        stack.clone.path(),
        "parent",
        &not_stacked(vec![stack.merged_parent()]),
    );
    assert_eq!(found, shows_nothing_about(&stack.merged_parent(), 1));
}

/// `main` took the parent's change and reverted it, so it does not have the
/// change. A restack would replay the parent's commits, and nothing is
/// flagged.
#[test]
fn a_base_that_reverted_the_parents_change_does_not_contain_it() {
    let stack = Stack::with_two_parent_commits();
    stack.squash_merge_parent_on_origin();
    stack.author(&["revert", "--no-edit", "HEAD"]);
    stack.author(&["push", "origin", "main"]);
    stack.fetch();

    assert_eq!(
        flags_from_every_build(
            stack.clone.path(),
            "main",
            &not_stacked(vec![stack.merged_parent()])
        ),
        StackGitState::default()
    );
}

/// Before the child is retargeted its base is still the merged parent,
/// whose head the base has: nothing is contained yet.
#[test]
fn a_merged_parent_the_child_is_still_based_on_is_not_contained() {
    let stack = Stack::new();
    let inputs = StackFlagsInputs {
        stacked: true,
        merged_parents: vec![stack.merged_parent()],
    };

    assert_eq!(
        flags_from_every_build(stack.clone.path(), "parent", &inputs),
        StackGitState::default()
    );
}

/// A branch on the default branch is told nothing about stacks: every flag
/// is clear, however far the default branch has moved, and the build runs
/// the commands it always ran.
#[test]
fn a_root_branch_has_no_flags_and_no_extra_git_calls() {
    let stack = Stack::new();
    stack.author(&["checkout", "main"]);
    commit(stack.author.path(), "main-2.txt", "main 2");
    stack.author(&["push", "origin", "main"]);
    stack.parent_is_amended();
    let root = StackFlagsInputs::default();

    let (state, calls) = state_and_calls(stack.clone.path(), "main", &root);

    assert_eq!(state.base.commits_since_fork, 1, "main moved on");
    assert_eq!(state.stack, StackGitState::default());
    assert!(
        !calls.iter().any(|call| call.starts_with("reflog")
            || call.starts_with("merge-base --all")
            || call.starts_with("rev-list --max-count")),
        "{calls:?}"
    );
    // Five spawns: head, status, refs, the merge base and the base count.
    // `child` was never pushed, so there are no upstream counts.
    assert_eq!(calls.len(), 5, "{calls:?}");
    for shell in shells() {
        assert_eq!(
            batched_flags(shell, stack.clone.path(), "main", &root),
            StackGitState::default()
        );
    }
}

/// With no reflog for the parent there is no earlier tip to have forked
/// from: the rewrite is not seen, and nothing fails.
#[test]
fn a_parent_with_no_reflog_is_not_reported_as_rewritten() {
    let stack = Stack::new();
    stack.parent_is_amended();
    let reflog = stack
        .clone
        .path()
        .join(".git/logs/refs/remotes/origin/parent");
    assert!(reflog.exists(), "the fetch logged the parent's updates");
    fs::remove_file(&reflog).unwrap();

    let (state, calls) = state_and_calls(stack.clone.path(), "parent", &stacked());

    assert!(state.base.sha.is_some());
    assert_eq!(state.base.commits_since_fork, 1);
    assert_eq!(state.stack, needs_restack_only());
    // The empty reflog is the only read the flags made.
    assert!(
        !calls
            .iter()
            .any(|call| call.starts_with("merge-base --all")),
        "{calls:?}"
    );
    assert_eq!(stack.git_fork_point(), None);
    for shell in shells() {
        assert_eq!(
            batched_flags(shell, stack.clone.path(), "parent", &stacked()),
            needs_restack_only()
        );
    }
}

/// A clone made after the rewrite has only the parent's new tip in its
/// reflog, as a new workspace or a fresh local clone does.
#[test]
fn a_fresh_clone_does_not_see_an_earlier_rewrite() {
    let stack = Stack::new();
    stack.clone(&["push", "origin", "child"]);
    stack.parent_is_amended();
    let fresh = clone_of(stack.origin.path(), "stack-fresh");
    run_git_in(fresh.path(), &["checkout", "child"]);

    assert_eq!(
        flags_from_every_build(fresh.path(), "parent", &stacked()),
        needs_restack_only()
    );
}

/// A merged head the clone does not have is never named to git, and one
/// that is not a commit id is not passed on at all.
#[test]
fn a_merged_head_the_clone_lacks_is_ignored() {
    let stack = Stack::new();
    let unknown = "1234567890123456789012345678901234567890";
    let inputs = StackFlagsInputs {
        stacked: false,
        merged_parents: vec![
            MergedParentHead {
                pr_number: 7,
                branch_name: "elsewhere".to_string(),
                head_sha: unknown.to_string(),
            },
            MergedParentHead {
                pr_number: 8,
                branch_name: "odd".to_string(),
                head_sha: "--upload-pack=x; $(touch nope)".to_string(),
            },
        ],
    };

    let (state, calls) = state_and_calls(stack.clone.path(), "main", &inputs);

    assert_eq!(state.stack, StackGitState::default());
    assert!(
        calls.contains(&"rev-list --max-count=5000 origin/main..HEAD".to_string()),
        "{calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| call.contains(unknown) || call.contains("upload-pack")),
        "{calls:?}"
    );
    assert_eq!(inputs.query().merged_heads_arg(), unknown);
    for shell in shells() {
        assert_eq!(
            batched_flags(shell, stack.clone.path(), "main", &inputs),
            StackGitState::default()
        );
    }
    assert!(!stack.clone.path().join("nope").exists());
}

/// One read of the branch's own commits answers for every merged head, and
/// only a head found there costs a count.
#[test]
fn many_merged_heads_cost_one_read_of_the_branchs_commits() {
    let stack = Stack::new();
    stack.parent_is_squash_merged();
    let mut merged_parents: Vec<MergedParentHead> = (1..=5)
        .map(|number| MergedParentHead {
            pr_number: number,
            branch_name: format!("merged-{number}"),
            head_sha: format!("{number:040x}"),
        })
        .collect();
    merged_parents.push(stack.merged_parent());
    let inputs = StackFlagsInputs {
        stacked: false,
        merged_parents,
    };

    let (state, calls) = state_and_calls(stack.clone.path(), "main", &inputs);

    assert!(state.stack.contains_merged_parent);
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("rev-list --max-count"))
            .count(),
        1,
        "{calls:?}"
    );
    // The five heads the clone lacks are never counted.
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("rev-list --count origin/main.."))
            .count(),
        1,
        "{calls:?}"
    );
    assert!(
        calls.contains(&format!(
            "rev-list --count origin/main..{}",
            stack.parent_tip
        )),
        "{calls:?}"
    );
    // And only a head that brings commits is merged into the base, to see
    // whether the base has their change.
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("merge-tree "))
            .count(),
        1,
        "{calls:?}"
    );
}

/// A display refresh reads with a bound on the shell env capture, and
/// declines when a read failed in a way the captured env might fix. A
/// stacked branch with no fork point, and a merged head that is not on the
/// branch, are answers and not failures: the build settles.
#[test]
fn a_bounded_build_settles_when_the_flags_find_nothing() {
    let stack = Stack::new();
    stack.parent_gains_a_commit();
    let inputs = StackFlagsInputs {
        stacked: true,
        merged_parents: vec![MergedParentHead {
            pr_number: 7,
            branch_name: "elsewhere".to_string(),
            head_sha: "1234567890123456789012345678901234567890".to_string(),
        }],
    };

    let build = compute_branch_git_state_settled(
        &format!("stack-flags-settled:{}", stack.clone.path().display()),
        |args| run_bounded_while_capturing(stack.clone.path(), args),
        query("parent", &inputs),
    )
    .expect("no read of the flags is a failure");

    assert_eq!(build.state.stack, needs_restack_only());
}

/// A merged head whose merge into the base conflicts is an answer too,
/// though `git merge-tree` reports it with exit status 1. The bounded
/// runner alone would take that exit for a failure the captured shell env
/// might fix, and decline for as long as the branch is in that state. The
/// state build's runner knows it for an answer, so the build settles.
#[test]
fn a_bounded_build_settles_when_a_merged_heads_merge_conflicts() {
    let stack = Stack::with_two_parent_commits();
    stack.parent_is_squash_merged();
    let inputs = not_stacked(vec![MergedParentHead {
        pr_number: 100,
        branch_name: "parent".to_string(),
        head_sha: stack.clone(&["rev-parse", &format!("{}~1", stack.parent_tip)]),
    }]);
    let repo = stack.clone.path();

    let declined = compute_branch_git_state_settled(
        &format!("stack-flags-conflict-raw:{}", repo.display()),
        |args| run_bounded_while_capturing(repo, args),
        query("main", &inputs),
    );
    assert!(
        matches!(declined, Err(cli::GitError::CapturedEnvPending(_))),
        "the bounded read alone declines on the merge's exit status"
    );

    let build = compute_branch_git_state_settled(
        &format!("stack-flags-conflict:{}", repo.display()),
        |args| local_git_bounded_with(repo, args, run_bounded_while_capturing),
        query("main", &inputs),
    )
    .expect("a merge with conflicts is an answer");

    // The answer is that nothing was shown, which is what the build that
    // reads the merge's exit status as an error says too.
    assert_eq!(
        build.state.stack,
        shows_nothing_about(&inputs.merged_parents[0], 1)
    );
    assert_eq!(build.state.stack, flags(repo, "main", &inputs));
}

/// The flags are on the wire under `stack`, in camel case.
#[test]
fn the_flags_serialise_under_stack() {
    let stack = Stack::new();
    stack.parent_is_amended();

    let (state, _) = state_and_calls(stack.clone.path(), "parent", &stacked());

    assert_eq!(
        serde_json::to_value(&state).unwrap()["stack"],
        serde_json::json!({
            "needsRestack": true,
            "parentRewritten": true,
            "containsMergedParent": false,
            "parentCommits": {
                "tipSha": stack.parent_tip,
                "count": 1,
                "mergedPrNumber": null,
                "mergedBranchName": null,
            },
        })
    );
}

/// A head that shows nothing is on the wire as `unshownMergedParent`, and
/// the field is left off for a branch that has none: the test above pins
/// that shape.
#[test]
fn a_head_that_shows_nothing_serialises_under_stack() {
    let stack = Stack::with_two_parent_commits();
    stack.the_base_edits_the_parents_line_again();
    let inputs = not_stacked(vec![stack.merged_parent()]);

    let (state, _) = state_and_calls(stack.clone.path(), "main", &inputs);

    assert_eq!(
        serde_json::to_value(&state).unwrap()["stack"],
        serde_json::json!({
            "needsRestack": false,
            "parentRewritten": false,
            "containsMergedParent": false,
            "parentCommits": null,
            "unshownMergedParent": {
                "tipSha": stack.parent_tip,
                "count": 2,
                "mergedPrNumber": 101,
                "mergedBranchName": "parent",
            },
        })
    );
}

fn merged(pr_number: u64, seed: char) -> MergedParentHead {
    MergedParentHead {
        pr_number,
        branch_name: format!("branch-{pr_number}"),
        head_sha: seed.to_string().repeat(40),
    }
}

fn sha(seed: char) -> String {
    seed.to_string().repeat(40)
}

/// Of several merged parents on the branch, the one that brings the most
/// commits is the topmost, and names the commits the branch carries.
#[test]
fn the_merged_parent_with_the_most_commits_names_the_carried_commits() {
    let parents = [merged(101, 'a'), merged(102, 'b'), merged(103, 'c')];
    let query = StackFlagsQuery {
        stacked: false,
        merged_parents: &parents,
    };
    let carried = CarriedTips {
        rewritten: None,
        // In `base`, so not carried; then two that are.
        merged: vec![(sha('c'), 0), (sha('a'), 1), (sha('B'), 3)],
        // Not reported beside a head that is carried, however many commits
        // it brings.
        unshown: vec![(sha('c'), 9)],
    };

    let state = stack_git_state(query, true, carried);

    assert!(state.contains_merged_parent);
    assert!(!state.needs_restack, "not stacked");
    assert_eq!(
        state.parent_commits,
        Some(ParentCommits {
            tip_sha: sha('b'),
            count: 3,
            merged_pr_number: Some(102),
            merged_branch_name: Some("branch-102".to_string()),
        })
    );
    assert_eq!(state.unshown_merged_parent, None);
}

/// Of several heads that show nothing, the one that brings the most
/// commits is reported, and the lowest pull request number on a tie: the
/// head the squash guard names. A head the build was not asked about, or
/// one that brings no commit, is not one.
#[test]
fn the_head_that_shows_nothing_with_the_most_commits_is_reported() {
    let parents = [merged(103, 'c'), merged(101, 'a'), merged(102, 'b')];
    let query = StackFlagsQuery {
        stacked: false,
        merged_parents: &parents,
    };
    let unshown = |unshown| CarriedTips {
        rewritten: None,
        merged: Vec::new(),
        unshown,
    };
    let reported = |carried| {
        stack_git_state(query, false, carried)
            .unshown_merged_parent
            .map(|commits| (commits.merged_pr_number, commits.count))
    };

    assert_eq!(
        reported(unshown(vec![(sha('a'), 1), (sha('C'), 3), (sha('b'), 2)])),
        Some((Some(103), 3))
    );
    assert_eq!(
        reported(unshown(vec![(sha('c'), 2), (sha('b'), 2), (sha('a'), 1)])),
        Some((Some(102), 2))
    );
    assert_eq!(reported(unshown(vec![(sha('e'), 4), (sha('a'), 0)])), None);

    let state = stack_git_state(query, false, unshown(vec![(sha('a'), 1)]));
    assert!(!state.carries_parent_commits());
    assert_eq!(state.parent_commits, None);

    // A rewritten parent's commits are carried, so nothing is reported
    // beside them.
    let beside_a_rewrite = CarriedTips {
        rewritten: Some((sha('f'), 1)),
        merged: Vec::new(),
        unshown: vec![(sha('a'), 5)],
    };
    let stacked_query = StackFlagsQuery {
        stacked: true,
        merged_parents: &parents,
    };
    assert_eq!(
        stack_git_state(stacked_query, true, beside_a_rewrite).unshown_merged_parent,
        None
    );
}

/// A head the build was not asked about, or one that brings no commit, sets
/// nothing.
#[test]
fn an_unasked_or_empty_merged_head_sets_no_flag() {
    let parents = [merged(101, 'a')];
    let query = StackFlagsQuery {
        stacked: true,
        merged_parents: &parents,
    };
    let carried = CarriedTips {
        rewritten: Some((sha('f'), 0)),
        merged: vec![(sha('e'), 4), (sha('a'), 0)],
        unshown: Vec::new(),
    };

    assert_eq!(
        stack_git_state(query, false, carried),
        StackGitState::default()
    );
}

/// A branch that carries both a rewritten parent's old commits and a merged
/// parent's reports the larger set, and the merged one on a tie.
#[test]
fn rewritten_and_merged_commits_report_the_larger_set() {
    let parents = [merged(101, 'a')];
    let query = StackFlagsQuery {
        stacked: true,
        merged_parents: &parents,
    };
    let carried = |rewritten_count, merged_count| CarriedTips {
        rewritten: Some((sha('f'), rewritten_count)),
        merged: vec![(sha('a'), merged_count)],
        unshown: Vec::new(),
    };

    let larger_rewrite = stack_git_state(query, true, carried(3, 1));
    assert!(larger_rewrite.parent_rewritten && larger_rewrite.contains_merged_parent);
    assert_eq!(larger_rewrite.parent_commits.unwrap().tip_sha, sha('f'));

    let tie = stack_git_state(query, true, carried(2, 2));
    assert_eq!(tie.parent_commits.unwrap().merged_pr_number, Some(101));
}

/// The script's stack lines are taken, and a line that is not one is left
/// for the caller.
#[test]
fn the_scripts_stack_lines_are_parsed() {
    let mut carried = CarriedTips::default();

    assert!(carried.parse_script_line(&format!("STACK_FORK={} 2", sha('f'))));
    assert!(carried.parse_script_line(&format!("STACK_MERGED={} 1", sha('a'))));
    assert!(carried.parse_script_line(&format!("STACK_MERGED={} 0", sha('b'))));
    assert!(carried.parse_script_line("STACK_MERGED=garbled"));
    assert!(carried.parse_script_line(&format!("STACK_UNSHOWN={} 4", sha('c'))));
    assert!(carried.parse_script_line("STACK_UNSHOWN=garbled"));
    assert!(!carried.parse_script_line("BASE_SHA=abc"));

    assert_eq!(
        carried,
        CarriedTips {
            rewritten: Some((sha('f'), 2)),
            merged: vec![(sha('a'), 1), (sha('b'), 0)],
            unshown: vec![(sha('c'), 4)],
        }
    );
}
