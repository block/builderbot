//! A queued row that waits on a session of another branch: the restack of
//! a branch waits for the push of the branch it is stacked on ("Restack
//! children").
//!
//! The branches are checked out in clones of one bare origin in a temp
//! dir, so whether a push landed is read from real refs.

use std::path::Path;
use std::sync::Arc;

use tauri::Manager;

use super::super::*;
use crate::session_queue::{BranchQueueKicker, KickSource};
use crate::test_utils::stack_chain::StackChain;

fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app")
}

/// A push session of `branch` in `status`.
fn push_of(store: &Store, branch: &store::Branch, status: SessionStatus) -> store::Session {
    let mut session = store::Session::new_running(
        "Force push the current branch to the remote",
        Path::new("/tmp"),
    )
    .with_branch(&branch.id);
    session.status = status;
    session.pipeline = Some(
        store::PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Push)
            .with_push_force(true),
    );
    store.create_session(&session).unwrap();
    session
}

/// The rows "Restack children" queues on `branch`: a rebase that waits on
/// `waits_on`, with its pending commit, and the force push behind it.
fn queued_restack(
    store: &Store,
    branch: &store::Branch,
    waits_on: Option<&store::Session>,
) -> (store::Session, store::Session) {
    let mut rebase = store::Session::new_queued("Rebase branch").with_branch(&branch.id);
    rebase.pipeline = Some(
        store::PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Rebase)
            .with_depends_on_session_id(waits_on.map(|session| session.id.clone())),
    );
    store.create_session(&rebase).unwrap();
    store
        .create_commit(&store::Commit::new_pending(&branch.id).with_session(&rebase.id))
        .unwrap();

    let mut push = store::Session::new_queued("Force push the current branch to the remote")
        .with_branch(&branch.id);
    push.created_at = rebase.created_at + 1;
    push.pipeline = Some(
        store::PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Push)
            .with_push_force(true)
            .with_depends_on_session_id(Some(rebase.id.clone())),
    );
    store.create_session(&push).unwrap();
    (rebase, push)
}

fn gate(store: &Arc<Store>, branch: &store::Branch, session: &store::Session) -> DependencyGate {
    tauri::async_runtime::block_on(evaluate_dependency_gate(store, &branch.id, session)).unwrap()
}

fn row(store: &Store, session: &store::Session) -> store::Session {
    store.get_session(&session.id).unwrap().unwrap()
}

/// The first test the plan lists: a session gated on a session of another
/// branch waits, then runs when that branch's push lands.
#[test]
fn a_restack_waits_for_the_parents_push_and_runs_once_it_landed() {
    let chain = StackChain::new();
    let store = &chain.project.store;
    let parent = chain.branch("feat-a", "main");
    let child = chain.branch("feat-b", "feat-a");
    // The parent has a commit to push, and its push is running.
    chain.commit_unpushed("feat-a");
    let push = push_of(store, &parent, SessionStatus::Running);
    let (rebase, _) = queued_restack(store, &child, Some(&push));

    assert_eq!(
        gate(store, &child, &rebase),
        DependencyGate::Waiting("This waits for the push of 'feat-a' to finish first.".to_string())
    );
    assert_eq!(
        waits_on_branch(store, &child.id, &rebase).as_deref(),
        Some("feat-a")
    );

    // The push runs, to the bare origin, and its session ends.
    chain.git("feat-a", &["push", "origin", "feat-a"]);
    store
        .update_session_status(&push.id, SessionStatus::Completed, None, None)
        .unwrap();

    assert_eq!(gate(store, &child, &rebase), DependencyGate::Ready);
    // The row is no longer waiting on anything, so its label says nothing.
    assert_eq!(waits_on_branch(store, &child.id, &rebase), None);
}

