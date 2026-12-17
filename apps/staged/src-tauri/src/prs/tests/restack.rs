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
        let in_stack = steps_in_stack(kind.clone(), "main", "main", &root);
        assert_eq!(steps_json(in_stack, "origin/main"), fixture, "{kind:?}");
    }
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
