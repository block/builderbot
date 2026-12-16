//! A session that pushed its branch has the branches stacked on it read
//! again.
//!
//! [`run_completion_side_effects`] takes the app's own handle, so it cannot
//! be run here. Its three steps can: the decision it makes of a completed
//! session ([`pending_completion_effect`]), whether that moved the branch
//! on origin ([`moved_branch_on_origin`]), and the announcement
//! (`stack::moved_on_origin`). They are run in its order on real session
//! rows, with the store's change feed standing where the clients are, and
//! one test of the source holds the function to that order.

use tokio::sync::broadcast::Receiver;

use super::*;
use crate::stack::moved_on_origin::announce_branches_stacked_on;
use crate::store::{Branch, PipelineStepStatus, StepType, StoreChange};
use crate::test_utils::stack_project::StackProject;

/// `main` <- `feat-a` <- `feat-b`, in a store with a change feed.
struct Stack {
    project: StackProject,
    changes: Receiver<StoreChange>,
    parent: Branch,
    child: Branch,
}

fn stack() -> Stack {
    let (tx, changes) = tokio::sync::broadcast::channel(64);
    let store = Store::in_memory().unwrap().with_change_sender(tx);
    let project = StackProject::with_store(store);
    let parent = project.branch("feat-a", "origin/main");
    let child = project.branch("feat-b", "origin/feat-a");
    let mut stack = Stack {
        project,
        changes,
        parent,
        child,
    };
    stack.read_again();
    stack
}

impl Stack {
    /// The ids of the branches clients were told to read again since the
    /// last call.
    fn read_again(&mut self) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(change) = self.changes.try_recv() {
            if let StoreChange::Branch { branch_id, .. } = change {
                ids.push(branch_id);
            }
        }
        ids
    }

    /// A pipeline session on `feat-a` that ran `prompt`'s pipeline, whose
    /// one step ended in `status` with `output`.
    fn session(&self, prompt: &str, status: StepStatus, output: &str) -> Session {
        let mut session =
            Session::new_running(prompt, std::path::Path::new("/tmp")).with_branch(&self.parent.id);
        session.pipeline = Some(PipelineExecution {
            kind: None,
            rebase_target: None,
            push_force: false,
            push_no_verify: false,
            depends_on_session_id: None,
            steps: vec![PipelineStepStatus {
                label: "step".to_string(),
                step_type: StepType::Command,
                status,
                output: Some(output.to_string()),
                error: None,
                started_at: None,
                completed_at: None,
            }],
            current_step: 0,
            completed_without_ai: true,
        });
        session
    }

    /// What `run_completion_side_effects` does for `session` reaching
    /// `status`, less the events it sends through the app handle. Returns
    /// the branches clients are told to read again.
    fn complete(&mut self, session: &Session, status: &str) -> Vec<String> {
        let branch_id = session.branch_id.as_deref().unwrap();
        if status != "completed" {
            if pushed_before_ending(session) {
                announce_branches_stacked_on(&self.project.store, branch_id);
            }
        } else if let Some((_, effect)) = pending_completion_effect(session, status, Vec::new) {
            if moved_branch_on_origin(&effect) {
                announce_branches_stacked_on(&self.project.store, branch_id);
            }
        }
        self.read_again()
    }

    /// A Create PR session on `feat-a` as its row is when the agent it
    /// handed the pull request to is running: the push step ended in
    /// `push`, and the handoff step after it has started.
    fn create_pr_session(&self, push: StepStatus) -> Session {
        let steps = crate::prs::create_pr_steps_for_test("feat-a", "main");
        let mut pipeline = PipelineExecution::from_steps(&steps);
        let pushes = pipeline
            .steps
            .iter()
            .position(|step| step.label == crate::prs::PUSH_STEP_LABEL)
            .expect("Create PR has a push step");
        for step in &mut pipeline.steps[..pushes] {
            step.status = StepStatus::Succeeded;
        }
        pipeline.steps[pushes].status = push;
        assert_eq!(pipeline.steps[pushes + 1].step_type, StepType::AiHandoff);
        pipeline.steps[pushes + 1].status = StepStatus::Running;
        pipeline.current_step = pushes + 1;

        let mut session = Session::new_running(CREATE_PR, std::path::Path::new("/tmp"))
            .with_branch(&self.parent.id);
        session.pipeline = Some(pipeline);
        session
    }
}

const PUSH: &str = "Push the current branch to the remote";
const FORCE_PUSH: &str = "Force push the current branch to the remote";
const CREATE_PR: &str = "Create a pull request for the current branch";

/// Every pipeline that pushes: Push, Force Push (which is also what a
/// rebase or a restack queues behind itself, and what "Restack children"
/// queues for each branch), and Create PR, with a pull request named in its
/// output or without. Each has the branch stacked on the pushed one read
/// again.
#[test]
fn a_completed_push_of_the_parent_has_the_child_read_again() {
    for (prompt, output) in [
        (PUSH, "pushed"),
        (FORCE_PUSH, "pushed"),
        (CREATE_PR, "https://github.com/acme/widgets/pull/12"),
        (CREATE_PR, "pushed"),
    ] {
        let mut stack = stack();
        let session = stack.session(prompt, StepStatus::Succeeded, output);

        let read_again = stack.complete(&session, "completed");

        assert_eq!(read_again, vec![stack.child.id.clone()], "{prompt}");
    }
}

