//! Fast-forward pull: the immediate marker session, queueing, and the steps.

use super::*;

/// The stale-lock reproduction. In web mode the request future owns the
/// pull: hyper drops it the moment the client goes away (its HTTP/1
/// half-close default closes the connection on a mid-request EOF), and a
/// `running` Pull row with no runner behind it is what used to be left.
/// That row is an exclusive kind, so every later note, commit, review and
/// push on the branch queued behind it with nothing to ever release it.
///
/// Poll the request once — far enough to insert the marker — drop it, let
/// the pull finish, and the marker must still complete and the branch must
/// still take a Note without queueing it.
#[tokio::test]
async fn dropping_the_request_future_mid_pull_no_longer_strands_the_marker() {
    let (store, branch) = setup_branch_store();
    let workdir =
        store::Workdir::new(&branch.project_id, "/tmp/staged-test-pull").with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();

    let registry = test_registry();
    let app = mock_app();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let request = pull_or_queue_branch_with(
        Arc::clone(&store),
        Arc::clone(&registry),
        app.handle().clone(),
        branch.id.clone(),
        |_marker_session_id| async { Ok(()) },
        move || {
            released.recv().map_err(|e| e.to_string())?;
            Ok(())
        },
        || {},
    );
    {
        let mut request = std::pin::pin!(request);
        std::future::poll_fn(|cx| {
            assert!(
                std::future::Future::poll(request.as_mut(), cx).is_pending(),
                "the pull must still be in flight after one poll"
            );
            std::task::Poll::Ready(())
        })
        .await;
        // The client is gone.
    }

    let marker = store
        .get_running_sessions()
        .unwrap()
        .into_iter()
        .find(|session| session.branch_id.as_deref() == Some(branch.id.as_str()))
        .expect("the marker row is inserted before the first await");
    // The marker never goes through the runner, so its liveness hold is
    // what keeps the stranded-session sweep off it for as long as the
    // pull takes — and the hold belongs to the pull task, not the
    // request future that was just dropped.
    assert!(
        registry.is_live(&marker.id),
        "the immediate pull's marker must be live in the registry while the pull runs"
    );
    release.send(()).unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        let status = store.get_session(&marker.id).unwrap().unwrap().status;
        if status != store::SessionStatus::Running || std::time::Instant::now() > deadline {
            break status;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    assert_eq!(
        status,
        store::SessionStatus::Completed,
        "the marker must be released by the pull, not by the request future"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while registry.is_live(&marker.id) && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !registry.is_live(&marker.id),
        "the hold is released once the marker has its terminal state"
    );
    assert!(
        !crate::session_commands::should_queue_branch_session_start(
            &store,
            &branch.id,
            &crate::session_commands::BranchSessionType::Note,
        )
        .unwrap(),
        "a note on the branch must start, not queue behind a stale pull marker"
    );
}

/// The queued session id, or `None` when the branch was idle and the pull
/// claimed it to run now.
fn queue_pull(store: &Arc<Store>, branch_id: &str) -> Option<String> {
    match claim_or_queue_pull_for_branch(store, &test_registry(), branch_id).unwrap() {
        PullDisposition::Queued(session_id) => Some(session_id),
        PullDisposition::RunningNow { .. } => None,
    }
}

fn claim_pull(store: &Arc<Store>, branch_id: &str) -> String {
    match claim_or_queue_pull_for_branch(store, &test_registry(), branch_id).unwrap() {
        PullDisposition::RunningNow { session_id, .. } => session_id,
        PullDisposition::Queued(session_id) => {
            panic!("expected an immediate pull, got queued session {session_id}")
        }
    }
}

#[test]
fn idle_branch_pulls_immediately_instead_of_queueing() {
    let (store, branch) = setup_branch_store();

    assert_eq!(queue_pull(&store, &branch.id), None);
    assert!(store
        .get_queued_sessions_for_branch(&branch.id)
        .unwrap()
        .is_empty());
}

#[test]
fn immediate_pull_claims_the_branch_with_a_running_marker_session() {
    let (store, branch) = setup_branch_store();

    let session_id = claim_pull(&store, &branch.id);

    let session = store.get_session(&session_id).unwrap().unwrap();
    assert_eq!(session.status, store::SessionStatus::Running);
    // The branch link and pipeline kind are what make the pull visible to the
    // queue; it creates no artifact, exactly like a push.
    assert_eq!(session.branch_id.as_deref(), Some(branch.id.as_str()));
    assert_eq!(
        session.pipeline.unwrap().kind,
        Some(store::PipelineKind::Pull)
    );
    assert!(store
        .list_commits_for_branch(&branch.id)
        .unwrap()
        .is_empty());
    assert!(store.has_running_session_for_branch(&branch.id).unwrap());
}

#[test]
fn a_pull_in_flight_keeps_other_branch_work_off_the_worktree() {
    let (store, branch) = setup_branch_store();
    claim_pull(&store, &branch.id);

    // A commit pipeline or a second git action requested mid-pull has to wait
    // rather than race the fast-forward in the same worktree.
    assert!(queue_pipeline(&store, &branch.id, PipelineKind::Rebase, None).is_some());
    assert!(queue_push(&store, &branch.id, PUSH).is_some());
    assert!(queue_pull(&store, &branch.id).is_some());
}

#[test]
fn finishing_an_immediate_pull_frees_the_branch_and_records_the_failure() {
    let (store, branch) = setup_branch_store();
    let app = mock_app();

    let ok = claim_pull(&store, &branch.id);
    finish_immediate_pull_session(&store, app.handle(), &ok, None);
    let completed = store.get_session(&ok).unwrap().unwrap();
    assert_eq!(completed.status, store::SessionStatus::Completed);
    assert!(!store.has_running_session_for_branch(&branch.id).unwrap());

    let failed_id = claim_pull(&store, &branch.id);
    finish_immediate_pull_session(
        &store,
        app.handle(),
        &failed_id,
        Some("Cannot pull with uncommitted changes"),
    );
    let failed = store.get_session(&failed_id).unwrap().unwrap();
    assert_eq!(failed.status, store::SessionStatus::Error);
    assert_eq!(
        failed.error_message.as_deref(),
        Some("Cannot pull with uncommitted changes")
    );
    assert!(!store.has_running_session_for_branch(&branch.id).unwrap());
}

// =============================================================================
// The marker's end and the "Last updated" project sort
// =============================================================================

/// What a client hears from an immediate pull, in order: each event's name
/// and, read as the event is emitted, the project's last activity
/// (`Store::list_project_activity`), which is what a client asks for when it
/// hears `project-activity-changed`.
type HeardEvents = Arc<Mutex<Vec<(&'static str, Option<i64>)>>>;

fn pull_events(
    app: &tauri::App<tauri::test::MockRuntime>,
    store: &Arc<Store>,
    project_id: &str,
) -> HeardEvents {
    use tauri::Listener;

    let heard = HeardEvents::default();
    for name in [
        crate::project_activity::PROJECT_ACTIVITY_CHANGED_EVENT,
        "session-status-changed",
    ] {
        let heard = Arc::clone(&heard);
        let store = Arc::clone(store);
        let project_id = project_id.to_string();
        app.handle().listen_any(name, move |_| {
            let last_activity_at = store
                .list_project_activity()
                .unwrap()
                .into_iter()
                .find(|activity| activity.project_id == project_id)
                .map(|activity| activity.last_activity_at);
            heard.lock().unwrap().push((name, last_activity_at));
        });
    }
    heard
}

/// The marker of an immediate pull is a top-level session on the branch, and
/// it ends `completed` or `error`: a finish, which moves the project's last
/// activity. No `session-status-changed` says so (see
/// `claim_or_queue_pull_for_branch`), and when the checkout check fails
/// nothing else a client hears about changes either. So the pull's task
/// announces the finish itself, after the write, as an event only the
/// activity read listens to.
#[tokio::test]
async fn an_immediate_pull_that_fails_its_checkout_check_announces_the_projects_activity() {
    let (store, branch) = setup_branch_store();
    let app = mock_app();
    let heard = pull_events(&app, &store, &branch.project_id);
    assert!(store.list_project_activity().unwrap().is_empty());

    let marker_id = Arc::new(Mutex::new(None));
    let checked = Arc::clone(&marker_id);
    let result = pull_or_queue_branch_with(
        Arc::clone(&store),
        test_registry(),
        app.handle().clone(),
        branch.id.clone(),
        move |marker_session_id| async move {
            *checked.lock().unwrap() = Some(marker_session_id);
            Err("The clone is on another branch".to_string())
        },
        || panic!("a pull that failed its checkout check must not run"),
        || {},
    )
    .await;
    assert_eq!(result, Err("The clone is on another branch".to_string()));

    let marker_id = marker_id.lock().unwrap().clone().expect("the marker row");
    let marker = store.get_session(&marker_id).unwrap().unwrap();
    assert_eq!(marker.status, store::SessionStatus::Error);
    let finished_at = store
        .session_finished_at(&marker_id)
        .expect("a failed pull is a finish");

    // One event, heard once the finish could be read, and no status change.
    assert_eq!(
        *heard.lock().unwrap(),
        vec![(
            crate::project_activity::PROJECT_ACTIVITY_CHANGED_EVENT,
            Some(finished_at)
        )]
    );
}

/// The same for a pull that fast-forwards: the client that asked reloads the
/// branch's timeline, which is not the activity read, and no other client
/// hears anything.
#[tokio::test]
async fn an_immediate_pull_that_succeeds_announces_the_projects_activity() {
    let (store, branch) = setup_branch_store();
    let app = mock_app();
    let heard = pull_events(&app, &store, &branch.project_id);

    let marker_id = Arc::new(Mutex::new(None));
    let checked = Arc::clone(&marker_id);
    let result = pull_or_queue_branch_with(
        Arc::clone(&store),
        test_registry(),
        app.handle().clone(),
        branch.id.clone(),
        move |marker_session_id| async move {
            *checked.lock().unwrap() = Some(marker_session_id);
            Ok(())
        },
        || Ok(()),
        || {},
    )
    .await;
    assert_eq!(result, Ok(None));

    let marker_id = marker_id.lock().unwrap().clone().expect("the marker row");
    let marker = store.get_session(&marker_id).unwrap().unwrap();
    assert_eq!(marker.status, store::SessionStatus::Completed);
    let finished_at = store
        .session_finished_at(&marker_id)
        .expect("a pull that ran is a finish");
    assert_eq!(
        *heard.lock().unwrap(),
        vec![(
            crate::project_activity::PROJECT_ACTIVITY_CHANGED_EVENT,
            Some(finished_at)
        )]
    );
}

/// A marker that something else ended first (a Stop, an app quit) is that
/// writer's to announce. The pull's own write then lands on nothing, records
/// no finish and says nothing.
#[test]
fn a_marker_already_ended_is_not_announced_again() {
    let (store, branch) = setup_branch_store();
    let app = mock_app();
    let heard = pull_events(&app, &store, &branch.project_id);

    let marker = claim_pull(&store, &branch.id);
    assert!(store
        .transition_from_running(
            &marker,
            store::SessionStatus::Cancelled,
            None,
            Some(&store::CompletionReason::Interrupted),
        )
        .unwrap());

    finish_immediate_pull_session(&store, app.handle(), &marker, None);

    assert_eq!(
        store.get_session(&marker).unwrap().unwrap().status,
        store::SessionStatus::Cancelled
    );
    assert!(heard.lock().unwrap().is_empty());
}

#[test]
fn busy_branch_queues_pull_with_branch_link_and_no_artifact() {
    let (store, branch) = setup_branch_store();
    start_running_note_session(&store, &branch.id);

    let session_id =
        queue_pull(&store, &branch.id).expect("pull should queue behind the running note");

    let session = store.get_session(&session_id).unwrap().unwrap();
    assert_eq!(session.status, store::SessionStatus::Queued);
    assert_eq!(session.prompt, PULL_PROMPT);
    // Like a queued push, the branch link is what keeps an artifact-less
    // pull on the queue.
    assert_eq!(session.branch_id.as_deref(), Some(branch.id.as_str()));
    assert_eq!(
        session.pipeline.unwrap().kind,
        Some(store::PipelineKind::Pull)
    );
    assert!(store
        .list_commits_for_branch(&branch.id)
        .unwrap()
        .is_empty());
}

#[test]
fn repeated_pull_click_reuses_the_already_queued_pull() {
    let (store, branch) = setup_branch_store();
    start_running_note_session(&store, &branch.id);

    let first = queue_pull(&store, &branch.id).unwrap();
    let second = queue_pull(&store, &branch.id).unwrap();

    assert_eq!(first, second);
    assert_eq!(
        store
            .get_queued_sessions_for_branch(&branch.id)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn pull_and_push_queue_separately() {
    let (store, branch) = setup_branch_store();
    start_running_note_session(&store, &branch.id);

    let pull = queue_pull(&store, &branch.id).unwrap();
    let push = queue_push(&store, &branch.id, PUSH).unwrap();

    assert_ne!(pull, push);
    assert_eq!(
        store
            .get_queued_sessions_for_branch(&branch.id)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn queued_pull_alone_keeps_the_branch_busy() {
    let (store, branch) = setup_branch_store();
    start_running_note_session(&store, &branch.id);
    queue_pull(&store, &branch.id).unwrap();

    // The note session finishes, but the still-queued pull must keep a newly
    // requested push on the queue rather than running it now.
    for session in store.get_running_sessions().unwrap() {
        store
            .update_session_status(&session.id, store::SessionStatus::Completed, None, None)
            .unwrap();
    }

    assert!(queue_push(&store, &branch.id, PUSH).is_some());
}

#[test]
fn pull_steps_fast_forward_to_the_pinned_remote_branch() {
    // A de-duplicated PR import pulls from the PR head, never from the
    // (non-existent) origin/<local name>.
    let steps = build_pull_pipeline_steps("feature-x");
    let (_, fetch_command, _) = command_at(&steps, 0);
    assert!(fetch_command.contains("git fetch origin feature-x"));
    let (_, merge_command, _) = command_at(&steps, 1);
    assert_eq!(merge_command, "git merge --ff-only origin/feature-x");
}

#[test]
fn pull_steps_fetch_then_fast_forward_and_never_hand_off() {
    // The drain path re-derives the ref, so a branch renamed while the pull
    // waited fast-forwards the new name rather than the queued one.
    let steps = build_pull_pipeline_steps("feature-renamed");

    let (fetch_label, fetch_command, fetch_on_failure) = command_at(&steps, 0);
    assert_eq!(fetch_label, "Fetch origin/feature-renamed");
    assert!(fetch_command.contains("git fetch origin feature-renamed"));
    assert!(matches!(
        fetch_on_failure,
        FailureStrategy::Abort { marker: None }
    ));

    let (merge_label, merge_command, merge_on_failure) = command_at(&steps, 1);
    assert_eq!(merge_label, "Fast-forward to origin/feature-renamed");
    assert_eq!(merge_command, "git merge --ff-only origin/feature-renamed");
    // A diverged branch is the user's call to make, not an agent's.
    assert!(matches!(
        merge_on_failure,
        FailureStrategy::Abort { marker: None }
    ));
    assert_eq!(steps.len(), 2);
}
