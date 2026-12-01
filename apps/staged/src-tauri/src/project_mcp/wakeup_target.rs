//! Repo-session handles as the wake-up service stores and reports them.
//!
//! A wake-up (`crate::session_wakeups`) keeps each session it waits on as a
//! [`WakeupTarget`]: the decoded form of the handle `start_repo_session`
//! returned. The handle's encoding and the state names an agent sees belong
//! to this server, so the conversions are here, and the wake-up message
//! hands the agent the same handle and the same vocabulary the tools use.

use crate::store::{SessionStatus, WakeupArtifactKind, WakeupTarget};

use super::{ProjectToolsHandler, RepoArtifactKind};

/// The handle `start_repo_session` returned for `target`.
pub(crate) fn handle_for_target(target: &WakeupTarget) -> Result<String, String> {
    let artifact_kind = match target.artifact_kind {
        WakeupArtifactKind::Note => RepoArtifactKind::Note,
        WakeupArtifactKind::Commit => RepoArtifactKind::Commit,
        WakeupArtifactKind::Review => RepoArtifactKind::Review,
    };
    ProjectToolsHandler::encode_repo_session_handle(
        &target.session_id,
        artifact_kind,
        &target.artifact_id,
    )
}

/// The session a handle names, as a wake-up stores it.
// Called by the tool that arms a wake-up, which a later change adds.
#[allow(dead_code)]
pub(crate) fn target_for_handle(repo_session_id: &str) -> Result<WakeupTarget, String> {
    let handle = ProjectToolsHandler::decode_repo_session_handle(repo_session_id)?;
    Ok(WakeupTarget {
        session_id: handle.session_id,
        artifact_kind: match handle.artifact_kind {
            RepoArtifactKind::Note => WakeupArtifactKind::Note,
            RepoArtifactKind::Commit => WakeupArtifactKind::Commit,
            RepoArtifactKind::Review => WakeupArtifactKind::Review,
        },
        artifact_id: handle.artifact_id,
    })
}

/// A session status as the repo-session tools name it (`failed` for
/// `error`).
pub(crate) fn state_name(status: SessionStatus) -> &'static str {
    ProjectToolsHandler::session_state(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_round_trips_through_its_handle() {
        for artifact_kind in [
            WakeupArtifactKind::Note,
            WakeupArtifactKind::Commit,
            WakeupArtifactKind::Review,
        ] {
            let target = WakeupTarget {
                session_id: "session-1".to_string(),
                artifact_kind,
                artifact_id: "artifact-1".to_string(),
            };
            let handle = handle_for_target(&target).unwrap();
            assert!(handle.starts_with("repo_session_"), "{handle}");
            assert_eq!(target_for_handle(&handle).unwrap(), target);
        }
    }

    #[test]
    fn a_stored_target_reads_back_as_the_handle_json() {
        // The table holds targets as JSON; the handle is base64 of the same
        // three fields, so a stored target and a decoded handle agree.
        let target = target_for_handle(
            &ProjectToolsHandler::encode_repo_session_handle(
                "session-1",
                RepoArtifactKind::Commit,
                "commit-1",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&target).unwrap(),
            serde_json::json!({
                "session_id": "session-1",
                "artifact_kind": "commit",
                "artifact_id": "commit-1",
            })
        );
    }

    #[test]
    fn an_error_status_is_named_failed() {
        assert_eq!(state_name(SessionStatus::Error), "failed");
        assert_eq!(state_name(SessionStatus::Paused), "paused");
    }
}
