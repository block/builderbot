//! Which session starts ask for a stagedctl credential, what they ask for
//! (`control_grant_request`), and what the agent is handed for it.
//!
//! Every way a session starts or resumes ends in `start_session`, which
//! mints the credential from this request and injects `STAGEDCTL_LOCK`, so
//! a session this returns `None` for has no stagedctl on any path. That was
//! the gap for project sessions — the coordinators that write a project
//! note: the gate refused any config with `mcp_project_id` set, which is
//! every project session, on its first run and on each resume.
//!
//! A project session's configs here are not copies. The first run's comes
//! from `session_commands::project_session_config`, which
//! `start_project_session_for_store` starts the session with, and a
//! resume's from `prepare_resume` and the plan's `into_session_config`,
//! which is what `launch_resume` starts it with. A change at either site
//! that costs the session its credential fails here. The repo, remote and
//! projectless configs are spelled out, since only the three fields the
//! gate reads matter for them.

use super::*;
use crate::control_server::{
    mint_session_lease_in, stagedctl_env_with, Access, Actor, AuthorizationFailure, ControlGrant,
    ControlGrants, Scope, SessionGrantRequest, STAGEDCTL_BIN_ENV, STAGEDCTL_LOCK_ENV,
};
use crate::session_commands::project_session_config;
use crate::session_commands::project_stagedctl::resumed_session_config;
use crate::store::{Project, ProjectNote, Session};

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
        commit_dir: None,
        integration: None,
    }
}

/// The config a project session's first run starts with, from the site that
/// builds it.
fn first_run(session_id: &str, project_id: &str, project_note_id: &str) -> SessionConfig {
    project_session_config(
        session_id,
        "prompt".to_string(),
        PathBuf::from("/tmp"),
        None,
        project_id,
        project_note_id,
        vec![],
        None,
        &Arc::new(ActionExecutor::new()),
        &Arc::new(ActionRegistry::new()),
    )
}

/// A project session of [`PROJECT`] on its first run.
fn project_session(session_id: &str) -> SessionConfig {
    first_run(session_id, PROJECT, "project-note-1")
}

/// A project session as the store holds one after its first run: the
/// project, the session row and the project note that names it, which is
/// all a resume has to find its project by.
struct StoredProjectSession {
    store: Arc<Store>,
    project: Project,
    session: Session,
    note: ProjectNote,
}

fn stored_project_session() -> StoredProjectSession {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = Project::named("alpha");
    store.create_project(&project).unwrap();
    let session = Session::new_running("coordinate", &std::env::temp_dir());
    store.create_session(&session).unwrap();
    let note = ProjectNote::new(&project.id, "", "").with_session(&session.id);
    store.create_project_note(&note).unwrap();
    StoredProjectSession {
        store,
        project,
        session,
        note,
    }
}

/// The value `env` gives `name`, which must be there exactly once.
fn var<'a>(env: &'a [(String, String)], name: &str) -> &'a str {
    let mut values = env.iter().filter(|(n, _)| n == name).map(|(_, v)| v);
    let value = values
        .next()
        .unwrap_or_else(|| panic!("{name} is missing from {env:?}"));
    assert!(values.next().is_none(), "{name} is set twice in {env:?}");
    value
}

