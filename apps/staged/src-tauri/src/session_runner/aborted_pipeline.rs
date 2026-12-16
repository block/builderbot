//! How a pipeline that aborted ends.

use super::{aborted_pipeline_error, PipelineConfig};
use crate::store::{SessionStatus, Store};

/// The status and error an aborted pipeline's session ends with.
///
/// Nothing is taken from the timeline here. A rebase or a squash has a
/// pending commit, which is its row on the branch card. A pipeline that was
/// stopped, or that finished with nothing to show, takes that row with it
/// (`resolve_pipeline_artifacts_without_ai`). One that aborted keeps it: the
/// session ends in `error`, so the row becomes a failed row with the reason,
/// like the row of a session whose agent failed. The user deletes it, as
/// they do that one. Each refused squash leaves a row of its own, and a
/// squash that later completes removes none of them: which rows are an
/// earlier refusal of the same request is not stored, and a row is the
/// only place its reason is shown.
///
/// The one abort a rebase or a squash has is the squash's guard, which
/// refuses a branch that carries its parent's commits
/// (`git::carried_parent_guard_command`). With the row removed, nothing on
/// the card said why nothing was squashed, and a client that showed a
/// placeholder for the session was never given a row to replace it with.
///
/// A push that aborted completes with no error, and it and a pull have no
/// row (`aborted_pipeline_error`).
pub(super) fn aborted_pipeline_ending(
    config: &PipelineConfig,
    store: &Store,
    step_index: usize,
) -> (SessionStatus, Option<String>) {
    let error = aborted_pipeline_error(config, store, step_index);
    let status = if error.is_some() {
        SessionStatus::Error
    } else {
        SessionStatus::Completed
    };
    (status, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        Branch, Commit, CompletionReason, FailureStrategy, PipelineExecution, PipelineKind,
        PipelineStep, Project, Session, StepStatus,
    };
    use std::path::{Path, PathBuf};

    fn command_step(label: &str, on_failure: FailureStrategy) -> PipelineStep {
        PipelineStep::Command {
            label: label.to_string(),
            command: "true".to_string(),
            on_failure,
        }
    }

    /// A branch with a running pipeline session of `kind`, whose step
    /// `failed` is recorded as failed with `output`, and the pending commit
    /// `insert_running_commit_pipeline_session` writes with it: what the
    /// store holds when `run_pipeline` returns `Aborted`.
    fn aborted_commit_pipeline(
        kind: PipelineKind,
        steps: &[PipelineStep],
        failed: usize,
        output: &str,
    ) -> (Store, PipelineConfig, Commit) {
        let store = Store::in_memory().unwrap();
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();

        let mut pipeline = PipelineExecution::from_steps(steps).with_kind(kind);
        pipeline.steps[failed].status = StepStatus::Failed;
        pipeline.steps[failed].output = Some(output.to_string());
        let mut session =
            Session::new_running("Squash commits", Path::new("/tmp")).with_branch(&branch.id);
        session.pipeline = Some(pipeline.clone());
        store.create_session(&session).unwrap();
        let commit = Commit::new_pending(&branch.id).with_session(&session.id);
        store.create_commit(&commit).unwrap();

        let config = PipelineConfig {
            session_id: session.id,
            prompt: "Squash commits".to_string(),
            steps: steps.to_vec(),
            pipeline,
            working_dir: PathBuf::from("/tmp"),
            pre_head_sha: None,
            provider: None,
            workspace_name: None,
            remote_working_dir: None,
            branch_id: Some(branch.id),
            project_id: Some(project.id),
        };
        (store, config, commit)
    }

    /// A squash its guard refused ends in `error` with the guard's words,
    /// and its row is still on the branch: a pending commit of a session
    /// that failed, which the timeline shows as a failed row with that
    /// error. The row used to be deleted here, so the card had nothing to
    /// say why and a placeholder for the session was never replaced.
    #[test]
    fn a_squash_its_guard_refused_keeps_its_row_with_the_reason() {
        let steps = vec![
            command_step(
                "Fetch latest base",
                FailureStrategy::HandoffToAi {
                    prompt_template: String::new(),
                },
            ),
            command_step(
                "Check for a parent's commits",
                FailureStrategy::Abort { marker: None },
            ),
        ];
        let refusal = format!(
            "{}: 1 commit(s) up to abc1234 on this branch belong to its parent.\n",
            crate::git::RESTACK_FIRST
        );
        let (store, config, commit) =
            aborted_commit_pipeline(PipelineKind::Squash, &steps, 1, &refusal);

        let (status, error) = aborted_pipeline_ending(&config, &store, 1);
        assert_eq!(status, SessionStatus::Error);
        // The write the runner makes with the answer.
        assert!(store
            .transition_from_running(
                &config.session_id,
                status,
                error.as_deref(),
                Some(&CompletionReason::TurnComplete),
            )
            .unwrap());

        // What the timeline builds its pending rows from.
        let rows = store.list_commits_for_branch(&commit.branch_id).unwrap();
        assert_eq!(rows.len(), 1, "the session's row is gone");
        assert_eq!(rows[0].id, commit.id);
        assert_eq!(rows[0].sha, None);
        let resolved = store.resolve_session_status(rows[0].session_id.as_deref());
        assert_eq!(resolved.status.as_deref(), Some("error"));
        // Not a resumable reason: nothing was left half done.
        assert_eq!(resolved.completion_reason.as_deref(), Some("turn_complete"));
        assert_eq!(
            resolved.error_message.as_deref(),
            Some(
                "Check for a parent's commits failed:\n\nRestack first: 1 commit(s) up to abc1234 on this branch belong to its parent."
            )
        );
    }

    /// A push that aborted (origin rejected it) completes, so the frontend
    /// can offer a force push, as before.
    #[test]
    fn an_aborted_push_still_completes() {
        let steps = vec![command_step(
            "Push to remote",
            FailureStrategy::Abort { marker: None },
        )];
        let (store, config, _commit) = aborted_commit_pipeline(
            PipelineKind::Push,
            &steps,
            0,
            "! [rejected] feature -> feature (non-fast-forward)",
        );

        assert_eq!(
            aborted_pipeline_ending(&config, &store, 0),
            (SessionStatus::Completed, None)
        );
    }

    /// `start_pipeline_session` takes the app's own handle and cannot be run
    /// in a test, so its `Aborted` arm is held to this by its source: it
    /// ends the session with `aborted_pipeline_ending` and does not resolve
    /// the pipeline's artifacts, which is what deleted the row.
    #[test]
    fn the_aborted_arm_ends_the_session_without_removing_its_row() {
        let source = include_str!("../session_runner.rs");
        let start = source
            .find("            PipelineOutcome::Aborted { step_index } => {")
            .expect("the Aborted arm");
        let arm = &source[start..];
        let arm = &arm[..arm
            .find("            PipelineOutcome::Cancelled => {")
            .expect("the Cancelled arm follows")];

        assert_eq!(
            arm.matches("aborted_pipeline::aborted_pipeline_ending(")
                .count(),
            1
        );
        assert!(
            !arm.contains("resolve_pipeline_artifacts_without_ai("),
            "an aborted pipeline keeps its row"
        );
    }
}
