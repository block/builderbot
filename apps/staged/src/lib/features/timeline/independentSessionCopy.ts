import { awaitsLanding, isImplementingPhase } from '../../shared/independentPhase';
import type { IndependentPhase, Session } from '../../types';

/**
 * What a commit row says about an independent commit session: one that
 * implements its change in a private worktree beside the branch's other
 * work, then lands its commits through the branch's queue. The same `queued`
 * or `running` status means different things in different phases, so each
 * label is chosen by the phase.
 */

/** A queued session in the implementing phase: the branch's parallel slots are taken. */
export const WAITING_FOR_PARALLEL_SLOT = 'Queued — waiting for a parallel slot';
/** A queued session that has implemented its change and waits for the branch's worktree. */
export const WAITING_TO_INTEGRATE = 'Waiting to integrate';
/** A running session whose side worktree is still being created. */
export const PREPARING_WORKTREE = 'Preparing worktree';
/** A running session at work in its side worktree, until the agent says something. */
export const IMPLEMENTING_IN_PARALLEL = 'Implementing in parallel';
/** A running session landing its commits on the branch, until the agent says something. */
export const INTEGRATING = 'Integrating';
/** The row action that puts a stopped or failed landing back on the branch's queue. */
export const RETRY_INTEGRATION_LABEL = 'Retry integration';
/**
 * What a session's pane says beside that action when the session ended
 * while landing and left no reason of its own to show.
 */
export const COMMITS_NOT_LANDED_NOTICE = 'This session’s commits have not landed on the branch.';

/**
 * The meta of a queued commit row: what it is waiting for. `serialMeta` is
 * what a serial session's row says, and what this returns for one.
 */
export function queuedCommitMeta(
  phase: IndependentPhase | null | undefined,
  serialMeta: string
): string {
  if (isImplementingPhase(phase)) return WAITING_FOR_PARALLEL_SLOT;
  if (phase === 'awaiting_integration') return WAITING_TO_INTEGRATE;
  return serialMeta;
}

/**
 * The meta of a running commit row while its session has given no live hint
 * yet. `serialMeta` is what a serial session's row says.
 *
 * "Preparing worktree" is not chosen here: nothing on the timeline says
 * whether the side worktree exists yet. A session row does (see
 * {@link isPreparingWorktree}), but the session stream's summary, which the
 * running rows' hints come from, does not carry it, so a row shows it only
 * as the hint a launch leaves until the stream has one.
 */
export function runningCommitMeta(
  phase: IndependentPhase | null | undefined,
  serialMeta: string
): string {
  if (isImplementingPhase(phase)) return IMPLEMENTING_IN_PARALLEL;
  if (awaitsLanding(phase)) return INTEGRATING;
  return serialMeta;
}

/**
 * Whether a running session is still having its side worktree made: an
 * implementing session with no base commit recorded yet. The base is written
 * once the worktree exists, just before the agent is prompted, and no event
 * announces it, so this is read from a session row.
 */
export function isPreparingWorktree(
  session: Pick<Session, 'status' | 'independentPhase' | 'independentBaseSha'>
): boolean {
  return (
    session.status === 'running' &&
    isImplementingPhase(session.independentPhase) &&
    !session.independentBaseSha
  );
}
