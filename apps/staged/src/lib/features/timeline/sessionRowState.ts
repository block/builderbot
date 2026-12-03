/**
 * Row state shared by the two lists that render session-backed timeline rows:
 * a branch card's timeline (BranchTimeline) and a project's notes list
 * (ProjectSection). Both mount the same TimelineRow; these rules decide what
 * each parent hands it, so a session reads the same in either place.
 *
 * Branch-only gates stay with the branch timeline. A branch has a single
 * worktree, so it withholds Resume while any session on it is running; project
 * sessions run side by side and have no such gate.
 */

import { awaitsLanding, hasLanded, isImplementingPhase } from '../../shared/independentPhase';
import { isSessionInFlight } from '../../shared/sessionStatus';
import { isResumableReason, type IndependentPhase, type SessionWakeup } from '../../types';
import { isWaitingOnWakeup } from '../sessions/sessionWakeup';

/**
 * The prompt a row's Resume button sends to the session it resumes: the one
 * every Resume button sends.
 */
export { RESUME_PROMPT as RESUME_ROW_PROMPT } from '../../shared/resumePrompt';

/**
 * What a session row shows: waiting in the branch queue, running, finished
 * without writing its artifact, or done.
 */
export type SessionRowPhase = 'queued' | 'running' | 'failed' | 'done';

/**
 * The phase of a note row. A disconnected session is still in flight on its
 * workstation, so it reads as running. A note whose session has finished but
 * whose content is still empty failed: the session ended without writing the
 * note.
 * A note with no session is a note the user wrote, so it is always done.
 *
 * `wakeup` is the session's wake-up, for a project session; a branch note's
 * session has none. A session waiting on one (`isWaitingOnWakeup`) ended its
 * turn to wait for repo sessions, and Staged starts its next turn when they
 * end. Its work is still going on in those sessions, so its row reads as
 * running whether or not it has written its note: not as failed, when the
 * note is still empty, and not as done, when it is not. The wait is not a
 * phase of its own and is not spelled out on the row; the chat pane says
 * what the session waits on.
 */
export function noteRowPhase(
  note: {
    sessionId?: string | null;
    sessionStatus?: string | null;
    content?: string | null;
  },
  wakeup?: SessionWakeup | null
): SessionRowPhase {
  if (note.sessionStatus === 'queued') return 'queued';
  if (isSessionInFlight(note.sessionStatus)) return 'running';
  if (note.sessionId && isWaitingOnWakeup(note.sessionStatus, wakeup)) return 'running';
  if (note.sessionId && !note.content?.trim()) return 'failed';
  return 'done';
}

/** Whether a row shows its session as at work: queued or running. */
export function isActiveRowPhase(phase: SessionRowPhase): boolean {
  return phase === 'queued' || phase === 'running';
}

/**
 * Whether a row offers Resume: it has a session, the session ended for a
 * resumable reason, the row isn't being deleted, and the session isn't
 * queued or running already. A session waiting to be woken reads as running
 * (`noteRowPhase`), so it offers none either: Staged resumes it.
 *
 * Completed rows count too. A note written by a turn whose background hold was
 * stopped (`hold_stopped`, `held_until_cap`) is done and still worth nudging.
 */
export function canResumeRow(row: {
  sessionId?: string | null;
  completionReason?: string | null;
  deleting?: boolean;
  phase: SessionRowPhase;
}): boolean {
  if (!row.sessionId || row.deleting) return false;
  if (isActiveRowPhase(row.phase)) return false;
  return isResumableReason(row.completionReason);
}

/** What a branch row's resume button does, when it has one. */
export type BranchRowResumeOffer = 'resume' | 'retry-integration';

/**
 * What a branch timeline row offers to pick its session back up, or null
 * when it offers nothing.
 *
 * - A serial session is resumed where it stopped, in the branch's worktree.
 *   That is withheld while another session is at work there.
 * - An independent commit session that stopped while implementing is resumed
 *   in its own worktree, beside whatever the branch is doing. It takes a
 *   parallel slot, so it is withheld while those are full.
 * - One that stopped or failed while landing, or while waiting to, is not
 *   resumed where it stopped. Retrying puts it back on the branch's queue,
 *   which is safe whatever the branch is doing, so it is never withheld. It
 *   is offered for any ending, not only a resumable one: a landing that did
 *   not pass its checks ends as an error with its turn complete. The row
 *   reads `failed` the first time a session lands, when it has no commit on
 *   the branch yet, and `done` when it was continued after landing and is
 *   landing again: the commit the row shows is the earlier one.
 * - One that has landed is resumed by starting it over in a new worktree of
 *   its own, so it is held to the parallel slots like one that is
 *   implementing, and not to the branch's worktree.
 *
 * A free slot is all the backend asks of either of those two when the user
 * resumes the session itself (Rust `claim_direct_resume` for one that is
 * implementing, `direct_restart_waits` for one that has landed). An
 * implementation still queued on the branch does not withhold the offer:
 * the resumed session takes the slot, and the queued one starts on the next.
 */
export function branchRowResumeOffer(
  row: {
    sessionId?: string | null;
    completionReason?: string | null;
    deleting?: boolean;
    phase: SessionRowPhase;
    independentPhase?: IndependentPhase | null;
  },
  branch: {
    /** A session is running in the branch's own worktree. */
    worktreeSessionRunning: boolean;
    /** The branch has room for one more session implementing in parallel. */
    parallelSlotFree: boolean;
  }
): BranchRowResumeOffer | null {
  if (!row.sessionId || row.deleting) return null;
  if (awaitsLanding(row.independentPhase)) {
    return row.phase === 'failed' || row.phase === 'done' ? 'retry-integration' : null;
  }
  if (!canResumeRow(row)) return null;
  if (isImplementingPhase(row.independentPhase) || hasLanded(row.independentPhase)) {
    return branch.parallelSlotFree ? 'resume' : null;
  }
  return branch.worktreeSessionRunning ? null : 'resume';
}
