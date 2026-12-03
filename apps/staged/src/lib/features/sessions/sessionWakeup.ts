/**
 * Presentation of a session that is waiting on repo sessions: a project
 * session that ended its turn after asking Staged to start a new one when
 * the repo sessions it named have ended.
 *
 * Waiting is deliberately not a `SessionStatus`. The session is `completed`,
 * and the backend reports the wake-up separately (`session-wakeup-changed`,
 * `get_session_wakeups`), as it reports the background hold beside `running`.
 * These helpers turn that report into what the surfaces showing the session
 * say.
 *
 * To the user the session is still at work: the repo sessions it started are
 * running, and it carries on when they end. So the project's note row shows
 * it as running (`noteRowPhase`) with the repo sessions' badges, and does
 * not say it is waiting. What it waits on is said in one place, the chat
 * pane's notice, which is also where the wait can be stopped.
 *
 * That notice is one short line, the count of repo sessions. How the wait
 * ends is not described to the user: not that a turn is started, and not
 * when Staged looks in on a wait that has run long (`checkInAt`).
 */

import type { SessionWakeup } from '../../types';

/**
 * Whether a session is waiting on its wake-up: one is armed and the session
 * is `completed`, which is the one status a wake-up is delivered in.
 *
 * A wake-up can be armed in other statuses. It is armed mid-turn, so it is
 * there while the session is still `running`; it stays armed across a reply
 * from the user, a rate-limit pause and an app quit. None of those is
 * waiting: the row shows what the session is doing, and the wake-up is looked
 * at again when it is `completed`.
 */
export function isWaitingOnWakeup(
  sessionStatus: string | null | undefined,
  wakeup: SessionWakeup | null | undefined
): wakeup is SessionWakeup {
  return !!wakeup?.armed && sessionStatus === 'completed';
}

/**
 * How many of the sessions a wake-up names are still in flight, given the
 * ids of the session's in-flight children. A session can only wait on repo
 * sessions it started, so every target that has not ended is among them.
 */
export function liveWakeupTargetCount(
  wakeup: SessionWakeup,
  liveChildSessionIds: Iterable<string>
): number {
  const live = new Set(liveChildSessionIds);
  return wakeup.targetSessionIds.filter((id) => live.has(id)).length;
}

function repoSessions(count: number): string {
  return count === 1 ? '1 repo session' : `${count} repo sessions`;
}

/**
 * The number a wait is described with: the targets still in flight when that
 * is known, otherwise every target named.
 *
 * `liveTargets` is unknown (`undefined`) until the session's children have
 * been read. Zero is not trusted either: every target has then ended, or is
 * between states the children query does not return (a quit that launch
 * resume has not been answered for, a remote session being collected), and
 * the wake-up is about to be delivered or is waiting on exactly those.
 */
function waitCount(wakeup: SessionWakeup, liveTargets: number | undefined): number {
  return liveTargets && liveTargets > 0 ? liveTargets : wakeup.targetSessionIds.length;
}

/**
 * What a waiting session is waiting on, in a few words. It is all the chat
 * pane's notice says; the session's row does not show it.
 */
export function wakeupWaitLabel(wakeup: SessionWakeup, liveTargets?: number): string {
  const count = waitCount(wakeup, liveTargets);
  if (count === 0) return 'Waiting on repo sessions';
  if (wakeup.mode === 'any' && count > 1) return `Waiting on any of ${repoSessions(count)}`;
  return `Waiting on ${repoSessions(count)}`;
}

/**
 * What a finished session's row says about repo sessions it started that are
 * still going, when it is not waiting on them. It is how a session whose
 * agent forgot to wait is told from one that is done.
 */
export function stillRunningLabel(count: number): string {
  return `${repoSessions(count)} still running`;
}

/**
 * Tooltip of the notice's action. The button is named by its own text; this
 * adds the two things that text leaves open: the session does not carry on by
 * itself afterwards, and the repo sessions are not stopped.
 */
export const STOP_WAITING_TITLE =
  'Stop waiting: this session will not continue when the repo sessions finish. They keep running.';
