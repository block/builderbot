//! A queued row that waits on a session of another branch: the restack of
//! a branch stacked on one whose push it waits for ("Restack children").
//!
//! The session's end kicks its own branch. These tests cover what tells
//! the waiting row's branch.

use super::*;
use crate::session_queue::kick::wake_rows_with_ended_dependency;
use crate::store::{PipelineExecution, PipelineKind};

/// Two branches of one project: `parent`, and `child` stacked on it.
fn parent_and_child() -> (Arc<Store>, store::Branch, store::Branch) {
    let (store, parent) = store_with_branch();
    let child = store::Branch::new(&parent.project_id, "child", "feature");
    store.create_branch(&child).unwrap();
    (store, parent, child)
}

fn pipeline_session(
    store: &Store,
    branch_id: &str,
    status: SessionStatus,
    kind: PipelineKind,
    depends_on: Option<&str>,
) -> Session {
    let mut row = session(branch_id, "pipeline", status);
    row.pipeline = Some(
        PipelineExecution::from_steps(&[])
            .with_kind(kind)
            .with_depends_on_session_id(depends_on.map(str::to_string)),
    );
    store.create_session(&row).unwrap();
    row
}

fn end(store: &Store, session_id: &str, status: SessionStatus) {
    store
        .update_session_status(session_id, status, Some("ended"), None)
        .unwrap();
}

/// The rows the store lists are the ones nothing on their own branch will
/// wake: the dependency is on another branch and has ended, or is gone.
#[test]
fn the_store_lists_rows_whose_dependency_on_another_branch_ended() {
    let (store, parent, child) = parent_and_child();
    let listed = || {
        store
            .queued_sessions_with_ended_dependency_elsewhere()
            .unwrap()
    };
    let push = pipeline_session(
        &store,
        &parent.id,
        SessionStatus::Queued,
        PipelineKind::Push,
        None,
    );
    let restack = pipeline_session(
        &store,
        &child.id,
        SessionStatus::Queued,
        PipelineKind::Rebase,
        Some(&push.id),
    );
    // The push behind the restack waits on a row of its own branch, whose
    // end drains the branch they share. It is never listed.
    let child_push = pipeline_session(
        &store,
        &child.id,
        SessionStatus::Queued,
        PipelineKind::Push,
        Some(&restack.id),
    );

    // Queued, then running: the dependency is still on its way.
    assert!(listed().is_empty());
    assert!(store.transition_queued_to_running(&push.id).unwrap());
    assert!(listed().is_empty());

    for status in [
        SessionStatus::Completed,
        SessionStatus::Error,
        SessionStatus::Cancelled,
    ] {
        end(&store, &push.id, status);
        assert_eq!(listed(), [(restack.id.clone(), child.id.clone())]);
    }

    // A row that is no longer queued is not listed.
    assert!(store.transition_queued_to_running(&restack.id).unwrap());
    assert!(listed().is_empty());
    end(&store, &restack.id, SessionStatus::Completed);
    assert!(listed().is_empty());
    assert_eq!(
        status_of(&store, &child_push.id),
        Some(SessionStatus::Queued)
    );

    // A dependency that no longer exists: the row can only be skipped, and
    // is listed so that its branch is drained and skips it.
    let orphan = pipeline_session(
        &store,
        &child.id,
        SessionStatus::Queued,
        PipelineKind::Rebase,
        Some("deleted-session"),
    );
    assert_eq!(listed(), [(orphan.id, child.id)]);
}