/// The fifth review's warning. Create PR pushes and then hands the pull
/// request to an agent. When that agent fails, or the session is stopped
/// during the handoff, the session does not complete, but origin has
/// moved: the branch stacked on it is read again all the same. The steps
/// are the ones Create PR builds, so a renamed push step fails this.
#[test]
fn a_create_pr_that_pushed_and_then_did_not_complete_has_the_child_read_again() {
    for status in ["error", "cancelled"] {
        let mut stack = stack();
        let session = stack.create_pr_session(StepStatus::Succeeded);

        let read_again = stack.complete(&session, status);

        assert_eq!(read_again, vec![stack.child.id.clone()], "{status}");
    }
}

/// A push step that failed left origin as it was. The agent it was handed
/// to may have pushed before the session ended, but that is not known, so
/// nothing is read again.
#[test]
fn a_create_pr_whose_push_failed_and_then_did_not_complete_has_nothing_read_again() {
    for status in ["error", "cancelled"] {
        let mut stack = stack();
        let session = stack.create_pr_session(StepStatus::Failed);

        assert_eq!(
            stack.complete(&session, status),
            Vec::<String>::new(),
            "{status}"
        );
    }
}

/// A push that origin rejected moved nothing, and neither did a session
/// that ended in an error or was cancelled with no push step that went
/// through.
#[test]
fn a_push_that_did_not_go_through_has_nothing_read_again() {
    let mut stack = stack();
    let rejected = stack.session(
        PUSH,
        StepStatus::Failed,
        "! [rejected] feat-a -> feat-a (non-fast-forward)",
    );
    assert_eq!(
        pending_completion_effect(&rejected, "completed", Vec::new).map(|(_, effect)| effect),
        Some(CompletionEffect::PushCompleted {
            outcome: PushOutcome::RejectedNonFastForward
        }),
        "the fixture is a rejected push"
    );
    assert_eq!(stack.complete(&rejected, "completed"), Vec::<String>::new());

    let pushed = stack.session(PUSH, StepStatus::Succeeded, "pushed");
    for status in ["error", "cancelled"] {
        assert_eq!(
            stack.complete(&pushed, status),
            Vec::<String>::new(),
            "{status}"
        );
    }
}

/// A session that is no push or pull request pipeline (a commit, a note, a
/// rebase on its own) moves nothing on origin.
#[test]
fn a_session_that_pushes_nothing_has_nothing_read_again() {
    let mut stack = stack();
    let rebase = stack.session("Rebase the current branch", StepStatus::Succeeded, "ok");

    assert_eq!(stack.complete(&rebase, "completed"), Vec::<String>::new());
}

/// Which outcomes count as a move.
#[test]
fn a_push_or_a_pull_request_moves_the_branch_and_a_rejection_does_not() {
    assert!(moved_branch_on_origin(&CompletionEffect::PushCompleted {
        outcome: PushOutcome::Succeeded
    }));
    assert!(!moved_branch_on_origin(&CompletionEffect::PushCompleted {
        outcome: PushOutcome::RejectedNonFastForward
    }));
    assert!(moved_branch_on_origin(&CompletionEffect::PrCreated {
        pr_url: "https://github.com/acme/widgets/pull/12".to_string(),
        pr_number: 12,
    }));
    assert!(moved_branch_on_origin(&CompletionEffect::PrUrlMissing));
}

/// The function the session runner calls makes the same three steps, in
/// that order, and hands the announcement to the blocking pool: it reads
/// the store and can run git, and the caller may be a runtime worker.
#[test]
fn the_completion_side_effects_announce_a_moved_branch_off_the_runtime() {
    let source = include_str!("../session_completion.rs");
    let body_of = |signature: &str| {
        let from = source
            .find(signature)
            .unwrap_or_else(|| panic!("no {signature}"));
        &source[from..from + source[from..].find("\n}\n").expect("its end")]
    };

    let effects = body_of("pub fn run_completion_side_effects(");
    // A session that did not complete is asked whether it had pushed, and
    // returns before anything that is for a completed one.
    let not_completed = effects
        .find("if status != \"completed\" {")
        .expect("the gate");
    let pushed_before = effects
        .find("refresh_after_push_before_ending(store, session_id, branch_id);\n        return;")
        .expect("the refresh for a session that did not complete");
    let decided = effects
        .find("pending_completion_effect(")
        .expect("the decision");
    let moved = effects
        .find("moved_branch_on_origin(&effect)")
        .expect("whether the branch moved");
    let events = effects.find("match effect {").expect("the events");
    let refreshed = effects
        .find("refresh_branches_stacked_on(store, branch_id)")
        .expect("the refresh");
    assert!(not_completed < pushed_before && pushed_before < decided);
    assert!(decided < moved && moved < events && events < refreshed);

    let before_ending = body_of("fn refresh_after_push_before_ending(");
    let asked = before_ending
        .find("pushed_before_ending(&session)")
        .expect("whether it had pushed");
    let refreshed = before_ending
        .find("refresh_branches_stacked_on(store, branch_id)")
        .expect("the refresh");
    assert!(asked < refreshed);

    let refresh = body_of("fn refresh_branches_stacked_on(");
    let pool = refresh
        .find("tauri::async_runtime::spawn_blocking(")
        .expect("the blocking pool");
    let announced = refresh
        .find("announce_branches_stacked_on(&store, &branch_id)")
        .expect("the announcement");
    assert!(pool < announced);
}