/// The regression: a project session asks for a credential, naming its
/// project and no branch. The project is the session's own and does not
/// bound the grant.
#[test]
fn a_project_session_asks_for_a_credential_naming_its_project() {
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
/// under the same id (`launch_resume`), from what the store holds: the
/// project is found through the project note. Each run asks afresh, under
/// its own registration.
#[tokio::test]
async fn every_run_of_a_project_session_asks_under_its_own_registration() {
    let stored = stored_project_session();
    let resumed = resumed_session_config(&stored.store, &stored.session).await;
    assert_eq!(resumed.workspace_name, None, "a resume runs locally too");

    for epoch in [2, 7] {
        assert_eq!(
            control_grant_request(&resumed, RegistrationEpoch(epoch)),
            Some(SessionGrantRequest {
                session_id: stored.session.id.clone(),
                epoch,
                project_id: stored.project.id.clone(),
                branch_id: None,
            }),
            "a resume asks as well"
        );
    }
}

/// The whole way to the agent, for the first run and for a resume: the
/// config its construction site builds, the request the runner makes of it,
/// the lease minted for that request, and the variables the driver is
/// handed. The agent gets `STAGEDCTL_LOCK` naming a credential file that
/// exists and holds a token for the session's grant, and `STAGEDCTL_BIN`.
/// Both go with the run: the file is removed and the token refused once the
/// lease drops.
///
/// The control server's state is given here, not read from the running
/// app: the grants registry, an instance directory and the sidecar's path
/// are what `mint_session_lease` and `stagedctl_env` read from it.
#[tokio::test]
async fn a_project_sessions_agent_is_handed_its_credential_on_every_run() {
    let stored = stored_project_session();
    let (_root, instance_dir, transport) = crate::control_server::test_instance();
    let grants = ControlGrants::default();
    let sidecar = PathBuf::from("/Applications/Staged.app/Contents/MacOS/stagedctl");

    let runs = [
        (
            "the first run",
            first_run(&stored.session.id, &stored.project.id, &stored.note.id),
            1,
        ),
        (
            "a resume",
            resumed_session_config(&stored.store, &stored.session).await,
            2,
        ),
    ];
    for (run, config, epoch) in runs {
        let request = control_grant_request(&config, RegistrationEpoch(epoch))
            .unwrap_or_else(|| panic!("{run} asks for a credential"));
        let lease = mint_session_lease_in(&grants, &instance_dir, &transport, 1, request)
            .unwrap_or_else(|| panic!("{run} is handed a credential"));

        // The user's own variables for this agent, one of which would point
        // stagedctl at another credential.
        let agent_env = vec![
            ("EDITOR".to_string(), "vi".to_string()),
            (STAGEDCTL_LOCK_ENV.to_string(), "/elsewhere".to_string()),
        ];
        let env = agent_extra_env(
            &config,
            agent_env,
            stagedctl_env_with(Some(&lease), Some(&sidecar)),
        );

        assert_eq!(var(&env, "EDITOR"), "vi", "{run}");
        assert_eq!(
            var(&env, STAGEDCTL_BIN_ENV),
            sidecar.display().to_string(),
            "{run}"
        );
        let lock = PathBuf::from(var(&env, STAGEDCTL_LOCK_ENV));
        assert_eq!(
            lock,
            instance_dir
                .join("sessions")
                .join(format!("{}-{epoch}.json", stored.session.id)),
            "{run}: the session's own file, under this instance"
        );
        assert!(lock.is_file(), "{run}: the credential file exists");

        // The file is the credential: its token stands for this run's grant.
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&lock).unwrap()).unwrap();
        let token = file["token"].as_str().expect("a token").to_string();
        assert_eq!(
            grants.authorize(&token),
            Ok(ControlGrant {
                actor: Actor::Session {
                    session_id: stored.session.id.clone(),
                    epoch,
                },
                // Every project, not only `stored.project`.
                scope: Scope::AllProjects,
                branch_id: None,
                access: Access::ReadWrite,
            }),
            "{run}"
        );

        drop(lease);
        assert!(!lock.exists(), "{run}: the file is removed with the lease");
        assert_eq!(
            grants.authorize(&token),
            Err(AuthorizationFailure::Revoked),
            "{run}"
        );
    }
    assert_eq!(grants.live_count(), 0);
}

/// A session that holds no lease is handed nothing: a remote repo session,
/// here, which is every repo session of a remote project.
#[test]
fn a_session_without_a_lease_is_handed_no_stagedctl_variables() {
    let remote = SessionConfig {
        workspace_name: Some("ws".to_string()),
        branch_id: Some("branch-a".to_string()),
        extra_env: vec![("GIT_AUTHOR_NAME".to_string(), "A".to_string())],
        ..config("remote")
    };
    assert_eq!(control_grant_request(&remote, RegistrationEpoch(1)), None);
    let sidecar = PathBuf::from("/Applications/Staged.app/Contents/MacOS/stagedctl");
    let env = agent_extra_env(&remote, vec![], stagedctl_env_with(None, Some(&sidecar)));
    assert_eq!(
        env,
        vec![("GIT_AUTHOR_NAME".to_string(), "A".to_string())],
        "only what the session itself asks for"
    );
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
/// one with no project gets none, as before a grant reached every project.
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