/// A row is kicked for once. Kicking again after every drain would keep
/// two branches draining each other for as long as the row is held behind
/// something else on its branch.
#[test]
fn a_row_whose_dependency_ended_is_kicked_for_once() {
    let kicker = Arc::new(BranchQueueKicker::recording());
    let row = |id: &str, branch: &str| (id.to_string(), branch.to_string());
    let woken = |kicker: &BranchQueueKicker| -> Vec<(String, KickSource)> { kicker.kicked() };

    kicker.wake_rows_with_ended_dependency(&[row("s1", "child"), row("s2", "other")]);
    assert_eq!(
        woken(&kicker),
        [
            ("child".to_string(), KickSource::DependencyEnded),
            ("other".to_string(), KickSource::DependencyEnded),
        ]
    );

    // Still listed after the next drain: not kicked again.
    kicker.wake_rows_with_ended_dependency(&[row("s1", "child"), row("s2", "other")]);
    assert_eq!(woken(&kicker).len(), 2);

    // Two rows of one branch are one kick, and only the new row counts.
    kicker.wake_rows_with_ended_dependency(&[
        row("s1", "child"),
        row("s3", "child"),
        row("s4", "child"),
    ]);
    assert_eq!(woken(&kicker).len(), 3);
    assert_eq!(woken(&kicker)[2].0, "child");

    // A row that left the list is forgotten, so one that is listed again
    // later (a retry of the same row) is kicked for again.
    kicker.wake_rows_with_ended_dependency(&[]);
    assert_eq!(woken(&kicker).len(), 3);
    kicker.wake_rows_with_ended_dependency(&[row("s1", "child")]);
    assert_eq!(woken(&kicker).len(), 4);
}

/// The whole path: the parent's push ends and its own branch is drained.
/// The look that follows every drain finds the child's restack and kicks
/// the child's branch, whose drain starts it.
#[tokio::test]
async fn a_dependency_ending_on_one_branch_starts_the_row_waiting_on_another() {
    let (store, parent, child) = parent_and_child();
    let push = pipeline_session(
        &store,
        &parent.id,
        SessionStatus::Running,
        PipelineKind::Push,
        None,
    );
    let restack = pipeline_session(
        &store,
        &child.id,
        SessionStatus::Queued,
        PipelineKind::Rebase,
        Some(&push.id),
    );

    // A kicker whose drain is the look alone, as the app's drain ends, and
    // records which branches it drained.
    let drained = Arc::new(Mutex::new(Vec::<String>::new()));
    let app = mock_app();
    let drain: DrainFn = Arc::new({
        let store = Arc::clone(&store);
        let app_handle = app.handle().clone();
        let drained = Arc::clone(&drained);
        move |branch_id: String| {
            let store = Arc::clone(&store);
            let app_handle = app_handle.clone();
            let drained = Arc::clone(&drained);
            Box::pin(async move {
                drained.lock().unwrap().push(branch_id);
                wake_rows_with_ended_dependency(&app_handle, store).await;
                Ok(false)
            })
        }
    });
    let kicker = Arc::new(BranchQueueKicker::new(drain));
    app.manage(Arc::clone(&kicker));

    // While the push runs, a drain of the parent wakes nothing.
    kick(app.handle(), &parent.id, KickSource::TerminalState);
    kicker.wait_until_idle().await;
    assert_eq!(*drained.lock().unwrap(), [parent.id.clone()]);

    // The push ends, which kicks its own branch only.
    end(&store, &push.id, SessionStatus::Completed);
    kick(app.handle(), &parent.id, KickSource::TerminalState);
    for _ in 0..200 {
        kicker.wait_until_idle().await;
        if drained.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        *drained.lock().unwrap(),
        [parent.id.clone(), parent.id.clone(), child.id.clone()],
        "the child's branch is drained once, after the parent's"
    );

    // The child's own drain looked too, and did not kick the child again.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    kicker.wait_until_idle().await;
    assert_eq!(drained.lock().unwrap().len(), 3);
    assert_eq!(status_of(&store, &restack.id), Some(SessionStatus::Queued));
}

