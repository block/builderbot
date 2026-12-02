//! Tests for which runs are given access to a second directory, and what
//! the access is.

use std::path::PathBuf;

use super::*;
use crate::session_runner::integration::IntegrationTurn;

/// A run's config: an integration turn's when it is given one, and any
/// other run's without.
fn config(integration: Option<IntegrationTurn>) -> SessionConfig {
    SessionConfig {
        session_id: "session-1".to_string(),
        prompt: "land it".to_string(),
        working_dir: PathBuf::from("/projects/p/independent/session-1"),
        agent_session_id: Some("agent-1".to_string()),
        pre_head_sha: None,
        provider: Some("claude".to_string()),
        workspace_name: None,
        extra_env: Vec::new(),
        mcp_project_id: None,
        action_executor: None,
        action_registry: None,
        remote_working_dir: None,
        image_ids: Vec::new(),
        queued_message_id: None,
        acp_config_selection: None,
        branch_id: Some("branch-1".to_string()),
        project_id: Some("project-1".to_string()),
        expose_pikchr_tools: false,
        parent_project_note_id: None,
        background_hold: None,
        commit_dir: None,
        integration,
    }
}

fn integration_directories() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/projects/p/widget"),
        PathBuf::from("/repos/acme/widget/.git"),
    ]
}

/// The run that lands a session on the branch whose worktree and git
/// directory are [`integration_directories`].
fn integration_run() -> SessionConfig {
    let [main_worktree, git_dir]: [PathBuf; 2] = integration_directories().try_into().unwrap();
    config(Some(IntegrationTurn::for_test(main_worktree, git_dir)))
}

#[test]
fn a_run_that_stays_in_its_working_directory_is_given_nothing() {
    for provider in [Some("claude"), Some("codex"), Some("goose"), None] {
        assert_eq!(access_for(&config(None), provider), None);
    }
}

#[test]
fn an_integration_turn_is_given_its_directories_and_its_harness_mode() {
    for provider in ["claude", "codex", "goose", "amp", "pi"] {
        let access = access_for(&integration_run(), Some(provider))
            .expect("the run writes in a second directory");
        assert_eq!(access.directories, integration_directories());
        assert_eq!(
            access.session_mode,
            acp_client::integration_session_mode(provider),
            "{provider}"
        );
    }
}

/// A run whose provider was never resolved still names its directories;
/// only the mode, which is a harness's own, is left alone.
#[test]
fn a_run_with_no_provider_is_given_the_directories_and_no_mode() {
    let access =
        access_for(&integration_run(), None).expect("the run writes in a second directory");
    assert_eq!(access.directories, integration_directories());
    assert_eq!(access.session_mode, None);
}

/// The directories are this machine's, and a remote driver already carries
/// the mode its workstation agent runs in, which must not be replaced.
#[test]
fn a_remote_run_is_given_nothing() {
    let mut remote = integration_run();
    remote.workspace_name = Some("workstation".to_string());

    assert_eq!(access_for(&remote, Some("claude")), None);
}

/// The grant is the run's alone: it is made where the run's driver is
/// built, from the run's own config, and nowhere else.
#[test]
fn the_runner_grants_access_from_the_run_config_only() {
    let runner = include_str!("../../session_runner.rs");
    assert_eq!(
        runner.matches("second_directory::access_for(").count(),
        1,
        "one place decides a run's access to a second directory"
    );
    assert_eq!(
        runner.matches(".with_additional_directories(").count(),
        0,
        "the runner sets additional directories only through `second_directory`"
    );
    assert_eq!(
        runner.matches(".with_unattended_session_mode(").count(),
        0,
        "the runner sets a local session mode only through `second_directory`"
    );
}
