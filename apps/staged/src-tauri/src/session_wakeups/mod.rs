//! Wake-ups: starting a session again when the sessions it is waiting on
//! end.
//!
//! A project session that has started long-running repo sessions can end its
//! turn instead of polling them. It leaves a wake-up behind (a row in
//! `session_wakeups`, see `store::session_wakeups`) naming the sessions and
//! whether it wants all of them or any one of them to have ended. This
//! module is what acts on those rows:
//!
//! - [`evaluate`] decides, from rows alone, what an armed wake-up should do
//!   now: wait, fire, or be dropped.
//! - [`message`] builds the prompt a woken session gets.
//! - [`deliver`](mod@deliver) claims the session, which removes the row,
//!   and resumes it with that prompt.
//! - [`pass`] puts the three together for every armed row, and [`spawn`]
//!   runs a pass whenever something may have changed.
//! - [`arm`](mod@arm) is how a wake-up comes to exist and stops existing on
//!   request: the body of the project MCP server's
//!   `wake_when_repo_sessions_end` tool (`project_mcp::wake`).
//! - [`changed`] is what a client is told about a session's wake-up, and
//!   [`commands`] is what it can ask and do: read it, and cancel it.
//!
//! The service is level-triggered. A pass re-reads the armed rows and the
//! sessions they name and acts on what it finds, so it does not matter which
//! of the many paths ended a session, whether this process or another Staged
//! process on the same database did it, or whether the app was running at
//! the time. What triggers a pass only decides how soon it happens: the
//! store's session status signal (`store::session_signal`) for this
//! process's writes, a tick for everything else, including the check-in
//! deadline.
//!
//! A wake-up is never delivered into a live turn. It waits while its session
//! is running, paused, or has a follow-up message queued (that last one
//! until its check-in time, unless the message is being sent right then),
//! and fires after the turn that follows. It is removed without firing when
//! its session is stopped or fails: from then on
//! the user decides what the session does. That rule has one statement
//! (`evaluate::drop_reason`) and two callers: a pass, for every way a
//! session can end that its row records, and the runner at the end of a run
//! ([`run_ended`]), which also knows whether the user asked for that run to
//! stop and has the row gone by the time the run's end reaches the user.

pub(crate) mod arm;
pub(crate) mod changed;
pub mod commands;
pub(crate) mod deliver;
pub(crate) mod evaluate;
pub(crate) mod message;
pub(crate) mod pass;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::actions::{ActionExecutor, ActionRegistry};
use crate::session_runner::SessionRegistry;
use crate::store::{Session, Store};

use pass::{run_pass, EndedRun, PassEnv, PassReport};

/// How often a pass runs with nothing signalled. Covers what the status
/// signal cannot see: another Staged process ending a session, and a
/// check-in falling due.
const TICK: Duration = Duration::from_secs(30);

/// How long after a signal a pass waits before it reads. A turn's end is a
/// burst of writes (the status, then the runner letting go of the session,
/// then its follow-up queue draining), and a pass in the middle of the burst
/// only finds it has to come back.
const SETTLE: Duration = Duration::from_millis(250);

/// How long to wait before looking again at a wake-up that was due while the
/// runner still held its session, and how many times in a row. The runner
/// lets go within moments of the status write; past the bound the tick
/// takes over.
const RETRY: Duration = Duration::from_secs(1);
const MAX_RETRIES: u32 = 10;

/// How long after the service starts before it delivers a check-in.
///
/// A check-in reports the sessions that have not ended, and one that fell
/// due while Staged was closed is overdue at the first pass of the next
/// launch. Right then the rows are not yet what they are about to be: the
/// launch offer for the sessions the quit ended may not have been built
/// (once it is, `AnswerGate::holds_check_in` holds the check-in until it is
/// answered, within a bound, and the answer moves it on, see
/// [`sessions_restarting`]), and a session a lost connection left
/// `disconnected` is being settled against its workstation. A turn started
/// on that picture learns nothing it would not learn a moment later, and may
/// act on it.
///
/// Only check-ins wait. A wake-up whose sessions have ended is delivered as
/// soon as the rows say so.
const LAUNCH_CHECK_IN_GRACE: Duration = Duration::from_secs(120);

static SPAWNED: AtomicBool = AtomicBool::new(false);

