//! Which session starts ask for a stagedctl credential, and what they ask
//! for (`control_grant_request`).
//!
//! Every way a session starts or resumes ends in `start_session`, which
//! mints the credential from this request and injects `STAGEDCTL_LOCK`, so
//! a session this returns `None` for has no stagedctl on any path. That was
//! the gap for project sessions — the coordinators that write a project
//! note: the gate refused any config with `mcp_project_id` set, which is
//! every project session, on its first run and on each resume.
//!
//! The configs here are shaped as their construction sites shape them:
//! `start_project_session_for_store` and `launch_resume` for a project
//! session, `start_branch_session` for a repo session.

use super::*;
use crate::control_server::SessionGrantRequest;

const PROJECT: &str = "project-a";

/// A local session in [`PROJECT`] with nothing else set.
fn config(session_id: &str) -> SessionConfig {
    SessionConfig {
        session_id: session_id.to_string(),
        prompt: "prompt".to_string(),
        working_dir: PathBuf::from("/tmp"),
        agent_session_id: None,
        pre_head_sha: None,
        provider: None,
        workspace_name: None,
        extra_env: vec![],
        mcp_project_id: None,
        action_executor: None,
        action_registry: None,
        remote_working_dir: None,
        image_ids: vec![],
        queued_message_id: None,
        acp_config_selection: None,
        branch_id: None,
        project_id: Some(PROJECT.to_string()),
        expose_pikchr_tools: false,
        parent_project_note_id: None,
        background_hold: None,
    }
}

/// A project session's config: local, its project as both the MCP server's
/// and the session's, no branch, and its project note as the parent.
fn project_session(session_id: &str) -> SessionConfig {
    SessionConfig {
        mcp_project_id: Some(PROJECT.to_string()),
        expose_pikchr_tools: true,
        parent_project_note_id: Some("project-note-1".to_string()),
        ..config(session_id)
    }
}

/// The regression: a project session asks for a credential, scoped to its
/// project and naming no branch.
#[test]
fn a_project_session_asks_for_a_credential_scoped_to_its_project() {
    assert_eq!(
        control_grant_request(&project_session("coordinator"), RegistrationEpoch(1)),
        Some(SessionGrantRequest {
            session_id: "coordinator".to_string(),
            epoch: 1,
            project_id: PROJECT.to_string(),
            branch_id: None,
        })
    );
}

/// A follow-up, a resume and an auto-resume each run the session again
/// under the same id (`launch_resume`), with the agent's session to load.
/// Each run asks afresh, under its own registration.
#[test]
fn every_run_of_a_project_session_asks_under_its_own_registration() {
    let resumed = SessionConfig {
        agent_session_id: Some("agent-session-1".to_string()),
        queued_message_id: Some("queued-1".to_string()),
        ..project_session("coordinator")
    };
    let request =
        control_grant_request(&resumed, RegistrationEpoch(7)).expect("a resume asks as well");
    assert_eq!(request.session_id, "coordinator");
    assert_eq!(request.epoch, 7);
    assert_eq!(request.project_id, PROJECT);
    assert_eq!(request.branch_id, None);
}

/// A project session asks for the reach a repo session in its project asks
/// for, and no more: the same project. Only the branch differs, which a
/// grant records and does not scope by.
#[test]
fn a_project_session_asks_for_the_reach_a_repo_session_in_its_project_does() {
    let repo_session = SessionConfig {
        branch_id: Some("branch-a".to_string()),
        ..config("repo")
    };
    let repo = control_grant_request(&repo_session, RegistrationEpoch(1)).unwrap();
    let project =
        control_grant_request(&project_session("coordinator"), RegistrationEpoch(1)).unwrap();
    assert_eq!(repo.project_id, project.project_id);
    assert_eq!(repo.branch_id.as_deref(), Some("branch-a"));
    assert_eq!(project.branch_id, None);
}

/// The sessions still left out: a remote one cannot reach the socket, and
/// one with no project has nothing to confine a grant to.
#[test]
fn remote_and_projectless_sessions_ask_for_nothing() {
    let remote = SessionConfig {
        workspace_name: Some("ws".to_string()),
        branch_id: Some("branch-a".to_string()),
        ..config("remote")
    };
    assert_eq!(control_grant_request(&remote, RegistrationEpoch(1)), None);

    let projectless = SessionConfig {
        project_id: None,
        ..config("bare")
    };
    assert_eq!(
        control_grant_request(&projectless, RegistrationEpoch(1)),
        None
    );
}
