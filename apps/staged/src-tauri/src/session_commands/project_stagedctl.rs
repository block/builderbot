//! What a project session is told about `stagedctl`.
//!
//! A project session holds a stagedctl credential like any other local
//! session (see `control_server::session_grant_applies`), so its first
//! prompt carries the same paragraph a repo session's does
//! ([`stagedctl_session_guidance`](super::stagedctl_session_guidance)). It
//! also has MCP tools that overlap the CLI: `start_repo_session`,
//! `add_project_repo` and `add_repo_branch`. The tools do more for it than the CLI's equivalents
//! would. A repo session started through them is one the project session
//! can wait on, continue and cancel, and a `child_note` it writes attaches
//! to the project note. So the prompt says which to reach for.

/// Follows the shared stagedctl paragraph in a project session's prompt.
/// Like that paragraph it names no stagedctl verb: the CLI's own help is the
/// reference, and a verb spelled here would go stale against it.
///
/// It is guidance about which surface fits the project's own repositories
/// and no limit on the CLI: the closing sentence leaves stagedctl everything
/// the MCP tools do not cover, a further project session included.
const PROJECT_SESSION_STAGEDCTL_GUIDANCE: &str = "In this project session the MCP tools above \
remain the way to work in this project's repositories: use `start_repo_session` and its \
follow-up tools for repo work, `add_project_repo` to add a repository and `add_repo_branch` to \
add a branch to one, not their stagedctl equivalents. A session started through stagedctl has no `repo_session_id` for those tools, and \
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

/// The runner config a follow-up, a resume or an auto-resume starts
/// `session` with, built the way `launch_resume` builds it: `prepare_resume`
/// reads the plan and the plan makes the config. For tests of what a resumed
/// project session is handed, here and in `session_runner`, so they read the
/// production config and fail when it changes.
#[cfg(test)]
pub(crate) async fn resumed_session_config(
    store: &std::sync::Arc<crate::store::Store>,
    session: &crate::store::Session,
) -> crate::session_runner::SessionConfig {
    use crate::actions::{ActionExecutor, ActionRegistry};
    use std::sync::Arc;

    let plan = super::prepare_resume(store, session, None, None)
        .await
        .expect("a resume plan");
    plan.into_session_config(
        session.id.clone(),
        "follow-up".to_string(),
        Vec::new(),
        None,
        &Arc::new(ActionExecutor::new()),
        &Arc::new(ActionRegistry::new()),
    )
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
        assert!(own.starts_with(
            "In this project session the MCP tools above remain the way to work in this \
             project's repositories"
        ));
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

    /// The paragraph is guidance about which tool fits the project's own
    /// repositories, and it ends there: it leaves stagedctl the rest without
    /// a prohibition, since the app allows a project session whatever it
    /// allows a repo session, in every project.
    #[test]
    fn the_project_paragraph_leaves_stagedctl_the_rest_without_a_prohibition() {
        let own = PROJECT_SESSION_STAGEDCTL_GUIDANCE;
        assert!(own.contains(
            "A session started through stagedctl has no `repo_session_id` for those tools, and \
             a note it writes is not attached to this project note."
        ));
        assert!(own.ends_with("Use stagedctl for what the MCP tools do not cover."));
        for gone in ["Do not", "refuses", "only in a project", "Otherwise"] {
            assert!(!own.contains(gone), "{gone:?} in: {own}");
        }
    }

    /// The bundled guide, which every session's prompt names, says the same
    /// as the paragraph and the scope table: who holds a credential in a
    /// remote project, which tools fit the project's own repositories, and
    /// that a project session may start further project sessions, which are
    /// not queued.
    #[test]
    fn the_guide_says_who_holds_a_credential_and_that_a_project_session_may_start_one() {
        let guide = include_str!("../../resources/stagedctl/guide.md");
        // One paragraph per line of thought, whatever the wrapping.
        let flat = guide.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "The repo sessions of a remote project run on the project's workspace, where they \
             cannot reach the app, and receive no credential.",
            "in a remote project the project session is the only session that holds one",
            "those stay the way to do that work",
            "its note can attach to the project note. Use `stagedctl` there for what those \
             tools do not cover.",
            "A project session's credential is held to this boundary and to nothing narrower.",
            "It may start further project sessions (`stagedctl session start` without `--repo`) \
             in any project, as a repo session's credential may.",
            "Project sessions are not queued, so each one started runs at once, alongside any \
             already running.",
        ] {
            assert!(flat.contains(expected), "the guide lacks {expected:?}");
        }
        assert!(
            !flat.contains("with the same reach"),
            "the guide still presents a project session's credential as parity"
        );
        // The limit on a project session starting another in its own project
        // is gone, in every wording the guide gave it.
        for gone in [
            "It cannot start another project session",
            "It cannot use its own credential",
            "is refused there",
            "has one more limit",
            "should itself start a further project session only",
            "not held to this limit",
        ] {
            assert!(!flat.contains(gone), "the guide still says {gone:?}");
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
        // The project `launch_resume` and `reattach_session_config` put in
        // `SessionConfig::project_id`, read where they read it.
        let config_project_id = plan.config_project_id();
        assert_eq!(config_project_id.as_deref(), Some(project.id.as_str()));
        assert!(crate::control_server::session_grant_applies(
            plan.workspace_name.as_deref(),
            config_project_id.as_deref(),
        ));

        // And the config the plan makes carries that project to the gate.
        let config = resumed_session_config(&store, &session).await;
        assert_eq!(config.project_id, config_project_id);
        assert_eq!(config.mcp_project_id, config_project_id);
        assert_eq!(config.workspace_name, None);
        assert_eq!(config.branch_id, None);
        assert!(config.action_executor.is_some() && config.action_registry.is_some());
    }

    /// The project comes from the project note alone when the plan names no
    /// event project, and a session with neither has none, so the helper is
    /// the one place a resumed config's project is decided.
    #[tokio::test]
    async fn a_resume_plans_project_falls_back_to_the_project_notes() {
        let store = Arc::new(Store::in_memory().unwrap());
        let project = Project::named("alpha");
        store.create_project(&project).unwrap();
        let session = Session::new_running("coordinate", &std::env::temp_dir());
        store.create_session(&session).unwrap();
        let note = ProjectNote::new(&project.id, "", "").with_session(&session.id);
        store.create_project_note(&note).unwrap();

        let mut plan = prepare_resume(&store, &session, None, None).await.unwrap();
        plan.event_project_id = None;
        assert_eq!(
            plan.config_project_id().as_deref(),
            Some(project.id.as_str())
        );
        plan.mcp_project_id = None;
        assert_eq!(plan.config_project_id(), None);

        let bare = Session::new_running("bare", &std::env::temp_dir());
        store.create_session(&bare).unwrap();
        let plan = prepare_resume(&store, &bare, None, None).await.unwrap();
        assert_eq!(plan.config_project_id(), None);
    }
}
