//! A pass: decide and act on every armed wake-up.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use crate::launch_resume::AnswerGate;
use crate::session_commands::ClaimedResume;
use crate::session_runner::SessionRegistry;
use crate::store::{store_blocking_background, Session, Store, WakeupSnapshot};

use super::deliver::{self, Delivery};
use super::evaluate::{decide, drop_reason, Decision, WakeReason};
use super::message::{build_wake_up_message, summarize_targets};

/// What a pass needs from the app, apart from the store and the registry.
/// Functions rather than values so each is read when it matters, and so
/// tests can stand in for the app.
pub(crate) struct PassEnv<G, N, Q, A> {
    /// The current time (ms).
    pub(crate) now: i64,
    /// The time (ms) before which no check-in is delivered: the end of the
    /// service's launch grace (`super::LAUNCH_CHECK_IN_GRACE`).
    pub(crate) check_ins_from: i64,
    /// The launch-resume state (`launch_resume::answer_gate`).
    pub(crate) gate: G,
    /// The note-revision guidance for a session about to be woken
    /// (`session_commands::note_revision_guidance`).
    pub(crate) note_guidance: N,
    /// Whether the app is shutting down.
    pub(crate) quitting: Q,
    /// Told how many wake-ups the pass left armed, once it has looked at
    /// every one it listed. A pass that could not (the app is quitting, the
    /// list could not be read) does not call it: what was armed before
    /// still is, for all it knows.
    pub(crate) left_armed: A,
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
///
/// The pass runs on a timer and nobody is waiting on it, and it is an async
/// task on the runtime's workers. So it makes no store call itself: each
/// step's store work (the list, each row's [`look`], a due row's summaries,
/// its claim and its removal) is handed to the blocking pool in the
/// background lane (`store::store_blocking_background`). A step whose
/// handoff does not finish (the runtime is shutting down) is treated as a
/// read that failed: the row is left armed for a later pass.
///
/// Each handoff is a point at which the pass waits, and in the background
/// lane a read waits for a place even with readers free: on a loaded
/// machine, seconds go by between a row being found due and its session
/// being claimed. What the user does in that time counts. The decision is
/// made a second time in the transaction that claims the session
/// ([`Due::still`]), on the rows as they are then, and a wake-up that is no
/// longer due is left armed for the pass that follows.
pub(crate) async fn run_pass<G, N, Q, A, R, Fut>(
    store: &Arc<Store>,
    registry: &Arc<SessionRegistry>,
    env: PassEnv<G, N, Q, A>,
    resume: R,
) -> PassReport
where
    G: FnOnce() -> AnswerGate,
    N: Fn(&Session) -> String,
    Q: Fn() -> bool,
    A: FnOnce(usize),
    R: Fn(ClaimedResume, String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut report = PassReport::default();
    if (env.quitting)() {
        return report;
    }
    let listed = {
        let store = Arc::clone(store);
        store_blocking_background(move || store.list_session_wakeups()).await
    };
    let wakeups = match listed {
        Ok(Ok(wakeups)) => wakeups,
        Ok(Err(e)) => {
            log::warn!("[session_wakeups] could not list wake-ups: {e}");
            return report;
        }
        Err(e) => {
            log::warn!("[session_wakeups] the list of wake-ups was not read: {e}");
            return report;
        }
    };
    if wakeups.is_empty() {
        (env.left_armed)(0);
        return report;
    }
    // Taken before any session row is read, never after. Launch resume
    // records its answer first and restarts sessions second; a gate older
    // than the rows can only make a quit-ended target look undecided, which
    // waits, while a gate newer than the rows could show a restarted session
    // as the quit left it with its offer answered, which would count as
    // ended.
    let gate = Arc::new((env.gate)());
    let (now, check_ins_from) = (env.now, env.check_ins_from);

    let armed_at_start = wakeups.len();
    // Listed, and gone by the time the pass reached them.
    let mut gone = 0;
    for listed in wakeups {
        let session_id = listed.session_id;
        let looked = {
            let store = Arc::clone(store);
            let gate = Arc::clone(&gate);
            let session_id = session_id.clone();
            store_blocking_background(move || look(&store, &session_id, &gate, now, check_ins_from))
                .await
        };
        let (snapshot, due) = match looked {
            Ok(Looked::Due { snapshot, due }) => (snapshot, Arc::new(due)),
            Ok(Looked::Gone) => {
                gone += 1;
                continue;
            }
            Ok(Looked::Waiting | Looked::Unread) => continue,
            Ok(Looked::Dropped { removed }) => {
                if removed {
                    report.dropped.push(session_id);
                }
                continue;
            }
            Err(e) => {
                log::warn!("[session_wakeups] the wake-up for {session_id} was not read: {e}");
                continue;
            }
        };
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
        let WakeupSnapshot {
            wakeup,
            session,
            targets,
            ..
        } = *snapshot;
        let Some(session) = session else {
            continue;
        };
        let wakeup = Arc::new(wakeup);
        let summaries = {
            let store = Arc::clone(store);
            let gate = Arc::clone(&gate);
            let wakeup = Arc::clone(&wakeup);
            store_blocking_background(move || {
                summarize_targets(&store, &wakeup.targets, &targets, &gate)
            })
            .await
        };
        let summaries = match summaries {
            Ok(summaries) => summaries,
            Err(e) => {
                log::warn!(
                    "[session_wakeups] the sessions {session_id} waits on were not read: {e}"
                );
                continue;
            }
        };
        let reason = due.reason;
        let message = build_wake_up_message(
            &wakeup,
            reason,
            &summaries,
            now,
            &(env.note_guidance)(&session),
        );
        let still_due = {
            let due = Arc::clone(&due);
            move |snapshot: &WakeupSnapshot| due.still(snapshot)
        };
        let delivery = deliver::deliver(
            store, registry, &wakeup, session, message, still_due, &resume,
        )
        .await;
        match delivery {
            Delivery::Delivered => {
                log::info!("[session_wakeups] woke session {session_id} ({reason:?})");
                report.delivered.push(session_id);
            }
            Delivery::Deferred(why) => match due.found_instead() {
                Some(decision) => log::info!(
                    "[session_wakeups] wake-up for {session_id} was not delivered: it was due \
                     ({reason:?}) when the pass read it and is not as its session is claimed \
                     ({decision:?})"
                ),
                None => log::info!(
                    "[session_wakeups] wake-up for {session_id} was not delivered: {why}"
                ),
            },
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
                log::warn!("[session_wakeups] could not try to wake session {session_id}: {why}");
            }
        }
    }
    // Every wake-up a session is no longer waiting on has had its row
    // removed, and each session has one row at most.
    let no_longer_armed = gone + report.delivered.len() + report.dropped.len();
    (env.left_armed)(armed_at_start.saturating_sub(no_longer_armed));
    report
}

