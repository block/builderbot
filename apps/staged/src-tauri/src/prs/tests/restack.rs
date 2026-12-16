//! Restack and the squash guard, as the rebase and squash pipelines run
//! them: the steps a branch gets for its place in a stack, and those steps
//! run in scratch repositories.

use super::super::commit::build_commit_pipeline_steps_in_stack;
use super::*;
use crate::git::{MergedParentHead, StackFlagsInputs};
use crate::stack::git_flag_inputs::branch_stack_flags_inputs;
use crate::test_utils::stack_repos::{commit, run_step, Stack, StepRun};

mod base_touched_again;
mod merge_order;
mod merged_into_branch;
mod merged_through_parent;

fn stacked() -> StackFlagsInputs {
    StackFlagsInputs {
        stacked: true,
        merged_parents: Vec::new(),
    }
}

fn merged_only(heads: Vec<MergedParentHead>) -> StackFlagsInputs {
    StackFlagsInputs {
        stacked: false,
        merged_parents: heads,
    }
}

fn steps_in_stack(
    kind: PipelineKind,
    base: &str,
    target: &str,
    inputs: &StackFlagsInputs,
) -> Vec<PipelineStep> {
    build_commit_pipeline_steps_in_stack(&kind, base, target, inputs.query()).unwrap()
}

/// The steps as JSON, with the rebase command named and not spelled out.
/// The command has its own byte-for-byte test, on the same fixture.
fn steps_json(mut steps: Vec<PipelineStep>, onto: &str) -> String {
    let rebase = git::rebase_preserving_merge_edits_command(onto);
    for step in steps.iter_mut() {
        if let PipelineStep::Command { command, .. } = step {
            if *command == rebase {
                *command = format!("<rebase_preserving_merge_edits_command {onto}>");
            }
        }
    }
    format!("{}\n", serde_json::to_string_pretty(&steps).unwrap())
}

/// How far a pipeline's steps got, run the way the session runner runs
/// them: a failed command ends the run unless its strategy is to continue,
/// and an agent step ends it, since no agent is run here.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// Every step was a command and none stopped the run.
    Completed,
    /// The step at this index failed and its strategy is to abort.
    Aborted(usize),
    /// The step at this index failed and would be handed to an agent.
    HandedOff(usize),
    /// The run reached the agent step at this index.
    ReachedAgent(usize),
}

struct PipelineRun {
    ended: Ended,
    /// The output of each command step that ran, by index.
    outputs: Vec<String>,
}

fn run_steps(stack: &Stack, steps: &[PipelineStep]) -> PipelineRun {
    let mut outputs = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let PipelineStep::Command {
            command,
            on_failure,
            ..
        } = step
        else {
            return PipelineRun {
                ended: Ended::ReachedAgent(index),
                outputs,
            };
        };
        let StepRun { success, output } = run_step("sh", stack.clone.path(), command);
        outputs.push(output);
        if success {
            continue;
        }
        let ended = match on_failure {
            FailureStrategy::Continue => continue,
            FailureStrategy::Abort { marker: None } => Ended::Aborted(index),
            FailureStrategy::Abort { marker: Some(_) } | FailureStrategy::HandoffToAi { .. } => {
                Ended::HandedOff(index)
            }
        };
        return PipelineRun { ended, outputs };
    }
    PipelineRun {
        ended: Ended::Completed,
        outputs,
    }
}

/// The rebase command of today, from the tree before restack existed.
fn todays_rebase_onto_origin_main() -> &'static str {
    include_str!("../../git/restack/fixtures/rebase_onto_origin_main.txt")
        .strip_suffix('\n')
        .unwrap()
}