/// A push that is handed to the agent ends `completed` whatever the agent
/// did. The parent's checkout says whether it pushed: a restack onto the
/// parent as origin has it must not go ahead on what the push was meant to
/// replace.
#[test]
fn a_completed_push_that_did_not_push_skips_the_restack() {
    let chain = StackChain::new();
    let store = &chain.project.store;
    let parent = chain.branch("feat-a", "main");
    let child = chain.branch("feat-b", "feat-a");
    chain.commit_unpushed("feat-a");
    let push = push_of(store, &parent, SessionStatus::Completed);
    let (rebase, _) = queued_restack(store, &child, Some(&push));

    assert_eq!(
        gate(store, &child, &rebase),
        DependencyGate::Unmet(
            "Skipped because the push of 'feat-a' did not finish: the branch still has commits \
             that are not on origin."
                .to_string()
        )
    );
}

/// A parent whose checkout cannot be asked reads as not pushed.
#[test]
fn a_completed_push_that_cannot_be_confirmed_skips_the_restack() {
    let chain = StackChain::new();
    let store = &chain.project.store;
    // No worktree: a branch row alone.
    let parent = chain.project.branch("feat-a", "main");
    let child = chain.project.branch("feat-b", "feat-a");
    let push = push_of(store, &parent, SessionStatus::Completed);
    let (rebase, _) = queued_restack(store, &child, Some(&push));

    let DependencyGate::Unmet(reason) = gate(store, &child, &rebase) else {
        panic!("a push that cannot be confirmed must not release the restack");
    };
    assert!(
        reason.starts_with("Skipped because the push of 'feat-a' could not be confirmed:"),
        "{reason}"
    );
}

/// The force push behind a restack waits on its rebase, on its own branch,
/// and is named as before.
#[test]
fn the_push_behind_a_restack_waits_on_its_own_branchs_rebase() {
    let chain = StackChain::new();
    let store = &chain.project.store;
    let parent = chain.branch("feat-a", "main");
    let child = chain.branch("feat-b", "feat-a");
    let push = push_of(store, &parent, SessionStatus::Running);
    let (rebase, child_push) = queued_restack(store, &child, Some(&push));

    assert_eq!(
        gate(store, &child, &child_push),
        DependencyGate::Waiting("This waits for the rebase to finish first.".to_string())
    );
    // Its label is about its own branch, so no other branch is named.
    assert_eq!(waits_on_branch(store, &child.id, &child_push), None);
    assert_eq!(dependency_session_id(&child_push), Some(rebase.id.as_str()));
}

/// The rows of a stack `feat-a` ← `feat-b` ← `feat-c` ← `feat-d`, with a
/// second branch on `feat-a`: each restack waits on the push of the branch
/// under it.
struct QueuedStack {
    chain: StackChain,
    b: store::Branch,
    c: store::Branch,
    d: store::Branch,
    x: store::Branch,
    /// The push of `feat-a`, which `feat-b` and `feat-x` wait on.
    a_push: store::Session,
    b_rows: (store::Session, store::Session),
    c_rows: (store::Session, store::Session),
    d_rows: (store::Session, store::Session),
    x_rows: (store::Session, store::Session),
}

fn queued_stack() -> QueuedStack {
    let chain = StackChain::new();
    let store = &chain.project.store;
    // Rows only: nothing here asks a checkout.
    let a = chain.project.branch("feat-a", "main");
    let b = chain.project.branch("feat-b", "feat-a");
    let c = chain.project.branch("feat-c", "feat-b");
    let d = chain.project.branch("feat-d", "feat-c");
    let x = chain.project.branch("feat-x", "feat-a");
    let a_push = push_of(store, &a, SessionStatus::Running);
    let b_rows = queued_restack(store, &b, Some(&a_push));
    let c_rows = queued_restack(store, &c, Some(&b_rows.1));
    let d_rows = queued_restack(store, &d, Some(&c_rows.1));
    let x_rows = queued_restack(store, &x, Some(&a_push));
    QueuedStack {
        chain,
        b,
        c,
        d,
        x,
        a_push,
        b_rows,
        c_rows,
        d_rows,
        x_rows,
    }
}