/// Deleting a branch ends its sessions without a drain of its own queue
/// starting or skipping anything. The restack of a branch stacked on it,
/// which waits on its push, is skipped there and then, with the rows behind
/// it, and that branch is kicked.
#[test]
fn tearing_down_a_branch_skips_the_restacks_waiting_on_its_push() {
    use crate::session_queue::teardown::signal_branch_sessions;

    let (store, parent, child) = parent_and_child();
    let queued_push = pipeline_session(
        &store,
        &parent.id,
        SessionStatus::Queued,
        PipelineKind::Push,
        None,
    );
    let restack = pipeline_session(
        &store,
        &child.id,
        SessionStatus::Queued,
        PipelineKind::Rebase,
        Some(&queued_push.id),
    );
    let child_push = pipeline_session(
        &store,
        &child.id,
        SessionStatus::Queued,
        PipelineKind::Push,
        Some(&restack.id),
    );
    // A row of the child that waits on nothing is left alone.
    let note = note_session(&store, &child.id, SessionStatus::Queued);

    let kicker = Arc::new(BranchQueueKicker::recording());
    let app = app_with_kicker(&kicker);
    let registry = SessionRegistry::new();

    let owned = signal_branch_sessions(&store, &registry, app.handle(), &[parent.clone()]).unwrap();

    assert!(owned.is_empty());
    assert_eq!(
        status_of(&store, &queued_push.id),
        Some(SessionStatus::Cancelled)
    );
    for skipped in [&restack, &child_push] {
        let row = store.get_session(&skipped.id).unwrap().unwrap();
        assert_eq!(row.status, SessionStatus::Cancelled);
        assert!(
            row.error_message
                .as_deref()
                .is_some_and(|reason| reason.starts_with("Skipped because")),
            "{:?}",
            row.error_message
        );
    }
    assert_eq!(status_of(&store, &note.id), Some(SessionStatus::Queued));
    assert_eq!(kicker.kicked_branches(), [child.id.clone()]);
}

/// The same for a running push nothing in this process owns, which the
/// teardown writes `cancelled` itself.
#[test]
fn tearing_down_a_branch_skips_the_restacks_waiting_on_its_unowned_running_push() {
    use crate::session_queue::teardown::signal_branch_sessions;

    let (store, parent, child) = parent_and_child();
    let running_push = pipeline_session(
        &store,
        &parent.id,
        SessionStatus::Running,
        PipelineKind::Push,
        None,
    );
    let restack = pipeline_session(
        &store,
        &child.id,
        SessionStatus::Queued,
        PipelineKind::Rebase,
        Some(&running_push.id),
    );

    let kicker = Arc::new(BranchQueueKicker::recording());
    let app = app_with_kicker(&kicker);
    let registry = SessionRegistry::new();

    signal_branch_sessions(&store, &registry, app.handle(), &[parent.clone()]).unwrap();

    assert_eq!(
        status_of(&store, &running_push.id),
        Some(SessionStatus::Cancelled)
    );
    let row = store.get_session(&restack.id).unwrap().unwrap();
    assert_eq!(row.status, SessionStatus::Cancelled);
    assert_eq!(
        row.error_message.as_deref(),
        Some("Skipped because the push of 'feature' was cancelled.")
    );
    assert_eq!(kicker.kicked_branches(), [child.id.clone()]);
}

/// The app's drain cannot be driven in a test: it needs the real runtime's
/// handle. So the one line that ties the look to it is pinned by its text:
/// the look follows the drain, whatever the drain answered, and the drain's
/// answer is what the kicker gets.
#[test]
fn the_apps_drain_looks_for_rows_whose_dependency_ended_after_it() {
    let source = include_str!("../kick.rs");
    let for_app = &source[source
        .find("pub(crate) fn for_app(app_handle: tauri::AppHandle) -> Self {")
        .expect("the app's kicker")..];
    let drain = for_app
        .find("let drained = crate::session_commands::drain_branch_queue(")
        .expect("the app's drain");
    let look = for_app
        .find("wake_rows_with_ended_dependency(&app_handle, store).await;")
        .expect("the look after the drain");
    assert!(drain < look);
    let after = &for_app[look..];
    let answer = after.find("drained\n").expect("the drain's answer");
    assert!(
        !after[..answer].contains('?'),
        "nothing between the look and the answer may return early"
    );
    assert!(
        !for_app[drain..look].contains(".await?"),
        "a failed drain must still be followed by the look"
    );
}