/// A branch that is stacked on nothing, in a project with no merged pull
/// request to look for, gets the rebase and squash steps it got before: the
/// labels, the commands, the failure strategies and the prompts, byte for
/// byte. The fixtures were written from the tree before this change.
#[test]
fn a_root_branchs_rebase_and_squash_steps_are_todays_byte_for_byte() {
    let root = StackFlagsInputs::default();
    assert!(!root.query().asks_git());

    for (kind, fixture) in [
        (
            PipelineKind::Rebase,
            include_str!("fixtures/root_rebase_steps.json"),
        ),
        (
            PipelineKind::Squash,
            include_str!("fixtures/root_squash_steps.json"),
        ),
    ] {
        let steps = build_commit_pipeline_steps(&kind, "main", "main").unwrap();
        assert_eq!(steps_json(steps, "origin/main"), fixture, "{kind:?}");
        let in_stack = steps_in_stack(kind.clone(), "main", "main", &root);
        assert_eq!(steps_json(in_stack, "origin/main"), fixture, "{kind:?}");
    }

    // And the rebase step's command is today's, to the byte.
    let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &root);
    let (label, command, _) = command_at(&steps, 1);
    assert_eq!(label, "Rebase onto base");
    assert_eq!(command, todays_rebase_onto_origin_main());
}

/// "Rebase onto origin" brings in the branch's own remote commits. It is
/// not a restack whatever the branch is stacked on.
#[test]
fn a_rebase_onto_the_branchs_own_remote_is_never_a_restack() {
    let fixture = include_str!("fixtures/rebase_onto_origin_steps.json");
    let in_a_stack = StackFlagsInputs {
        stacked: true,
        merged_parents: vec![MergedParentHead {
            pr_number: 101,
            branch_name: "parent".to_string(),
            head_sha: "a".repeat(40),
        }],
    };

    let steps = build_commit_pipeline_steps(&PipelineKind::Rebase, "main", "feature-branch");
    assert_eq!(steps_json(steps.unwrap(), "origin/feature-branch"), fixture);
    let steps = steps_in_stack(PipelineKind::Rebase, "main", "feature-branch", &in_a_stack);
    assert_eq!(steps_json(steps, "origin/feature-branch"), fixture);
}

/// A stacked branch's rebase onto its base is the restack command. The
/// labels and the prompt for a rebase that stopped are the ones every
/// rebase has; the prompt for a failed fetch also says how to restack by
/// hand, since the command that would have done it never ran.
#[test]
fn a_stacked_branchs_rebase_step_is_the_restack() {
    let inputs = stacked();
    let steps = steps_in_stack(PipelineKind::Rebase, "parent", "parent", &inputs);
    let plain = build_commit_pipeline_steps(&PipelineKind::Rebase, "parent", "parent").unwrap();
    assert_eq!(steps.len(), plain.len());

    let (label, fetch, on_failure) = command_at(&steps, 0);
    let (plain_label, plain_fetch, plain_on_failure) = command_at(&plain, 0);
    assert_eq!((label, fetch), (plain_label, plain_fetch));
    let FailureStrategy::HandoffToAi { prompt_template } = on_failure else {
        panic!("expected the fetch to hand off");
    };
    let FailureStrategy::HandoffToAi {
        prompt_template: plain_prompt,
    } = plain_on_failure
    else {
        panic!("expected the fetch to hand off");
    };
    let note = git::restack_by_hand_note("origin/parent", inputs.query());
    assert!(note.contains("git rebase --signoff --onto origin/parent <that commit>"));
    assert_eq!(
        *prompt_template,
        plain_prompt.replace("\n\n{step_outputs}", &format!("{note}\n\n{{step_outputs}}"))
    );

    let (label, command, on_failure) = command_at(&steps, 1);
    let (plain_label, plain_command, plain_on_failure) = command_at(&plain, 1);
    assert_eq!(label, plain_label);
    assert_eq!(
        command,
        git::restack_command("origin/parent", inputs.query())
    );
    assert_ne!(command, plain_command);
    assert!(command.contains("--onto \"$onto\""));
    assert!(!command.contains('\n'));
    assert_eq!(
        serde_json::to_value(on_failure).unwrap(),
        serde_json::to_value(plain_on_failure).unwrap()
    );
}

