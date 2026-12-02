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
//!
//! It also says what the CLI will not do for it. A project session may not
//! start another project session beside itself in its own project with its
//! own credential: the app refuses that (`web_server::control_scope`,
//! `ScopeKey::ProjectSessionStart`), and the prompt says so ahead of the
//! attempt. The prompt, the refusal, the bundled guide and
//! `stagedctl session start --help` state that one rule, and none of them
//! says a project has a single project session: others can start more.

/// Follows the shared stagedctl paragraph in a project session's prompt.
/// Like that paragraph it names no stagedctl verb: the CLI's own help is the
/// reference, and a verb spelled here would go stale against it.
///
/// The closing sentence leaves stagedctl everything the MCP tools do not
/// cover. The two before it take one thing back out, so that it is not read
/// as an invitation: another project session beside this one in this
/// project, which the app refuses whatever the prompt says.
const PROJECT_SESSION_STAGEDCTL_GUIDANCE: &str = "In this project session the MCP tools above \
remain the way to work in this project's repositories: use `start_repo_session` and its \
follow-up tools for repo work and `add_project_repo` to add a repository, not their stagedctl \
equivalents. A session started through stagedctl has no `repo_session_id` for those tools, and \
a note it writes is not attached to this project note. Do not use stagedctl to start another \
project session in this project: you are a project session here, and the app refuses that \
start when it is made with this session's credential. Start a project session through \
stagedctl only in a project this session created, and only when the task calls for one. \
Otherwise, use stagedctl for what the MCP tools do not cover.";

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

    /// The paragraph does not invite a project session to start another in
    /// its own project. It says not to and that the app refuses it, names a
    /// project the session created as the one place to start one, and only
    /// then leaves stagedctl the rest.
    #[test]
    fn the_project_paragraph_steers_away_from_starting_another_project_session() {
        let own = PROJECT_SESSION_STAGEDCTL_GUIDANCE;
        let refusal = own
            .find("Do not use stagedctl to start another project session in this project")
            .expect("the steer away from another project session beside this one");
        assert!(own.contains(
            "you are a project session here, and the app refuses that start when it is made \
             with this session's credential."
        ));
        // The project may hold other project sessions; the paragraph does
        // not call this one the only one. "beside you started" read first
        // as "beside what you started".
        for implied in ["its project session", "a second one", "beside you"] {
            assert!(!own.contains(implied), "{implied:?} in: {own}");
        }
        let created = own
            .find("only in a project this session created")
            .expect("where a project session may be started");
        let rest = own
            .find("Otherwise, use stagedctl for what the MCP tools do not cover.")
            .expect("the closing sentence, qualified");
        assert!(refusal < created && created < rest, "{own}");
        assert!(own.ends_with("the MCP tools do not cover."));
    }

    /// The bundled guide, which every session's prompt names, says the same
    /// as the paragraph and the scope table: who holds a credential in a
    /// remote project, and where a project session may start another.
    #[test]
    fn the_guide_says_who_holds_a_credential_and_where_a_project_session_starts_one() {
        let guide = include_str!("../../resources/stagedctl/guide.md");
        // One paragraph per line of thought, whatever the wrapping.
        let flat = guide.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "The repo sessions of a remote project run on the project's workspace, where they \
             cannot reach the app, and receive no credential.",
            "in a remote project the project session is the only session that holds one",
            "It cannot start another project session beside itself in its own project with \
             `stagedctl`",
            "It cannot use its own credential to start another project session beside itself \
             in its own project",
            "`stagedctl session start` without `--repo` is refused there (exit 4, `scope_denied`)",
            "The limit is on the caller and not on the project: project sessions started by \
             others may be running there, and a project with more than one is not in a broken \
             state.",
            "A project session should itself start a further project session only in a project \
             it created, and only when the task calls for a coordinator there. That is allowed, \
             and so is everything else in its own project that its credential covers.",
            "A repo session is not held to this limit.",
            "those stay the way to do that work",
        ] {
            assert!(flat.contains(expected), "the guide lacks {expected:?}");
        }
        assert!(
            !flat.contains("with the same reach"),
            "the guide still presents a project session's credential as parity"
        );
        assert!(
            !flat.contains("the project already has its project session"),
            "the guide still reads as if a project has exactly one project session"
        );
        assert!(
            !flat.contains("can start further project sessions there"),
            "the guide still lists who else can start a project session in the project"
        );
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
