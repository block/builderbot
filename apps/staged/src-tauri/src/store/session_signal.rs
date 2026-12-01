//! A coarse "a session's status changed" signal, for a backend consumer.
//!
//! Sessions end on many paths (the runner, a cancel, the queue's retries, an
//! app quit, dead-owner recovery, reconcile, launch resume), and each writes
//! the status through its own guarded store method. What they share is the
//! store, so this is where a consumer that has to react to "some session
//! ended" listens. The session feed ([`super::session_feed`]) cannot serve
//! it: that feed is for the UI and records nothing until a client attaches.
//!
//! The signal says only that something changed, never what. Its consumer is
//! level-triggered: it re-reads the rows it cares about each time, so a raise
//! it coalesces with another, or one that turns out to be about a session it
//! does not watch, costs a read and nothing else. Like the session feed it
//! sees this process's writes only; a consumer covers another Staged process
//! on the same database with a periodic read of its own.
//!
//! It is raised by every writer of `sessions.status`, by a session's
//! deletion, by writes to the `session_wakeups` table, whose consumer is
//! the same one, and by the removal of a queued follow-up, which that
//! consumer holds a wake-up back for. Other writes to a session row (its title, its usage
//! metadata, its pipeline steps) do not raise it: they arrive many times a
//! second while an agent is streaming and change nothing a status watcher
//! reads.

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Notify;

use super::Store;

/// The signal itself. One per store, shared with the writer thread's view.
#[derive(Debug, Default)]
pub struct SessionStatusSignal {
    /// How many times the signal has been raised. Only ever compared with an
    /// earlier reading of itself.
    raises: AtomicU64,
    wake: Notify,
}

impl SessionStatusSignal {
    /// Say that a session's status may have changed. Never blocks.
    pub fn raise(&self) {
        self.raises.fetch_add(1, Ordering::Release);
        self.wake.notify_one();
    }

    /// Wait until the signal has been raised since the last time this
    /// returned. A raise that lands before the call is not lost: it is kept
    /// until someone takes it. Raises in between coalesce into one. Meant
    /// for a single consumer.
    pub async fn raised(&self) {
        self.wake.notified().await;
    }

    /// How many times the signal has been raised, for a caller that wants to
    /// know whether it was between two points.
    pub fn raises(&self) -> u64 {
        self.raises.load(Ordering::Acquire)
    }
}

impl Store {
    /// The store's session status signal, for the task that waits on it.
    pub fn session_status_signal(&self) -> &std::sync::Arc<SessionStatusSignal> {
        &self.status_signal
    }

