import type { IndependentPhase } from '../types';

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
