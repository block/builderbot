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
//! - [`deliver`](mod@deliver) resumes the session with that prompt and
//!   removes the row.
//! - [`pass`] puts the three together for every armed row, and [`spawn`]
//!   runs a pass whenever something may have changed.
//! - [`arm`](mod@arm) is how a wake-up comes to exist and stops existing on
//!   request. Nothing calls it yet: the MCP tool that does is a separate
//!   change.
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
//! is running, paused, or has a follow-up message queued, and fires after
//! the turn that follows. It is removed without firing when its session is
//! stopped or fails: from then on the user decides what the session does.

pub(crate) mod arm;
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

use pass::{run_pass, PassEnv, PassReport};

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
/// resume.
async fn run_app_pass(
    store: &Arc<Store>,
    registry: &Arc<SessionRegistry>,
    action_executor: &Arc<ActionExecutor>,
    action_registry: &Arc<ActionRegistry>,
    app_handle: &tauri::AppHandle,
) -> PassReport {
    let env = PassEnv {
        now: crate::store::now_timestamp(),
        gate: || crate::launch_resume::answer_gate(app_handle),
        note_guidance: |session: &Session| note_guidance_for(app_handle, session),
        quitting: || crate::app_lifecycle::is_quitting(app_handle),
    };
    run_pass(store, registry, env, |claim, message| {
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
    .await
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