/// What a pass found when it looked at one listed wake-up.
enum Looked {
    /// Cleared or delivered since the list was read.
    Gone,
    /// It could not be read (logged). Still armed, for all the pass knows.
    Unread,
    /// Nothing to do yet.
    Waiting,
    /// It was to be removed without waking its session. `removed` is
    /// `false` when the session has armed another since, which is kept.
    Dropped { removed: bool },
    /// It is due: the snapshot the decision was made on, and the decision,
    /// to be asked for again at the claim.
    Due {
        snapshot: Box<WakeupSnapshot>,
        due: Due,
    },
}

/// What a pass decides for a wake-up from its snapshot: [`decide`], with a
/// check-in that falls inside the launch grace left waiting.
fn decide_in_pass(
    snapshot: &WakeupSnapshot,
    gate: &AnswerGate,
    now: i64,
    check_ins_from: i64,
) -> Decision {
    match decide(snapshot, gate, now) {
        // Too soon after launch to report sessions as they stand (see
        // `super::LAUNCH_CHECK_IN_GRACE`). The tick comes back to it.
        Decision::Fire(WakeReason::CheckIn) if now < check_ins_from => Decision::Wait,
        decision => decision,
    }
}

/// A wake-up found due, with what it was decided on, so that the claim can
/// ask whether it still is ([`Self::still`]).
pub(crate) struct Due {
    /// Why it fires. The message the session is woken with says so.
    pub(crate) reason: WakeReason,
    gate: Arc<AnswerGate>,
    /// The pass's clock and launch grace, as the first decision had them.
    now: i64,
    check_ins_from: i64,
    /// What the claim decided instead, when it was not the same.
    found_instead: Mutex<Option<Decision>>,
}

impl Due {
    /// Whether the wake-up is still due, for the same reason, on `snapshot`:
    /// its rows as the claim finds them
    /// (`Store::transition_to_running_for_wakeup`).
    ///
    /// The rule is the one that found it due ([`decide_in_pass`]) with the
    /// same gate and the same clock, so the only thing that can change the
    /// answer is the rows. That is what the claim is asking about: a
    /// follow-up the user sent the session since, queued or being sent,
    /// which goes first; a check-in moved on because the sessions it would
    /// report are being restarted (`super::sessions_restarting`); a target
    /// that is running again. The clock being the pass's also means a
    /// message claimed for sending after the pass began counts as being
    /// sent, whatever the time is by now.
    ///
    /// A wake-up due for another reason than before is not delivered
    /// either: the message was written for this one, and would tell a
    /// session checking in that sessions are still running when the rows
    /// say they have ended. The next pass writes the right one.
    ///
    /// Runs inside the claim's transaction with the write connection held:
    /// no store call, and no log line, which is why what it found is kept
    /// for the pass to report ([`Self::found_instead`]).
    pub(crate) fn still(&self, snapshot: &WakeupSnapshot) -> bool {
        let decision = decide_in_pass(snapshot, &self.gate, self.now, self.check_ins_from);
        let still = decision == Decision::Fire(self.reason);
        if !still {
            *self
                .found_instead
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(decision);
        }
        still
    }