/// A branch that may carry a parent's commits has its squash guarded once,
/// after the fetch has brought the base up to date and before anything is
/// reset. A refusal aborts, and is never handed to an agent. The other
/// steps are the ones every squash has.
#[test]
fn a_stacked_branchs_squash_is_guarded_once_after_the_fetch() {
    let inputs = stacked();
    let steps = steps_in_stack(PipelineKind::Squash, "parent", "parent", &inputs);
    let plain = build_commit_pipeline_steps(&PipelineKind::Squash, "parent", "parent").unwrap();
    let guard = git::carried_parent_guard_command("origin/parent", inputs.query()).unwrap();

    let labels: Vec<&str> = steps
        .iter()
        .map(|step| match step {
            PipelineStep::Command { label, .. } | PipelineStep::AiHandoff { label, .. } => {
                label.as_str()
            }
        })
        .collect();
    assert_eq!(
        labels,
        [
            "Fetch latest base",
            "Check for a parent's commits",
            "View commit history",
            "Soft reset to merge-base",
            "Write squashed commit message",
        ]
    );
    let (_, command, on_failure) = command_at(&steps, 1);
    assert_eq!(command, guard);
    assert!(matches!(
        on_failure,
        FailureStrategy::Abort { marker: None }
    ));
    // Nowhere else: a guard in front of the fetch judges against a base
    // ref the fetch is about to move.
    assert_eq!(
        steps
            .iter()
            .filter(
                |step| matches!(step, PipelineStep::Command { command, .. } if *command == guard)
            )
            .count(),
        1
    );

    // Without the guard, the steps are the plain squash's, but for two
    // things. The prompt for a failed fetch tells the agent to make the
    // guard's check itself once the fetch works. And the step number the
    // message prompt refers to has moved with the history step.
    let mut unguarded: Vec<PipelineStep> = steps
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != 1)
        .map(|(_, step)| step.clone())
        .collect();
    let Some(PipelineStep::AiHandoff {
        prompt_template, ..
    }) = unguarded.last_mut()
    else {
        panic!("expected the squash to end with the message step");
    };
    assert!(prompt_template.contains("(from step 3)"));
    *prompt_template = prompt_template.replace("(from step 3)", "(from step 2)");
    let note = git::squash_by_hand_note("origin/parent", inputs.query());
    assert!(note.contains("do not squash"));
    assert!(note.contains(git::RESTACK_FIRST));
    let Some(PipelineStep::Command {
        on_failure: FailureStrategy::HandoffToAi { prompt_template },
        ..
    }) = unguarded.first_mut()
    else {
        panic!("expected the fetch to hand off");
    };
    assert!(prompt_template.ends_with(&format!("{note}\n\n{{step_outputs}}")));
    *prompt_template = prompt_template.replace(&note, "");
    assert_eq!(
        serde_json::to_value(&unguarded).unwrap(),
        serde_json::to_value(&plain).unwrap()
    );
}

/// The parent is amended and force-pushed, and the clone has not fetched
/// it. The pipeline's own fetch brings the rewrite and writes the reflog
/// entry the old tip is found from, and the child comes out with its own
/// commits on the rewritten parent.
#[test]
fn the_rebase_pipeline_restacks_a_child_of_an_amended_parent() {
    let stack = Stack::new();
    commit(stack.clone.path(), "child-2.txt", "child 2");
    let amended = stack.amend_parent_on_origin();
    let head = stack.clone(&["rev-parse", "child"]);
    let steps = steps_in_stack(PipelineKind::Rebase, "parent", "parent", &stacked());

    let run = run_steps(&stack, &steps);

    assert_eq!(run.ended, Ended::Completed, "{:?}", run.outputs);
    assert_eq!(
        stack.child_subjects("origin/parent"),
        ["child 2", "child 1"]
    );
    assert!(stack.child_has(&amended));
    assert!(!stack.child_has(&stack.parent_tip));
    assert!(run.outputs[1].contains("Restack: 1 commit(s) up to"));
    // The step's output is where the user reads what was left behind: the
    // commit, where the branch is kept as it was, and how to put it back.
    let short = stack.clone(&["rev-parse", "--short", &stack.parent_tip]);
    assert!(
        run.outputs[1].contains(&format!(
            "The commits that stay behind:\n  {short} parent 1\nThis branch as it was before the restack, with those commits, is kept at refs/staged/pre-restack/child. To put it back: git reset --hard {head}\n"
        )),
        "{}",
        run.outputs[1]
    );
    assert_eq!(
        stack.clone(&["rev-parse", "refs/staged/pre-restack/child"]),
        head
    );
}