/// Start the wake-up service: a task that runs a pass whenever the store's
/// session status signal is raised, and on a tick.
///
/// Once per process: a second call does nothing. The task keeps the store it
/// was given, which is the only one there is, since a process starts its
/// store services once (at setup with a compatible store, or after a
/// confirmed reset).
///
/// The first pass waits for a signal or the first tick. Startup raises the
/// signal once its recovery is done (see `lib.rs`), though a pass that ran
/// earlier would do no harm: a session a dead process left `running` is not
/// ended until recovery says so, and one the last quit ended is not ended
/// until the launch offer is answered, which the gate reads from the
/// preferences file whether or not the offer has been built yet.
pub fn spawn(
    store: Arc<Store>,
    registry: Arc<SessionRegistry>,
    action_executor: Arc<ActionExecutor>,
    action_registry: Arc<ActionRegistry>,
    app_handle: tauri::AppHandle,
) {
    if SPAWNED.swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let signal = Arc::clone(store.session_status_signal());
        let check_ins_from =
            crate::store::now_timestamp() + LAUNCH_CHECK_IN_GRACE.as_millis() as i64;
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + TICK, TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut retries = 0;
        loop {
            if retries > 0 {
                tokio::time::sleep(RETRY).await;
            } else {
                tokio::select! {
                    _ = signal.raised() => tokio::time::sleep(SETTLE).await,
                    _ = tick.tick() => {}
                }
            }
            let report = run_app_pass(
                &store,
                &registry,
                &action_executor,
                &action_registry,
                &app_handle,
                check_ins_from,
            )
            .await;
            retries = if report.retry_soon && retries < MAX_RETRIES {
                retries + 1
            } else {
                0
            };
        }
    });
}

/// One pass with the app's own clock, launch-resume state, note guidance and
/// resume. `check_ins_from` is when the launch grace ends
/// ([`LAUNCH_CHECK_IN_GRACE`]).
async fn run_app_pass(
    store: &Arc<Store>,
    registry: &Arc<SessionRegistry>,
    action_executor: &Arc<ActionExecutor>,
    action_registry: &Arc<ActionRegistry>,
    app_handle: &tauri::AppHandle,
    check_ins_from: i64,
) -> PassReport {
    // Taken before the pass reads the rows: a wake-up armed while it runs
    // holds the process activity from that moment (`arm::arm`), and a count
    // the pass made without it must not let that hold go.
    let activity = crate::process_activity::observe_armed_wakeups();
    let env = PassEnv {
        now: crate::store::now_timestamp(),
        check_ins_from,
        gate: || crate::launch_resume::answer_gate(app_handle),
        note_guidance: |session: &Session| note_guidance_for(app_handle, session),
        quitting: || crate::app_lifecycle::is_quitting(app_handle),
        // An armed wake-up is work due later, so the process stays out of
        // App Nap while there is one, and goes back to it when the last is
        // delivered or removed. This is also what takes the hold for the
        // wake-ups an earlier run of the app left armed.
        left_armed: |armed: usize| {
            crate::process_activity::settle_armed_wakeups(activity, armed > 0)
        },
    };
    let report = run_pass(store, registry, env, |claim, message| {
        crate::session_commands::resume_claimed_session_for_store(
            Arc::clone(store),
            Arc::clone(registry),
            Arc::clone(action_executor),
            Arc::clone(action_registry),
            app_handle.clone(),
            claim,
            message,
            Vec::new(),
        )
    })
    .await;
    // Either way the session is no longer waiting as it was. Telling
    // clients reads the store, so it is handed over like the pass's own
    // store work.
    let no_longer_waiting: Vec<String> = report
        .delivered
        .iter()
        .chain(&report.dropped)
        .cloned()
        .collect();
    if !no_longer_waiting.is_empty() {
        let store = Arc::clone(store);
        let app_handle = app_handle.clone();
        if let Err(e) = crate::store::store_blocking_background(move || {
            for session_id in &no_longer_waiting {
                changed::emit_changed(&app_handle, &store, session_id);
            }
        })
        .await
        {
            log::warn!("[session_wakeups] clients were not told what the pass changed: {e}");
        }
    }
    report
}

