//! Stops that reach a run after it has decided how it ends.
//!
//! A run reads its cancel token once to choose its terminal state, but its
//! registry entry stays in place until after the write that records it (the
//! stranded-session sweep needs it there). A Stop landing in that stretch is
//! answered `true` by the entry and writes nothing, trusting the run to
//! record it. Two points honour that trust:
//!
//! - **Before the write** ([`terminal_decision_after_late_stop`]): the run
//!   reads the token once more and the Stop replaces whatever it had decided.
//! - **After the write** ([`deregister_paused_run`]): for a terminal row there
//!   is nothing left to stop. A row paused for rate-limit recovery, or for
//!   a network failure under the same pause, is not terminal — the scheduler
//!   restarts it — so the run reads the Stop out as it deregisters and ends
//!   the row.
//!
//! A terminal row keeps what its turn earned, but the Stop still means that
//! nothing further should start in the session. [`deregister_finished_run`]
//! reads it out for the one thing that would otherwise start by itself: a
//! wake-up the session armed.

use super::{RateLimitRecovery, RegistrationEpoch, SessionRegistry};
use crate::store::{CompletionReason, SessionStatus, Store};

/// What a finishing run records: the status, the error message, the
/// completion reason, and the rate-limit recovery details when the status is
/// `paused`. The write that follows pauses the row exactly when the recovery
/// details are present.
pub(super) type TerminalDecision = (
    &'static str,
    Option<String>,
    CompletionReason,
    Option<RateLimitRecovery>,
);

/// The decision a run records given `late_stop`: the reason of a Stop that
/// landed after the run read its token to decide, or `None` when there was
/// none.
///
/// A late Stop replaces the whole decision, the recovery details included.
/// Dropping only the status, error and reason left a rate-limited decision
/// half-replaced: the write still paused the row with its retry bookkeeping
/// while the event said `cancelled`, so the UI showed a stopped session the
/// scheduler restarted at the reset time.
pub(super) fn terminal_decision_after_late_stop(
    decided: TerminalDecision,
    late_stop: Option<CompletionReason>,
) -> TerminalDecision {
    match late_stop {
        Some(reason) => ("cancelled", None, reason, None),
        None => decided,
    }
}

/// Deregister a run whose terminal write paused its session for rate-limit
/// recovery, ending the row as `cancelled` if a Stop reached the run's entry
/// after it decided. Returns whether it did; the caller then skips its own
/// `paused` announcement and queue drain, which the cancel has replaced.
///
/// The read and the removal happen under one lock
/// ([`SessionRegistry::deregister_reporting_cancellation_of`]), so a Stop
/// either reached the entry first and is reported here, or finds no entry
/// and takes `cancel_session_impl`'s fallback, which handles a paused row
/// itself. Either way it is recorded once.
///
/// A quit's cancel is no Stop: the row stays `paused`, like every other
/// paused session a quit leaves for the scheduler to resume after relaunch.
///
/// The row is read back first because the shared cancel's write is not
/// guarded on the status. A manual Resume that won the paused row since the
/// pause write owns it now, and the Stop was aimed at the turn that just
/// ended (see [`SessionRegistry::mark_finished`]). The rate-limit scheduler
/// cannot have claimed it: the earliest retry is seconds out.
pub(super) fn deregister_paused_run<R: tauri::Runtime>(
    store: &Store,
    registry: &SessionRegistry,
    app_handle: &tauri::AppHandle<R>,
    session_id: &str,
    epoch: RegistrationEpoch,
) -> bool {
    let Some(reason) = registry
        .deregister_reporting_cancellation_of(session_id, epoch)
        .filter(|reason| *reason != CompletionReason::AppQuit)
    else {
        return false;
    };
    let still_paused = store
        .get_session(session_id)
        .ok()
        .flatten()
        .is_some_and(|session| {
            session.status == SessionStatus::Paused
                && session.completion_reason == Some(CompletionReason::RateLimited)
        });
    if !still_paused {
        return false;
    }
    log::info!("Session {session_id} was stopped as it paused for a rate limit; cancelling it");
    // The kick is this run's terminal-state drain: the caller skips its own.
    crate::session_commands::cancel_session_without_runner(
        store,
        app_handle,
        session_id,
        reason,
        crate::session_queue::KickSource::TerminalState,
    );
    true
}