/// The second test the plan lists: a failed parent stops its descendants
/// and leaves siblings alone.
///
/// `feat-b`'s restack fails. Its push, and the restack and push of
/// everything stacked on `feat-b`, are skipped at once, each with a reason
/// that names what it waited on. `feat-x`, the other branch on `feat-a`,
/// waits on `feat-a`'s push and is untouched.
#[test]
fn a_failed_parent_stops_its_descendants_and_leaves_siblings_alone() {
    let stack = queued_stack();
    let store = &stack.chain.project.store;
    let app = mock_app();
    let kicker = Arc::new(BranchQueueKicker::recording());
    app.manage(Arc::clone(&kicker));

    // `feat-b`'s rebase ran and failed; the drain of `feat-b` then finds
    // its push unmet and skips it.
    assert!(store
        .transition_queued_to_running(&stack.b_rows.0.id)
        .unwrap());
    store
        .update_session_status(
            &stack.b_rows.0.id,
            SessionStatus::Error,
            Some("conflict"),
            None,
        )
        .unwrap();
    let DependencyGate::Unmet(reason) = gate(store, &stack.b, &stack.b_rows.1) else {
        panic!("a push behind a failed rebase must be skipped");
    };
    assert_eq!(reason, "Skipped because the rebase failed.");
    assert!(
        skip_dependent_session(store, app.handle(), &stack.b_rows.1, &stack.b.id, &reason).unwrap()
    );

    let skipped = |session: &store::Session| {
        let row = row(store, session);
        assert_eq!(row.status, SessionStatus::Cancelled, "{}", session.prompt);
        row.error_message.unwrap()
    };
    assert_eq!(
        skipped(&stack.b_rows.1),
        "Skipped because the rebase failed."
    );
    // On another branch the row says which branch's session did not
    // happen; the push behind it, on its own branch, carries that on.
    assert_eq!(
        skipped(&stack.c_rows.0),
        "Skipped because the push of 'feat-b' was skipped."
    );
    assert_eq!(
        skipped(&stack.c_rows.1),
        "Skipped because the push of 'feat-b' was skipped."
    );
    assert_eq!(
        skipped(&stack.d_rows.0),
        "Skipped because the push of 'feat-c' was skipped."
    );
    assert_eq!(
        skipped(&stack.d_rows.1),
        "Skipped because the push of 'feat-c' was skipped."
    );

    // The sibling still waits on `feat-a`'s push.
    for session in [&stack.x_rows.0, &stack.x_rows.1] {
        let row = row(store, session);
        assert_eq!(row.status, SessionStatus::Queued);
        assert_eq!(row.error_message, None);
    }
    assert!(matches!(
        gate(store, &stack.x, &stack.x_rows.0),
        DependencyGate::Waiting(_)
    ));

    // The branches whose rows were skipped are kicked, since those rows
    // held whatever is queued behind them there. `feat-b` is being drained
    // by the caller and `feat-x` lost nothing.
    let kicked = kicker.kicked();
    assert!(
        kicked
            .iter()
            .all(|(_, source)| *source == KickSource::DependentsSkipped),
        "{kicked:?}"
    );
    let mut kicked = kicker.kicked_branches();
    kicked.sort();
    let mut expected = vec![stack.c.id.clone(), stack.d.id.clone()];
    expected.sort();
    assert_eq!(kicked, expected);
}

/// A parent's push that fails stops every branch above it, the sibling
/// included, since the sibling waits on the same push.
#[test]
fn a_failed_push_of_the_bottom_branch_stops_everything_stacked_on_it() {
    let stack = queued_stack();
    let store = &stack.chain.project.store;
    let app = mock_app();
    store
        .update_session_status(
            &stack.a_push.id,
            SessionStatus::Error,
            Some("rejected"),
            None,
        )
        .unwrap();

    // The wake-up kicks `feat-b` and `feat-x`, whose drains skip the row at
    // the head of each queue.
    for (branch, rows) in [(&stack.b, &stack.b_rows), (&stack.x, &stack.x_rows)] {
        let DependencyGate::Unmet(reason) = gate(store, branch, &rows.0) else {
            panic!("a restack behind a failed push must be skipped");
        };
        assert_eq!(reason, "Skipped because the push of 'feat-a' failed.");
        assert!(skip_dependent_session(store, app.handle(), &rows.0, &branch.id, &reason).unwrap());
    }

    for session in [
        &stack.b_rows.0,
        &stack.b_rows.1,
        &stack.c_rows.0,
        &stack.c_rows.1,
        &stack.d_rows.0,
        &stack.d_rows.1,
        &stack.x_rows.0,
        &stack.x_rows.1,
    ] {
        assert_eq!(row(store, session).status, SessionStatus::Cancelled);
    }
    assert_eq!(
        row(store, &stack.b_rows.1).error_message.as_deref(),
        Some("Skipped because the push of 'feat-a' failed.")
    );
    assert_eq!(
        row(store, &stack.c_rows.0).error_message.as_deref(),
        Some("Skipped because the push of 'feat-b' was skipped.")
    );
}

