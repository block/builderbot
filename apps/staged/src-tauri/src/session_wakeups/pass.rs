//! A pass: decide and act on every armed wake-up.

use std::future::Future;
use std::sync::Arc;

use crate::launch_resume::AnswerGate;
use crate::session_commands::ClaimedResume;
use crate::session_runner::SessionRegistry;
use crate::store::{Session, Store};

use super::deliver::{self, Delivery};
use super::evaluate::{decide, Decision};
use super::message::{build_wake_up_message, summarize_targets};

/// What a pass needs from the app, apart from the store and the registry.
/// Functions rather than values so each is read when it matters, and so
/// tests can stand in for the app.
pub(crate) struct PassEnv<G, N, Q> {
    /// The current time (ms).
    pub(crate) now: i64,
    /// The launch-resume state (`launch_resume::answer_gate`).
    pub(crate) gate: G,
    /// The note-revision guidance for a session about to be woken
    /// (`session_commands::note_revision_guidance`).
    pub(crate) note_guidance: N,
    /// Whether the app is shutting down.
    pub(crate) quitting: Q,
}

/// What a pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PassReport {
    /// The sessions woken.
    pub(crate) delivered: Vec<String>,
    /// The sessions whose wake-up was removed without waking them.
    pub(crate) dropped: Vec<String>,
    /// A wake-up was due but the runner had not yet let go of its session;
    /// another pass should follow shortly.
    pub(crate) retry_soon: bool,
}

/// Decide and act on every armed wake-up, oldest first.
///
/// `resume` finishes a claimed resume (see [`deliver::deliver`]). Deliveries
/// are made one at a time: a resume is claimed and launched before the next
/// row is read.
///
/// Nothing is delivered once the app is quitting. A session started then
/// would be cut off by the quit and offered back at the next launch; left
/// alone, its wake-up is simply still armed at that launch.
pub(crate) async fn run_pass<G, N, Q, R, Fut>(
    store: &Arc<Store>,
    registry: &Arc<SessionRegistry>,
    env: PassEnv<G, N, Q>,
    resume: R,
) -> PassReport
where
    G: FnOnce() -> AnswerGate,
    N: Fn(&Session) -> String,
    Q: Fn() -> bool,
    R: Fn(ClaimedResume, String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut report = PassReport::default();
    if (env.quitting)() {
        return report;
    }
    let wakeups = match store.list_session_wakeups() {
        Ok(wakeups) => wakeups,
        Err(e) => {
            log::warn!("[session_wakeups] could not list wake-ups: {e}");
            return report;
        }
    };
    if wakeups.is_empty() {
        return report;
    }
    // Taken before any session row is read, never after. Launch resume
    // records its answer first and restarts sessions second; a gate older
    // than the rows can only make a quit-ended target look undecided, which
    // waits, while a gate newer than the rows could show a restarted session
    // as the quit left it with its offer answered, which would count as
    // ended.
    let gate = (env.gate)();

    for listed in wakeups {
        let session_id = listed.session_id;
        let snapshot = match store.session_wakeup_snapshot(&session_id) {
            Ok(Some(snapshot)) => snapshot,
            // Cleared or delivered since the list was read.
            Ok(None) => continue,
            Err(e) => {
                log::warn!("[session_wakeups] could not read the wake-up for {session_id}: {e}");
                continue;
            }
        };
        match decide(&snapshot, &gate, env.now) {
            Decision::Wait => {}
            Decision::Drop(why) => {
                log::info!("[session_wakeups] removing the wake-up for {session_id}: {why}");
                match store.delete_session_wakeup_armed_at(&session_id, snapshot.wakeup.created_at)
                {
                    Ok(true) => report.dropped.push(session_id),
                    Ok(false) => {}
                    Err(e) => log::warn!(
                        "[session_wakeups] could not remove the wake-up for {session_id}: {e}"
                    ),
                }
            }
            Decision::Fire(reason) => {
                if (env.quitting)() {
                    return report;
                }
                // The row reads `completed` from the moment the turn's last
                // write lands, a little before the runner has let go of the
                // session. A resume claimed in that window would start a run
                // beside one that is still finishing.
                if registry.is_live(&session_id) {
                    report.retry_soon = true;
                    continue;
                }
                let Some(session) = snapshot.session else {
                    continue;
                };
                let summaries =
                    summarize_targets(store, &snapshot.wakeup.targets, &snapshot.targets, &gate);
                let message = build_wake_up_message(
                    &snapshot.wakeup,
                    reason,
                    &summaries,
                    env.now,
                    &(env.note_guidance)(&session),
                );
                let delivery =
                    deliver::deliver(store, registry, &snapshot.wakeup, session, message, &resume)
                        .await;
                match delivery {
                    Delivery::Delivered => {
                        log::info!("[session_wakeups] woke session {session_id} ({reason:?})");
                        report.delivered.push(session_id);
                    }
                    Delivery::Deferred(why) => {
                        log::info!("[session_wakeups] wake-up for {session_id} stays armed: {why}");
                    }
                    Delivery::NotResumable(why) => {
                        log::warn!(
                            "[session_wakeups] removed the wake-up for {session_id}, which \
                             cannot be resumed: {why}"
                        );
                        report.dropped.push(session_id);
                    }
                    Delivery::Failed(why) => {
                        log::warn!(
                            "[session_wakeups] waking session {session_id} failed; its wake-up \
                             was removed: {why}"
                        );
                        report.dropped.push(session_id);
                    }
                    Delivery::Errored(why) => {
                        log::warn!(
                            "[session_wakeups] could not try to wake session {session_id}: {why}"
                        );
                    }
                }
            }
        }
    }
    report
}
