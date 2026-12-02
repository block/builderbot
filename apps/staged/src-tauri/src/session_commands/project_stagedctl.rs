//! What a project session is told about `stagedctl`.
//!
//! A project session holds a stagedctl credential like any other local
//! session (see `control_server::session_grant_applies`), so its first
//! prompt carries the same paragraph a repo session's does
//! ([`stagedctl_session_guidance`](super::stagedctl_session_guidance)). It
//! also has MCP tools that overlap the CLI: `start_repo_session` and
//! `add_project_repo`. The tools do more for it than the CLI's equivalents
//! would. A repo session started through them is one the project session
//! can wait on, continue and cancel, and a `child_note` it writes attaches
//! to the project note. So the prompt says which to reach for.

/// Follows the shared stagedctl paragraph in a project session's prompt.
/// Like that paragraph it names no stagedctl verb: the CLI's own help is the
/// reference, and a verb spelled here would go stale against it.
const PROJECT_SESSION_STAGEDCTL_GUIDANCE: &str = "In this project session the MCP tools above \
remain the way to work in this project's repositories: use `start_repo_session` and its \
follow-up tools for repo work and `add_project_repo` to add a repository, not their stagedctl \
equivalents. A session started through stagedctl has no `repo_session_id` for those tools, and \
a note it writes is not attached to this project note. Use stagedctl for what the MCP tools do \
not cover.";

/// A project session's instructions with the stagedctl guidance after them,
/// or unchanged when the session cannot run the CLI (`None`: the control
/// server is down or the sidecar is missing), so it is never told about one.
pub(super) fn with_guidance(action_instructions: String, guidance: Option<&str>) -> String {
    let Some(guidance) = guidance else {
        return action_instructions;
    };
    format!("{action_instructions}{guidance}\n\n{PROJECT_SESSION_STAGEDCTL_GUIDANCE}")
}

#[cfg(test)]
mod tests {
    use super::super::{
        build_project_session_action_instructions_with_pikchr_reference, prepare_resume,
        project_session_prompt, stagedctl_guidance_text,
    };
    use super::*;
    use crate::store::{Project, ProjectNote, Session, Store};
    use std::sync::Arc;

    const GRAMMAR: &str = "https://example.invalid/grammar.md";
    const DRAFT: &str = "/tmp/staged/note-draft.md";

    fn instructions(is_remote: bool) -> String {
        build_project_session_action_instructions_with_pikchr_reference(is_remote, GRAMMAR, DRAFT)
    }

    /// The paragraph a repo session gets, inside the `<action>` block, for a
    /// local and a remote project alike: the project session itself always
    /// runs locally.
    #[test]
    fn a_project_session_prompt_carries_the_stagedctl_guidance() {
        let guidance = stagedctl_guidance_text(Some("/tmp/staged/stagedctl/guide.md"));
        for is_remote in [false, true] {
            let prompt = project_session_prompt(
                &with_guidance(instructions(is_remote), Some(&guidance)),
                "project info",
                "user prompt",
            );

            let action_end = prompt.find("</action>").expect("an action block");
            let guidance_at = prompt.find(guidance.as_str()).expect("the guidance");
            assert!(guidance_at < action_end, "guidance sits inside <action>");
            assert!(prompt.contains("$STAGEDCTL_BIN"));
            assert!(prompt.contains("For the full guide, read: /tmp/staged/stagedctl/guide.md"));
            // Followed by which surface to use for the project's own repos.
            let own_at = prompt
                .find(PROJECT_SESSION_STAGEDCTL_GUIDANCE)
                .expect("the project session's own paragraph");
            assert!(guidance_at < own_at && own_at < action_end);
            assert!(prompt.ends_with("</action>\n\nuser prompt"), "{prompt}");
        }
    }

    /// `None` (control server down, or sidecar missing) leaves no trace of
    /// the CLI in the prompt.
    #[test]
    fn a_project_session_that_cannot_run_stagedctl_is_not_told_about_it() {
        for is_remote in [false, true] {
            let plain = instructions(is_remote);
            assert!(!plain.contains("stagedctl"), "{plain}");
            assert_eq!(with_guidance(plain.clone(), None), plain);
        }
    }

    /// The MCP tools stay first for the project's own repos, and the
    /// paragraph restates no stagedctl verb.
    #[test]
    fn the_project_paragraph_keeps_the_mcp_tools_first_and_names_no_verb() {
        let own = PROJECT_SESSION_STAGEDCTL_GUIDANCE;
        assert!(own.contains("`start_repo_session`"));
        assert!(own.contains("`add_project_repo`"));
        assert!(own.contains("not their stagedctl equivalents"));
        for verb in [
            "stagedctl session",
            "stagedctl project",
            "add-repo",
            "note move",
        ] {
            assert!(!own.contains(verb), "must not restate `{verb}`");
        }
    }

    /// The resume half of the regression: a follow-up, a resume and an
    /// auto-resume all read a project note's session through
    /// `prepare_resume`, and what it hands `launch_resume` must still pass
    /// the credential gate — local, and in the note's project.
    #[tokio::test]
    async fn a_resumed_project_note_session_still_qualifies_for_a_credential() {
        let store = Arc::new(Store::in_memory().unwrap());
        let project = Project::named("alpha");
        store.create_project(&project).unwrap();
        let session = Session::new_running("coordinate", &std::env::temp_dir());
        store.create_session(&session).unwrap();
        let note = ProjectNote::new(&project.id, "", "").with_session(&session.id);
        store.create_project_note(&note).unwrap();

        let plan = prepare_resume(&store, &session, None, None).await.unwrap();

        assert_eq!(plan.mcp_project_id.as_deref(), Some(project.id.as_str()));
        assert_eq!(plan.workspace_name, None, "a project session runs locally");
        assert_eq!(plan.event_branch_id, None);
        // As `launch_resume` fills `SessionConfig::project_id`.
        let config_project_id = plan
            .event_project_id
            .clone()
            .or(plan.mcp_project_id.clone());
        assert_eq!(config_project_id.as_deref(), Some(project.id.as_str()));
        assert!(crate::control_server::session_grant_applies(
            plan.workspace_name.as_deref(),
            config_project_id.as_deref(),
        ));
    }
}
