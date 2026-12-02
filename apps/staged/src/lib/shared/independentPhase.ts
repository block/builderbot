import type { IndependentPhase, Session } from '../types';

/**
 * Whether a commit session in `phase` is still implementing: waiting for a
 * parallel slot, or at work in its side worktree. Such a session is not in
 * the branch's own worktree, so it is no part of the rule that keeps the
 * branch's work serial, in either direction (Rust
 * `BranchSessionScheduleKind::IndependentImplement`).
 *
 * A serial session has no phase, and an independent one in any later phase
 * is an ordinary commit session to the queue.
 */
export function isImplementingPhase(phase: IndependentPhase | null | undefined): boolean {
  return phase === 'implementing';
}

/**
 * Whether a commit session in `phase` has finished implementing and has yet
 * to land its commits: waiting for the branch's worktree, or at work there.
 *
 * A session that stopped or failed in one of these phases is not resumed
 * where it stopped. The branch's worktree has been put back as it was, and
 * the session goes back on the queue to land from the branch's tip at that
 * time (Rust `integrates_through_queue`).
 */
export function awaitsLanding(phase: IndependentPhase | null | undefined): boolean {
  return phase === 'awaiting_integration' || phase === 'integrating';
}

/**
 * Whether `session` ended before its commits landed and can be sent back to
 * its branch's queue to land them: the "Retry integration" a session's own
 * pane offers.
 *
 * Any ending counts, not only a resumable one. A landing that does not pass
 * its checks ends as an error with its turn complete, and a stopped one can
 * carry the text that says the branch's worktree needs attention. The
 * statuses are the ones the backend puts back on the queue (Rust
 * `queue_for_integration`): a row still waiting there has nothing to retry,
 * and a running one is reached through its turn.
 */
export function canRetryIntegration(
  session: Pick<Session, 'status' | 'independentPhase'>
): boolean {
  if (!awaitsLanding(session.independentPhase)) return false;
  return (
    session.status === 'error' || session.status === 'cancelled' || session.status === 'paused'
  );
}

/**
 * Whether a commit session in `phase` has landed its commits on the branch.
 *
 * Such a session gave up its side worktree when it landed, so it is not
 * resumed where it stopped either. Continuing it starts its implementation
 * over, in a new side worktree at the branch's tip, and it goes round the
 * phases again from `implementing` (Rust `restarts_implementation`).
 */
export function hasLanded(phase: IndependentPhase | null | undefined): boolean {
  return phase === 'integrated';
}