    /// The decision the claim reached in place of this one, if it asked and
    /// the answer had changed.
    fn found_instead(&self) -> Option<Decision> {
        *self
            .found_instead
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Read one listed wake-up as it is now and decide on it, removing it if
/// that is the decision. A due one is handed back to be delivered.
///
/// All of a pass's store work for a row that is not due. It reads and
/// writes the store, so a pass runs it on the blocking pool.
fn look(
    store: &Store,
    session_id: &str,
    gate: &Arc<AnswerGate>,
    now: i64,
    check_ins_from: i64,
) -> Looked {
    let snapshot = match store.session_wakeup_snapshot(session_id) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return Looked::Gone,
        Err(e) => {
            log::warn!("[session_wakeups] could not read the wake-up for {session_id}: {e}");
            return Looked::Unread;
        }
    };
    match decide_in_pass(&snapshot, gate, now, check_ins_from) {
        Decision::Wait => Looked::Waiting,
        // A pass goes by rows alone, and none of the reasons it finds in
        // them is the user's doing.
        Decision::Drop(why) => Looked::Dropped {
            removed: remove(store, &snapshot, why, Dropped::ByTheService),
        },
        Decision::Fire(reason) => Looked::Due {
            snapshot: Box::new(snapshot),
            due: Due {
                reason,
                gate: Arc::clone(gate),
                now,
                check_ins_from,
                found_instead: Mutex::new(None),
            },
        },
    }
}

/// Who a wake-up is being removed for without waking its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dropped {
    /// The service found that nothing will wake the session. If the session
    /// is idle, the turn that armed the wake-up was its last, and the
    /// removal records it as finished
    /// (`Store::give_up_session_wakeup_armed_at`). That is a wake-up that
    /// names nothing to wait on. One whose session was stopped or failed is
    /// dropped the same way and nothing is recorded for it: a stop is not a
    /// finish, and a failure was recorded when it happened.
    ByTheService,
    /// The user stopped the run that has just ended. A stop is not a finish,
    /// whatever status that turn was recorded with.
    ByAStop,
}

/// Remove the wake-up `snapshot` was read from without waking its session,
/// for the reason given. Returns whether it was removed: `false` when the
/// session has armed another since, which is kept.
fn remove(store: &Store, snapshot: &WakeupSnapshot, why: &str, dropped: Dropped) -> bool {
    let session_id = &snapshot.wakeup.session_id;
    let armed_at = snapshot.wakeup.created_at;
    log::info!("[session_wakeups] removing the wake-up for {session_id}: {why}");
    let removed = match dropped {
        Dropped::ByTheService => store.give_up_session_wakeup_armed_at(session_id, armed_at),
        Dropped::ByAStop => store.delete_session_wakeup_armed_at(session_id, armed_at),
    };
    match removed {
        Ok(removed) => removed,
        Err(e) => {
            log::warn!("[session_wakeups] could not remove the wake-up for {session_id}: {e}");
            false
        }
    }
}

/// What [`settle_ended_run`] found for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndedRun {
    /// The session has no wake-up armed.
    NotArmed,
    /// Its wake-up was removed: the run was stopped or it failed
    /// ([`drop_reason`]).
    Removed,
    /// Its wake-up stays armed, for a pass to decide.
    Armed,
}

/// Apply the removal rule to one session's wake-up, for the runner when a
/// run of that session has ended. The same rule a pass applies
/// ([`drop_reason`]), read from the same snapshot, with the one fact a pass
/// does not have: `stop_requested`, whether the user asked for the run to
/// stop.
pub(crate) fn settle_ended_run(store: &Store, session_id: &str, stop_requested: bool) -> EndedRun {
    let snapshot = match store.session_wakeup_snapshot(session_id) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return EndedRun::NotArmed,
        Err(e) => {
            // Left for the next pass, which reads it again.
            log::warn!("[session_wakeups] could not read the wake-up for {session_id}: {e}");
            return EndedRun::Armed;
        }
    };
    // Whatever the reason found, a run the user stopped is the user's stop.
    let dropped = if stop_requested {
        Dropped::ByAStop
    } else {
        Dropped::ByTheService
    };
    match drop_reason(&snapshot, stop_requested) {
        Some(why) if remove(store, &snapshot, why, dropped) => EndedRun::Removed,
        _ => EndedRun::Armed,
    }
}