/// The parent is squash-merged and its branch deleted, and GitHub has
/// retargeted the child onto `main`. Nothing in the clone says where the
/// parent's commits end: the old tip is the head of the parent's merged
/// pull request, read from the parent's row in the project.
#[test]
fn the_rebase_pipeline_falls_back_to_the_merged_parents_pull_request_head() {
    use crate::store::{ProjectRepo, RepoBadge};

    // Two commits on the parent: git drops a replayed commit whose patch
    // the target has, and the squash of one commit is that commit's patch.
    let stack = Stack::with_two_parent_commits();
    stack.squash_merge_parent_on_origin();

    let store = Store::in_memory().unwrap();
    let project = store::Project::new("org/app");
    store.create_project(&project).unwrap();
    let repo = ProjectRepo::new(&project.id, "org/app", None).primary();
    store.create_project_repo(&repo, "parent").unwrap();
    store
        .create_repo_badge(&RepoBadge {
            github_repo: "org/app".to_string(),
            subpath: String::new(),
            short_name: "app".to_string(),
            hue: 0.0,
            created_at: 0,
            pinned: false,
            pin_sort_order: None,
            default_branch: Some("main".to_string()),
        })
        .unwrap();
    let mut parent = store::Branch::new(&project.id, "parent", "origin/main");
    parent.project_repo_id = Some(repo.id.clone());
    parent.pr_number = Some(101);
    parent.pr_state = Some("MERGED".to_string());
    parent.pr_head_sha = Some(stack.parent_tip.clone());
    store.create_branch(&parent).unwrap();
    // The child's base is `main` now: the poll followed GitHub's retarget.
    let mut child = store::Branch::new(&project.id, "child", "origin/main");
    child.project_repo_id = Some(repo.id.clone());
    store.create_branch(&child).unwrap();

    let inputs = branch_stack_flags_inputs(&store, &child);
    assert_eq!(inputs, merged_only(vec![stack.merged_parent()]));
    let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &inputs);

    let run = run_steps(&stack, &steps);

    assert_eq!(run.ended, Ended::Completed, "{:?}", run.outputs);
    assert_eq!(stack.child_subjects("origin/main"), ["child 1"]);
    assert!(!stack.child_has(&stack.parent_tip));
    assert!(run.outputs[1].contains("Restack: 2 commit(s) up to"));

    // Without the parent's row the same branch gets the plain rebase, which
    // stops on the parent's first commit and is handed to an agent.
    let plain = Stack::with_two_parent_commits();
    plain.squash_merge_parent_on_origin();
    let steps = build_commit_pipeline_steps(&PipelineKind::Rebase, "main", "main").unwrap();
    let run = run_steps(&plain, &steps);
    assert_eq!(run.ended, Ended::HandedOff(1), "{:?}", run.outputs);

    // The parent itself is not told about its own merged head.
    assert_eq!(
        branch_stack_flags_inputs(&store, &parent),
        StackFlagsInputs::default()
    );
}

/// A stacked branch whose parent only gained commits is rebased by the
/// pipeline as it always was: one more commit under it, and its own on top.
#[test]
fn the_rebase_pipeline_rebases_an_intact_stack_as_before() {
    let stack = Stack::new();
    let parent_2 = commit(stack.author.path(), "parent-2.txt", "parent 2");
    stack.author(&["push", "origin", "parent"]);
    let steps = steps_in_stack(PipelineKind::Rebase, "parent", "parent", &stacked());

    let run = run_steps(&stack, &steps);

    assert_eq!(run.ended, Ended::Completed, "{:?}", run.outputs);
    assert_eq!(stack.child_subjects("origin/parent"), ["child 1"]);
    assert!(stack.child_has(&parent_2));
    assert!(stack.child_has(&stack.parent_tip));
    assert!(!run.outputs[1].contains("Restack"));
}