/// A run of `session_id` has ended and the runner has let go of the session:
/// the runner's call, made for every run.
///
/// `stop_requested` is whether the user asked for the run to stop, as the
/// session's registry entry recorded it; a quit's cancel is not one. Only
/// the runner knows this. A Stop that arrives once the turn's work is done
/// is recorded as `completed`, and so is the agent process exiting under a
/// background hold, which is no Stop at all; the row reads the same for
/// both.
///
/// A run that was stopped or that failed takes the session's wake-up with it
/// here and now, by the rule a pass applies (`evaluate::drop_reason`), so
/// clients hear that the session is no longer waiting along with the news
/// that it stopped. For a run whose row says so (`cancelled`, `error`) a
/// pass would reach the same decision a moment later, from the same row.
///
/// A wake-up that stays armed is looked at by a pass straight away: the turn
/// that just finished may be the one it was waiting behind. The status write
/// that ended the run raised the signal already, but before the runner let
/// go, and a pass that finds the session still held only comes back later.
pub(crate) fn run_ended<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    session_id: &str,
    stop_requested: bool,
) {
    match pass::settle_ended_run(store, session_id, stop_requested) {
        EndedRun::NotArmed => {}
        EndedRun::Removed => changed::emit_changed(app_handle, store, session_id),
        EndedRun::Armed => store.session_status_signal().raise(),
    }
}

/// An answer to the launch offer is about to restart `session_ids`
/// (`launch_resume::begin_answer`). A wake-up that waits on one of them, or
/// whose own session is one of them, gets its check-in moved to no sooner
/// than the shortest check-in a session can ask for
/// ([`evaluate::MIN_CHECK_IN_MINUTES`]) from now, and clients are told.
///
/// A check-in is a time on the clock, and the clock ran while Staged was
/// closed. One that fell due then is held while the offer is open; left
/// where it was, it would be delivered the moment the offer is answered and
/// report sessions restarted seconds ago as `queued`, next to advice about
/// sessions that are stuck. Its turn would learn nothing, and the same turn
/// would follow a waiting session's own resumed turn at once. The time
/// Staged was closed is not time the sessions had to get anywhere, so the
/// wait starts over at its shortest.
///
/// A check-in that is due later than that is left alone, and so is every
/// wake-up the answer does not touch: a dismissal restarts nothing, and the
/// sessions it leaves as the quit ended them are the end of their wait.
pub(crate) fn sessions_restarting<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    session_ids: &[String],
) {
    let not_before = evaluate::check_in_at(
        crate::store::now_timestamp(),
        Some(evaluate::MIN_CHECK_IN_MINUTES),
    );
    for session_id in defer_check_ins(store, session_ids, not_before) {
        changed::emit_changed(app_handle, store, &session_id);
    }
}

/// Move to `not_before` (ms) the check-in of every wake-up that names one of
/// `restarting` or belongs to one of them, where it is due sooner. Returns
/// the sessions whose wake-up was changed.
fn defer_check_ins(store: &Store, restarting: &[String], not_before: i64) -> Vec<String> {
    if restarting.is_empty() {
        return Vec::new();
    }
    let wakeups = match store.list_session_wakeups() {
        Ok(wakeups) => wakeups,
        Err(e) => {
            log::warn!("[session_wakeups] could not list wake-ups: {e}");
            return Vec::new();
        }
    };
    let mut deferred = Vec::new();
    for wakeup in wakeups {
        let touched = restarting.contains(&wakeup.session_id)
            || wakeup
                .targets
                .iter()
                .any(|target| restarting.contains(&target.session_id));
        if !touched {
            continue;
        }
        match store.defer_session_wakeup_check_in(&wakeup.session_id, not_before) {
            Ok(true) => {
                log::info!(
                    "[session_wakeups] the check-in for {} waits for the sessions being restarted",
                    wakeup.session_id
                );
                deferred.push(wakeup.session_id);
            }
            Ok(false) => {}
            Err(e) => log::warn!(
                "[session_wakeups] could not move the check-in for {}: {e}",
                wakeup.session_id
            ),
        }
    }
    deferred
}

/// Whether the session has a wake-up armed. A failed read counts as none.
pub(crate) fn is_armed(store: &Store, session_id: &str) -> bool {
    match store.get_session_wakeup(session_id) {
        Ok(wakeup) => wakeup.is_some(),
        Err(e) => {
            log::warn!("[session_wakeups] could not read the wake-up for {session_id}: {e}");
            false
        }
    }
}

/// The note-revision guidance a woken session gets: what a note follow-up
/// sent from the app would carry for the same session.
fn note_guidance_for(app_handle: &tauri::AppHandle, session: &Session) -> String {
    let pikchr_grammar_reference =
        crate::session_commands::local_pikchr_grammar_reference(app_handle);
    let note_draft_path =
        crate::note_draft::prompt_draft_path(&session.id, crate::note_draft::DraftLocation::Local);
    crate::session_commands::note_revision_guidance(
        &pikchr_grammar_reference,
        crate::session_commands::local_note_pikchr_tools_available(true, None),
        &note_draft_path,
    )
}