    /// [`Self::mark_session_written`] for a write that sets
    /// `sessions.status`: marks the row for the session feed and, when the
    /// `UPDATE` landed, raises the status signal. Returns whether it landed,
    /// as the guarded status writers report to their callers.
    ///
    /// Called like the feed's marks: after the statement has run and before
    /// the writer lets go of the connection, so a consumer woken by the raise
    /// reads the committed row.
    pub(super) fn mark_session_status_written(
        &self,
        session_id: &str,
        rows_changed: usize,
    ) -> bool {
        let written = self.mark_session_written(session_id, rows_changed);
        if written {
            self.status_signal.raise();
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::models::{CompletionReason, Session, SessionStatus};
    use super::super::Store;

    fn store_with_running_session() -> (Store, Session) {
        let store = Store::in_memory().unwrap();
        let session = Session::new_running("work", Path::new("/tmp")).with_agent("acp-1");
        store.create_session(&session).unwrap();
        (store, session)
    }

    /// Run `write` and say whether it raised the signal.
    fn raised_by(store: &Store, write: impl FnOnce(&Store)) -> bool {
        let before = store.session_status_signal().raises();
        write(store);
        store.session_status_signal().raises() > before
    }

    #[test]
    fn a_status_write_raises_the_signal_and_a_refused_one_does_not() {
        let (store, session) = store_with_running_session();

        assert!(raised_by(&store, |store| {
            assert!(store
                .transition_from_running(
                    &session.id,
                    SessionStatus::Completed,
                    None,
                    Some(&CompletionReason::TurnComplete),
                )
                .unwrap());
        }));
        // The row is no longer `running`, so the guarded write changes
        // nothing and has nothing to announce.
        assert!(!raised_by(&store, |store| {
            assert!(!store
                .transition_from_running(
                    &session.id,
                    SessionStatus::Cancelled,
                    None,
                    Some(&CompletionReason::Interrupted),
                )
                .unwrap());
        }));
    }

    #[test]
    fn every_way_a_session_ends_or_restarts_raises_the_signal() {
        let (store, session) = store_with_running_session();
        let id = session.id.as_str();
        let app_quit = Some(&CompletionReason::AppQuit);

        // Quit, launch resume, the drain's claim, a rate limit and its
        // auto-resume, a detached claim and its settlement, a disconnect and
        // its two ways out, the unguarded write, and a resume: one chain
        // through every status writer.
        let steps: Vec<(&str, Box<dyn Fn(&Store) -> bool>)> = vec![
            (
                "transition_from_owned_active",
                Box::new(move |s| {
                    s.transition_from_owned_active(
                        id,
                        SessionStatus::Cancelled,
                        None,
                        app_quit,
                        std::process::id(),
                    )
                    .unwrap()
                }),
            ),
            (
                "transition_app_quit_to_queued",
                Box::new(move |s| {
                    // Only a branch session is re-queued; this one has no
                    // branch, so the write is refused and nothing is raised.
                    !s.transition_app_quit_to_queued(id).unwrap()
                }),
            ),
            (
                "transition_to_running",
                Box::new(move |s| s.transition_to_running(id).unwrap()),
            ),
            (
                "transition_running_to_rate_limited",
                Box::new(move |s| {
                    s.transition_running_to_rate_limited(id, None, None, None)
                        .unwrap()
                }),
            ),
            (
                "transition_to_running_with_provider_metadata",
                Box::new(move |s| {
                    s.transition_to_running_with_provider_metadata(id, None)
                        .unwrap()
                }),
            ),
            (
                "transition_from_running (detached)",
                Box::new(move |s| {
                    s.transition_from_running(
                        id,
                        SessionStatus::Error,
                        Some("lost"),
                        Some(&CompletionReason::Detached),
                    )
                    .unwrap()
                }),
            ),
            (
                "finish_detached_recovery",
                Box::new(move |s| {
                    s.finish_detached_recovery(
                        id,
                        SessionStatus::Completed,
                        None,
                        Some(&CompletionReason::TurnComplete),
                    )
                    .unwrap()
                }),
            ),
            (
                "update_session_status",
                Box::new(move |s| {
                    s.update_session_status(id, SessionStatus::Disconnected, None, None)
                        .unwrap();
                    true
                }),
            ),
            (
                "claim_disconnected_session",
                Box::new(move |s| {
                    let observed = s.get_session(id).unwrap().unwrap().updated_at;
                    s.claim_disconnected_session(id, observed).unwrap()
                }),
            ),
            (
                "transition_from_running_observed_at",
                Box::new(move |s| {
                    let observed = s.get_session(id).unwrap().unwrap().updated_at;
                    s.transition_from_running_observed_at(
                        id,
                        observed,
                        SessionStatus::Disconnected,
                        None,
                        None,
                    )
                    .unwrap()
                }),
            ),
            (
                "transition_from_disconnected_observed_at",
                Box::new(move |s| {
                    let observed = s.get_session(id).unwrap().unwrap().updated_at;
                    s.transition_from_disconnected_observed_at(
                        id,
                        observed,
                        SessionStatus::Error,
                        Some("gone"),
                        Some(&CompletionReason::Detached),
                    )
                    .unwrap()
                }),
            ),
            (
                "finish_detached_recovery_observed",
                Box::new(move |s| {
                    let row = s.get_session(id).unwrap().unwrap();
                    s.finish_detached_recovery_observed(
                        id,
                        row.updated_at,
                        row.error_message.as_deref(),
                        SessionStatus::Completed,
                        None,
                        Some(&CompletionReason::TurnComplete),
                    )
                    .unwrap()
                    .is_some()
                }),
            ),
        ];
        for (name, step) in steps {
            let before = store.session_status_signal().raises();
            assert!(step(&store), "{name} should have applied");
            let raised = store.session_status_signal().raises() > before;
            // The one refused write in the chain is the one that must stay
            // quiet.
            assert_eq!(
                raised,
                name != "transition_app_quit_to_queued",
                "{name}: raised = {raised}"
            );
        }

        // The queue's own two writers, on a row that starts queued.
        let queued = Session::new_queued("later");
        store.create_session(&queued).unwrap();
        assert!(raised_by(&store, |s| {
            assert!(s.transition_queued_to_running(&queued.id).unwrap());
        }));
        let skipped = Session::new_queued("never");
        store.create_session(&skipped).unwrap();
        assert!(raised_by(&store, |s| {
            assert!(s
                .transition_from_queued(
                    &skipped.id,
                    SessionStatus::Cancelled,
                    None,
                    Some(&CompletionReason::Interrupted),
                )
                .unwrap());
        }));
    }

    #[test]
    fn deleting_a_session_raises_the_signal() {
        let (store, session) = store_with_running_session();
        assert!(raised_by(&store, |store| {
            store.delete_session(&session.id).unwrap();
        }));
    }

    #[test]
    fn writes_that_leave_the_status_alone_stay_quiet() {
        let (store, session) = store_with_running_session();
        assert!(!raised_by(&store, |store| {
            store
                .update_session_acp_title(&session.id, Some("A title"))
                .unwrap();
            store
                .merge_session_provider_metadata(
                    &session.id,
                    &serde_json::json!({ "usageUpdate": { "used": 1 } }),
                )
                .unwrap();
            store
                .set_session_pre_head_sha(&session.id, Some("abc"))
                .unwrap();
        }));
    }

    #[tokio::test]
    async fn a_raise_before_the_wait_is_kept_and_raises_coalesce() {
        let store = Store::in_memory().unwrap();
        let signal = std::sync::Arc::clone(store.session_status_signal());
        signal.raise();
        signal.raise();
        // The first wait takes the kept raise at once.
        tokio::time::timeout(std::time::Duration::from_secs(5), signal.raised())
            .await
            .expect("a raise made before the wait should wake it");
        // Both raises were one wake-up: nothing is left for a second wait.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), signal.raised())
                .await
                .is_err()
        );
    }
}