/// Deregister a run whose terminal write is done, and say whether the user
/// asked for it to stop: its entry had accepted a cancellation, and not a
/// quit's.
///
/// The read and the removal happen under one lock, as in
/// [`deregister_paused_run`], so this sees every Stop the entry answered
/// `true`: the one the run's own terminal decision recorded as `cancelled`,
/// one the late-Stop check folded in, and one that landed after the write,
/// which changed no row because the turn was over
/// (`completed_turn_survives_late_cancel`). The row cannot tell that last
/// one from a turn nobody stopped, and the row of a turn whose agent process
/// exited under a background hold reads `hold_stopped` with no Stop at all.
/// So what must not start after a Stop is decided by this answer, not by the
/// row: `session_wakeups::run_ended` removes the session's wake-up on it.
///
/// `false` when a successor has taken the id over (see
/// [`RegistrationEpoch`]): the entry is the successor's, and so is any Stop
/// on it.
pub(super) fn deregister_finished_run(
    registry: &SessionRegistry,
    session_id: &str,
    epoch: RegistrationEpoch,
) -> bool {
    registry
        .deregister_reporting_cancellation_of(session_id, epoch)
        .is_some_and(|reason| reason != CompletionReason::AppQuit)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use tauri::Listener;

    use super::*;
    use crate::store::{Branch, PipelineExecution, PipelineKind, Project, Session};

    /// 2026-11-12T08:00:00Z, an hour before [`RESETS_AT`].
    const NOW_MS: i64 = 1_794_470_400_000;
    const RESETS_AT: &str = "2026-11-12T09:00:00Z";

    fn paused_decision() -> TerminalDecision {
        (
            "paused",
            Some("rate limit".to_string()),
            CompletionReason::RateLimited,
            Some(RateLimitRecovery {
                resets_at: Some(RESETS_AT.to_string()),
                kind: Some("five_hour".to_string()),
            }),
        )
    }

    /// The first half of the fix. The rebinding used to cover the status,
    /// error and reason only, so a Stop that landed after a rate-limit error
    /// settled left the recovery set and the write paused the row.
    #[test]
    fn a_late_stop_replaces_a_rate_limited_decision_and_drops_its_recovery() {
        for reason in [
            CompletionReason::Interrupted,
            CompletionReason::ProjectSessionInterrupted,
        ] {
            assert_eq!(
                terminal_decision_after_late_stop(paused_decision(), Some(reason.clone())),
                ("cancelled", None, reason, None),
            );
        }
        // Unchanged for the decisions it already covered.
        assert_eq!(
            terminal_decision_after_late_stop(
                ("completed", None, CompletionReason::TurnComplete, None),
                Some(CompletionReason::Interrupted),
            ),
            ("cancelled", None, CompletionReason::Interrupted, None),
        );
    }

    #[test]
    fn no_late_stop_leaves_the_decision_unchanged() {
        assert_eq!(
            terminal_decision_after_late_stop(paused_decision(), None),
            paused_decision(),
        );
        let failed: TerminalDecision = (
            "error",
            Some("boom".to_string()),
            CompletionReason::Crashed,
            None,
        );
        assert_eq!(
            terminal_decision_after_late_stop(failed.clone(), None),
            failed
        );
    }

    fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("failed to build mock app")
    }

    /// A run at the point `finish_session_run` deregisters it after a pause:
    /// registered, marked finished, and its row paused by the real pause
    /// write, bookkeeping included. A push is queued behind the session.
    struct PausedRun {
        store: Arc<Store>,
        registry: SessionRegistry,
        session_id: String,
        epoch: RegistrationEpoch,
        dependent_push_id: String,
    }

    fn paused_run() -> PausedRun {
        paused_run_for(Some(RESETS_AT), "five_hour")
    }

    /// A run paused because its prompt failed on the network: the same pause
    /// with the network kind and no reset time.
    fn network_paused_run() -> PausedRun {
        paused_run_for(None, crate::rate_limit_scheduler::NETWORK_PAUSE_KIND)
    }

    fn paused_run_for(resets_at: Option<&str>, kind: &str) -> PausedRun {
        let store = Arc::new(Store::in_memory().unwrap());
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();
        let session = Session::new_running("rebase", Path::new("/tmp")).with_branch(&branch.id);
        store.create_session(&session).unwrap();
        let mut push = Session::new_queued("push").with_branch(&branch.id);
        push.pipeline = Some(
            PipelineExecution::from_steps(&[])
                .with_kind(PipelineKind::Push)
                .with_depends_on_session_id(Some(session.id.clone())),
        );
        store.create_session(&push).unwrap();

        let registry = SessionRegistry::new();
        let (_token, epoch) = registry.register(&session.id);
        registry.mark_finished(&session.id, epoch);
        assert!(crate::rate_limit_scheduler::pause_for_rate_limit(
            &store,
            None,
            &session.id,
            Some("rate limit"),
            resets_at,
            Some(kind),
            NOW_MS,
        )
        .unwrap());
        PausedRun {
            store,
            registry,
            session_id: session.id,
            epoch,
            dependent_push_id: push.id,
        }
    }

    impl PausedRun {
        fn row(&self) -> Session {
            self.store.get_session(&self.session_id).unwrap().unwrap()
        }

        fn deregister(&self, app: &tauri::App<tauri::test::MockRuntime>) -> bool {
            let cancelled = deregister_paused_run(
                &self.store,
                &self.registry,
                app.handle(),
                &self.session_id,
                self.epoch,
            );
            assert!(
                !self.registry.is_live(&self.session_id),
                "the run's entry is gone whether or not a Stop was recorded"
            );
            cancelled
        }

        fn assert_still_paused_for_auto_resume(&self) {
            let row = self.row();
            assert_eq!(row.status, SessionStatus::Paused);
            assert_eq!(row.completion_reason, Some(CompletionReason::RateLimited));
            assert_eq!(row.rate_limit_resets_at.as_deref(), Some(RESETS_AT));
            assert_eq!(
                self.store.get_rate_limited_paused_sessions().unwrap().len(),
                1,
                "the scheduler still lists the row"
            );
            assert_eq!(
                self.store
                    .get_session(&self.dependent_push_id)
                    .unwrap()
                    .unwrap()
                    .status,
                SessionStatus::Queued
            );
        }
    }

    /// The second half of the fix. The entry answers a Stop `true` until the
    /// deregister, so one landing after the late-Stop check wrote nothing and
    /// was dropped, and the scheduler restarted the stopped session at the
    /// reset time.
    #[test]
    fn a_stop_accepted_after_the_pause_write_cancels_the_paused_row() {
        for reason in [
            CompletionReason::Interrupted,
            CompletionReason::ProjectSessionInterrupted,
        ] {
            let run = paused_run();
            let paused_row = run.row();
            assert_eq!(paused_row.status, SessionStatus::Paused);
            assert!(
                paused_row.provider_metadata.is_some(),
                "the pause write lands with its retry bookkeeping"
            );
            // The Stop: accepted by the entry, so it writes nothing itself.
            assert!(run
                .registry
                .cancel_with_completion_reason(&run.session_id, reason.clone()));
            assert_eq!(run.row().status, SessionStatus::Paused);

            let app = mock_app();
            let events = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
            let seen = Arc::clone(&events);
            app.handle()
                .listen_any("session-status-changed", move |event| {
                    seen.lock()
                        .unwrap()
                        .push(serde_json::from_str(event.payload()).unwrap());
                });

            assert!(run.deregister(&app));

            let row = run.row();
            assert_eq!(row.status, SessionStatus::Cancelled);
            assert_eq!(row.completion_reason, Some(reason.clone()));
            assert_eq!(row.rate_limit_resets_at, None);
            assert_eq!(row.rate_limit_kind, None);
            // As for a UI Stop on a paused row, the retry bookkeeping stays
            // in the provider metadata; nothing reads it off a cancelled row.
            assert_eq!(row.provider_metadata, paused_row.provider_metadata);
            // The scheduler neither lists the row nor wins its claim.
            assert!(run
                .store
                .get_rate_limited_paused_sessions()
                .unwrap()
                .is_empty());
            assert!(!run
                .store
                .transition_to_running_with_provider_metadata(&run.session_id, None)
                .unwrap());
            // Work gated on the session is settled, as a UI Stop settles it.
            assert_eq!(
                run.store
                    .get_session(&run.dependent_push_id)
                    .unwrap()
                    .unwrap()
                    .status,
                SessionStatus::Cancelled
            );
            // The cancel announces itself, in place of the run's `paused`.
            let events = events.lock().unwrap().clone();
            let event = events
                .iter()
                .find(|event| event["sessionId"] == run.session_id.as_str())
                .unwrap_or_else(|| panic!("no status event for the stopped session: {events:?}"));
            assert_eq!(event["status"], "cancelled");
            assert_eq!(event["completionReason"], reason.as_str());
            assert!(event["rateLimitResetsAt"].is_null());
            assert!(event["rateLimitKind"].is_null());
        }
    }

    /// A network pause is the same pause, so a Stop on either side of its
    /// write ends the row `cancelled` and the scheduler never restarts it.
    #[test]
    fn a_stop_during_a_network_pause_write_still_ends_cancelled() {
        // Before the write: the Stop replaces the decision, recovery included.
        let decided: TerminalDecision = (
            "paused",
            Some("Can't reach the API server".to_string()),
            CompletionReason::RateLimited,
            Some(RateLimitRecovery {
                resets_at: None,
                kind: Some(crate::rate_limit_scheduler::NETWORK_PAUSE_KIND.to_string()),
            }),
        );
        assert_eq!(
            terminal_decision_after_late_stop(decided, Some(CompletionReason::Interrupted)),
            ("cancelled", None, CompletionReason::Interrupted, None)
        );

        // After the write: the deregister reads the Stop out and ends the row.
        let run = network_paused_run();
        assert_eq!(run.row().status, SessionStatus::Paused);
        assert_eq!(run.row().rate_limit_kind.as_deref(), Some("network"));
        assert!(run.registry.cancel(&run.session_id));

        assert!(run.deregister(&mock_app()));

        let row = run.row();
        assert_eq!(row.status, SessionStatus::Cancelled);
        assert_eq!(row.completion_reason, Some(CompletionReason::Interrupted));
        assert!(
            run.store
                .get_rate_limited_paused_sessions()
                .unwrap()
                .is_empty(),
            "the scheduler no longer lists the row"
        );
    }

    /// With no Stop, a network-paused row stays for the scheduler.
    #[test]
    fn a_network_paused_run_no_stop_reached_stays_paused() {
        let run = network_paused_run();

        assert!(!run.deregister(&mock_app()));

        let row = run.row();
        assert_eq!(row.status, SessionStatus::Paused);
        assert_eq!(row.completion_reason, Some(CompletionReason::RateLimited));
        assert_eq!(row.rate_limit_kind.as_deref(), Some("network"));
        assert_eq!(
            run.store.get_rate_limited_paused_sessions().unwrap().len(),
            1
        );
    }

    /// The ordinary pause: no Stop reached the entry, so the row is left for
    /// the scheduler and the caller goes on to announce `paused`.
    #[test]
    fn a_paused_run_no_stop_reached_stays_paused() {
        let run = paused_run();

        assert!(!run.deregister(&mock_app()));

        run.assert_still_paused_for_auto_resume();
    }

    /// A quit cancels every registered session. It is no Stop: the paused
    /// row waits for the scheduler after relaunch, like any other paused
    /// session a quit leaves behind.
    #[test]
    fn a_quit_after_the_pause_write_leaves_the_row_paused() {
        let run = paused_run();
        assert!(run
            .registry
            .cancel_with_completion_reason(&run.session_id, CompletionReason::AppQuit));

        assert!(!run.deregister(&mock_app()));

        run.assert_still_paused_for_auto_resume();
    }

    /// The shared cancel's write is not guarded on the status, so the row is
    /// read back first: a Resume that took the paused row since the pause
    /// write owns it, and the Stop was aimed at the turn that just ended.
    #[test]
    fn a_stop_does_not_cancel_a_row_a_resume_took_since_the_pause() {
        let run = paused_run();
        assert!(run.registry.cancel(&run.session_id));
        assert!(run
            .store
            .transition_to_running_with_provider_metadata(&run.session_id, None)
            .unwrap());

        assert!(!run.deregister(&mock_app()));

        assert_eq!(run.row().status, SessionStatus::Running);
        assert_eq!(
            run.store
                .get_session(&run.dependent_push_id)
                .unwrap()
                .unwrap()
                .status,
            SessionStatus::Queued
        );
    }

    /// `finish_session_run` needs a concrete app runtime and a live agent
    /// run to drive, so its use of the two functions above is pinned by
    /// source text, like `rate_limit_scheduler`'s
    /// `run_tick_holds_liveness_before_its_claim`: the late Stop is folded
    /// into the decision before the write, the pause branch deregisters
    /// through `deregister_paused_run` after it, and that comes before the
    /// `paused` announcement it replaces.
    #[test]
    fn finish_session_run_records_a_late_stop_on_both_sides_of_the_pause_write() {
        let source = include_str!("../session_runner.rs");
        let start = "fn finish_session_run(";
        let body = &source[source.find(start).expect(start)..];
        let body = &body[..body.find("\n}\n").expect("end of finish_session_run")];
        let position = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("`finish_session_run` must contain `{needle}`"))
        };

        let late_stop = position("late_stop::terminal_decision_after_late_stop(");
        let pause_write = position("crate::rate_limit_scheduler::pause_for_rate_limit(");
        let deregister = position("late_stop::deregister_paused_run(");
        let announce = position("emit_status(");
        assert!(
            late_stop < pause_write,
            "a late Stop must replace the decision before the pause write reads it"
        );
        assert!(
            pause_write < deregister,
            "the Stop is read out with the deregister that follows the pause write"
        );
        assert!(
            deregister < announce,
            "a paused row a Stop ended must not then be announced as `paused`"
        );
        // The pause branch has no other way out of the registry: the other
        // branch's deregister there would leave a stopped row `paused`.
        let pause_branch = &body[position("if transitioned && rate_limit_recovery.is_some() {")..];
        let finished_deregister = pause_branch
            .find("late_stop::deregister_finished_run(")
            .expect("the non-pause branch deregisters through `deregister_finished_run`");
        assert!(
            pause_branch[..finished_deregister].contains("late_stop::deregister_paused_run("),
            "the pause branch must deregister through `deregister_paused_run`"
        );
        // Neither branch drops the Stop its entry accepted: a plain
        // `deregister` would, and the Stop is what removes a wake-up the row
        // does not show as stopped.
        assert!(
            !body.contains("registry.deregister("),
            "`finish_session_run` must read the accepted Stop out when it deregisters"
        );
        let wakeup_settled = pause_branch[finished_deregister..]
            .find("crate::session_wakeups::run_ended(")
            .expect("the run's end is reported to the wake-up service after the deregister");
        assert!(
            pause_branch[finished_deregister + wakeup_settled..].contains("stop_requested,"),
            "the wake-up service must be told whether the run was stopped"
        );
    }

    /// A run at the point `finish_session_run` deregisters it after a
    /// terminal write: registered and marked finished.
    fn finished_run(registry: &SessionRegistry) -> RegistrationEpoch {
        let (_token, epoch) = registry.register("finished");
        registry.mark_finished("finished", epoch);
        epoch
    }

    /// A Stop pressed while a finished turn is being recorded changes no
    /// row, so the deregister is where it is read out. It used to be dropped
    /// there, and a wake-up the session had armed stayed armed and could
    /// start a new turn at once.
    #[test]
    fn a_stop_accepted_after_the_terminal_write_is_reported_at_the_deregister() {
        for reason in [
            CompletionReason::Interrupted,
            CompletionReason::ProjectSessionInterrupted,
        ] {
            let registry = SessionRegistry::new();
            let epoch = finished_run(&registry);
            assert!(registry.cancel_with_completion_reason("finished", reason));

            assert!(deregister_finished_run(&registry, "finished", epoch));
            assert!(!registry.is_live("finished"));
        }
    }

    #[test]
    fn a_run_nobody_stopped_reports_no_stop_at_the_deregister() {
        let registry = SessionRegistry::new();
        let epoch = finished_run(&registry);

        assert!(!deregister_finished_run(&registry, "finished", epoch));
        assert!(!registry.is_live("finished"));
    }

    /// A quit cancels every registered session and is no Stop: what the
    /// session had waiting for it is still there at the next launch.
    #[test]
    fn a_quit_is_not_reported_as_a_stop_at_the_deregister() {
        let registry = SessionRegistry::new();
        let epoch = finished_run(&registry);
        assert!(registry.cancel_with_completion_reason("finished", CompletionReason::AppQuit));

        assert!(!deregister_finished_run(&registry, "finished", epoch));
        assert!(!registry.is_live("finished"));
    }

    /// A Resume that won the row since the terminal write registered a
    /// successor under the same id. Its entry stays, and a Stop on it is its
    /// own to report.
    #[test]
    fn a_successors_entry_is_left_alone_and_its_stop_is_not_reported() {
        let registry = SessionRegistry::new();
        let epoch = finished_run(&registry);
        let (_token, successor) = registry.register("finished");
        assert!(registry.cancel("finished"));

        assert!(!deregister_finished_run(&registry, "finished", epoch));
        assert!(registry.is_live("finished"));
        assert!(deregister_finished_run(&registry, "finished", successor));
    }
}