/// A squash of a branch that carries its parent's commits stops at the
/// check that follows the fetch, with "Restack first". Nothing after it
/// runs: not the soft reset that would have put the parent's commit in the
/// branch's one commit.
#[test]
fn squash_is_refused_with_restack_first_before_the_reset() {
    let stack = Stack::new();
    commit(stack.clone.path(), "child-2.txt", "child 2");
    stack.parent_is_amended();
    let head = stack.clone(&["rev-parse", "HEAD"]);
    let steps = steps_in_stack(PipelineKind::Squash, "parent", "parent", &stacked());

    let run = run_steps(&stack, &steps);

    assert_eq!(run.ended, Ended::Aborted(1), "{:?}", run.outputs);
    assert_eq!(run.outputs.len(), 2);
    assert!(
        run.outputs[1].starts_with("Restack first: 1 commit(s) up to "),
        "{}",
        run.outputs[1]
    );
    assert_eq!(stack.clone(&["rev-parse", "HEAD"]), head);
    assert_eq!(stack.clone(&["status", "--porcelain"]), "");

    // What the unguarded squash does to the same branch: the reset goes
    // below the commit the parent dropped, which is then staged with the
    // branch's own changes.
    let unguarded = build_commit_pipeline_steps(&PipelineKind::Squash, "parent", "parent").unwrap();
    let run = run_steps(&stack, &unguarded);
    assert_eq!(run.ended, Ended::ReachedAgent(3), "{:?}", run.outputs);
    assert_eq!(
        stack.clone(&["diff", "--cached", "--name-only"]),
        "child-2.txt\nchild.txt\nparent.txt"
    );
}

/// The parent was rewritten on origin and the clone has not fetched it.
/// The squash's own fetch brings the rewrite, and the check after it
/// refuses before the reset.
#[test]
fn squash_is_refused_when_its_own_fetch_brings_the_rewrite() {
    let stack = Stack::new();
    stack.amend_parent_on_origin();
    let head = stack.clone(&["rev-parse", "HEAD"]);
    let steps = steps_in_stack(PipelineKind::Squash, "parent", "parent", &stacked());

    let run = run_steps(&stack, &steps);

    assert_eq!(run.ended, Ended::Aborted(1), "{:?}", run.outputs);
    assert!(
        run.outputs[1].starts_with("Restack first: "),
        "{}",
        run.outputs[1]
    );
    assert_eq!(stack.clone(&["rev-parse", "HEAD"]), head);
    assert_eq!(stack.clone(&["status", "--porcelain"]), "");
}

/// The parent's pull request is merged with a merge commit, GitHub's
/// default, and the child is retargeted onto `main`. This clone has not
/// fetched `main` since. Against the `origin/main` it has, the parent's
/// head is on the child with a commit `main` lacks, which is what a
/// squash-merged parent looks like. Once the fetch has brought the merge,
/// `main` has the parent's commit and the child carries nothing: the merge
/// base is the parent's head, and the squash folds only the child's own
/// commits. A guard in front of the fetch used to refuse this squash and
/// send the user to restack a branch that needs no restack. It no longer
/// would: the `main` this clone has lacks the parent's change, so the
/// parent's head is not taken for commits a restack could leave behind.
#[test]
fn squash_is_not_refused_against_a_base_its_own_fetch_brings_up_to_date() {
    let stack = Stack::new();
    commit(stack.clone.path(), "child-2.txt", "child 2");
    stack.author(&["checkout", "main"]);
    stack.author(&[
        "merge",
        "--no-ff",
        "parent",
        "-m",
        "Merge pull request #101",
    ]);
    stack.author(&["push", "origin", "main"]);
    stack.author(&["push", "origin", "--delete", "parent"]);
    let inputs = merged_only(vec![stack.merged_parent()]);
    let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &inputs);

    // Before the fetch the parent's head is on the child with a commit the
    // clone's `main` lacks. That `main` does not have the commit's change
    // either, so the guard passes there too.
    assert_eq!(
        stack.clone(&["rev-list", "--count", "origin/main..origin/parent"]),
        "1"
    );
    let guard = git::carried_parent_guard_command("origin/main", inputs.query()).unwrap();
    let stale = run_step("sh", stack.clone.path(), &guard);
    assert!(stale.success, "{}", stale.output);
    assert_eq!(stale.output, "No commits of a parent on this branch.\n");

    let run = run_steps(&stack, &steps);

    assert_eq!(run.ended, Ended::ReachedAgent(4), "{:?}", run.outputs);
    assert_eq!(run.outputs[1], "No commits of a parent on this branch.\n");
    assert_eq!(stack.clone(&["rev-parse", "HEAD"]), stack.parent_tip);
    assert_eq!(
        stack.clone(&["diff", "--cached", "--name-only"]),
        "child-2.txt\nchild.txt"
    );
}