/// Cancelling a queued push writes its status without a drain of any
/// branch, so the rows that wait on it, on other branches, are settled
/// with the cancel.
#[test]
fn cancelling_a_queued_push_skips_the_restacks_waiting_on_it_on_other_branches() {
    let stack = queued_stack();
    let store = &stack.chain.project.store;
    let app = mock_app();
    // The user stops `feat-b`'s queued push.
    assert!(store
        .transition_from_queued(&stack.b_rows.1.id, SessionStatus::Cancelled, None, None)
        .unwrap());

    skip_dependents_of_cancelled(store, app.handle(), &stack.b_rows.1.id).unwrap();

    assert_eq!(
        row(store, &stack.c_rows.0).error_message.as_deref(),
        Some("Skipped because the push of 'feat-b' was cancelled.")
    );
    assert_eq!(
        row(store, &stack.d_rows.1).error_message.as_deref(),
        Some("Skipped because the push of 'feat-c' was skipped.")
    );
    // `feat-b`'s own rebase is not behind the push and is left to run.
    assert_eq!(row(store, &stack.b_rows.0).status, SessionStatus::Queued);
    assert_eq!(row(store, &stack.x_rows.0).status, SessionStatus::Queued);
}

/// A row that has already started is not skipped, and nothing behind it
/// is touched: what waits on it waits for how it ends.
#[test]
fn a_row_that_started_keeps_the_rows_behind_it() {
    let stack = queued_stack();
    let store = &stack.chain.project.store;
    let app = mock_app();
    assert!(store
        .transition_queued_to_running(&stack.b_rows.1.id)
        .unwrap());

    assert!(!skip_dependent_session(
        store,
        app.handle(),
        &stack.b_rows.1,
        &stack.b.id,
        "Skipped because the rebase failed.",
    )
    .unwrap());
    assert_eq!(row(store, &stack.c_rows.0).status, SessionStatus::Queued);
    assert_eq!(row(store, &stack.d_rows.0).status, SessionStatus::Queued);
}

/// A skipped restack's event is typed as the commit row it is, with the
/// reason, on its own branch.
#[test]
fn a_skipped_restack_is_announced_on_its_own_branch() {
    use tauri::Listener;

    let stack = queued_stack();
    let store = &stack.chain.project.store;
    let app = mock_app();
    let events = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let seen = Arc::clone(&events);
    app.handle()
        .listen_any("session-status-changed", move |event| {
            seen.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

    assert!(skip_dependent_session(
        store,
        app.handle(),
        &stack.c_rows.0,
        &stack.c.id,
        "Skipped because the push of 'feat-b' failed.",
    )
    .unwrap());

    let events = events.lock().unwrap().clone();
    let of = |session: &store::Session| {
        events
            .iter()
            .find(|event| event["sessionId"] == session.id.as_str())
            .unwrap_or_else(|| panic!("no event for {}: {events:?}", session.prompt))
            .clone()
    };
    let rebase = of(&stack.c_rows.0);
    assert_eq!(rebase["status"], "cancelled");
    assert_eq!(rebase["sessionType"], "commit");
    assert_eq!(rebase["branchId"], stack.c.id.as_str());
    assert_eq!(rebase["dependencySkipped"], true);
    let push = of(&stack.d_rows.1);
    assert_eq!(push["sessionType"], "push");
    assert_eq!(push["branchId"], stack.d.id.as_str());
    assert_eq!(
        push["errorMessage"],
        "Skipped because the push of 'feat-c' was skipped."
    );
    // The row that was skipped and the three behind it: its push, and the
    // restack and push of the branch on top.
    assert_eq!(events.len(), 4, "{events:?}");
}