/// A squash-merged parent refuses the same way, from the merged head.
#[test]
fn squash_is_refused_for_a_child_of_a_squash_merged_parent() {
    let stack = Stack::new();
    stack.parent_is_squash_merged();
    let inputs = merged_only(vec![stack.merged_parent()]);
    let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &inputs);

    let run = run_steps(&stack, &steps);

    assert_eq!(run.ended, Ended::Aborted(1), "{:?}", run.outputs);
    assert!(run.outputs[1].starts_with("Restack first: "));
}

/// An intact stack squashes: the check passes, the reset goes to the
/// parent's tip the branch started from, and the branch's own changes are
/// staged for the message step. The same holds once the parent has gained
/// commits, and for a branch that was restacked first.
#[test]
fn squash_goes_through_for_a_branch_with_only_its_own_commits() {
    let stack = Stack::new();
    commit(stack.clone.path(), "child-2.txt", "child 2");
    let steps = steps_in_stack(PipelineKind::Squash, "parent", "parent", &stacked());

    let run = run_steps(&stack, &steps);
    assert_eq!(run.ended, Ended::ReachedAgent(4), "{:?}", run.outputs);
    assert_eq!(stack.clone(&["rev-parse", "HEAD"]), stack.parent_tip);
    assert_eq!(
        stack.clone(&["diff", "--cached", "--name-only"]),
        "child-2.txt\nchild.txt"
    );
    assert_eq!(run.outputs[1], "No commits of a parent on this branch.\n");

    // The parent gained a commit, which the squash's fetch brings.
    let behind = Stack::new();
    commit(behind.author.path(), "parent-2.txt", "parent 2");
    behind.author(&["push", "origin", "parent"]);
    let run = run_steps(&behind, &steps);
    assert_eq!(run.ended, Ended::ReachedAgent(4), "{:?}", run.outputs);
    assert_eq!(behind.clone(&["rev-parse", "HEAD"]), behind.parent_tip);
    assert_eq!(
        behind.clone(&["diff", "--cached", "--name-only"]),
        "child.txt"
    );

    // Refused, restacked, then squashed.
    let rewritten = Stack::new();
    let amended = rewritten.parent_is_amended();
    assert_eq!(run_steps(&rewritten, &steps).ended, Ended::Aborted(1));
    let restack = steps_in_stack(PipelineKind::Rebase, "parent", "parent", &stacked());
    assert_eq!(run_steps(&rewritten, &restack).ended, Ended::Completed);
    let run = run_steps(&rewritten, &steps);
    assert_eq!(run.ended, Ended::ReachedAgent(4), "{:?}", run.outputs);
    assert_eq!(rewritten.clone(&["rev-parse", "HEAD"]), amended);
    assert_eq!(
        rewritten.clone(&["diff", "--cached", "--name-only"]),
        "child.txt"
    );
}

/// A pipeline that waits in the queue is given the steps of a branch that
/// is stacked on nothing: the queue path holds the branch launch lock and
/// does not read the stack. The steps are built again when it is dequeued.
#[test]
fn a_queued_squash_waits_with_the_unguarded_steps() {
    let (store, branch) = setup_branch_store();
    start_running_note_session(&store, &branch.id);

    let session_id = queue_pipeline(&store, &branch.id, PipelineKind::Squash, None).unwrap();

    let session = store.get_session(&session_id).unwrap().unwrap();
    let labels: Vec<String> = session
        .pipeline
        .unwrap()
        .steps
        .into_iter()
        .map(|step| step.label)
        .collect();
    assert_eq!(
        labels,
        [
            "Fetch latest base",
            "View commit history",
            "Soft reset to merge-base",
            "Write squashed commit message",
        ]
    );
}
