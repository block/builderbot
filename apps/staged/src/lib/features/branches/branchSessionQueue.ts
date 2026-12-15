import { isImplementingPhase } from '../../shared/independentPhase';
import { isSessionInFlight } from '../../shared/sessionStatus';
import type { BranchSessionType, CommitMode, IndependentPhase } from '../../types';

/**
 * The client's mirror of the branch schedule
 * (`src-tauri/src/session_commands/schedule.rs`): whether a new session
 * would start at once or join the queue. It decides what the composer's
 * button says and how the row is drawn until the backend answers; the
 * backend makes the real decision under the branch launch lock.
 */

type TimelineSessionItem = {
  sessionStatus: string | null;
};

type TimelineCommitItem = TimelineSessionItem & {
  independentPhase?: IndependentPhase | null;
};

export interface BranchSessionQueueTimeline {
  commits: TimelineCommitItem[];
  notes: TimelineSessionItem[];
  reviews: TimelineSessionItem[];
  /** See `BranchTimeline.independentImplementCap`. */
  independentImplementCap?: number;
}

export interface BranchSessionQueueOptions {
  mode: BranchSessionType;
  /** How a commit session would run; `serial` when left out. Ignored for a note or review. */
  commitMode?: CommitMode;
  timeline: BranchSessionQueueTimeline | null | undefined;
  /**
   * A serial start has been sent and not answered yet. An independent start
   * is not one: it does not ask for the branch's worktree.
   */
  hasPendingSessionStart?: boolean;
  /** A serial start was queued and its row is not on the timeline yet. */
  hasPendingQueuedSession?: boolean;
  /**
   * Independent starts that are implementing, or about to, whose rows are
   * not on the timeline yet. They count against the parallel cap.
   */
  pendingImplementations?: number;
  /** An independent start was queued and its row is not on the timeline yet. */
  hasPendingQueuedImplementation?: boolean;
}

/**
 * What a queued commit row says when it waits for another branch: the
 * restack "Restack children" queues, which starts once the branch this one
 * is stacked on has been pushed. `null` for a row that waits on no other
 * branch, which says what a queued row of its kind says.
 */
export function waitingOnBranchMeta(commit: {
  sessionStatus: string | null;
  waitsOnBranch?: string | null;
}): string | null {
  if (!isQueued(commit.sessionStatus) || !commit.waitsOnBranch) return null;
  return `Queued until '${commit.waitsOnBranch}' is pushed`;
}

function isQueued(status: string | null | undefined): boolean {
  return status === 'queued';
}

function isRunning(status: string | null | undefined): boolean {
  // A `disconnected` session may still be running remotely, so it keeps the
  // branch busy exactly like `running`.
  return isSessionInFlight(status);
}

/**
 * Whether a commit row's session works in the branch's own worktree, or is
 * waiting for it. Only an independent session's implementation does not.
 */
function occupiesBranchWorktree(commit: TimelineCommitItem): boolean {
  return !isImplementingPhase(commit.independentPhase);
}

/**
 * Whether the branch has a row queued for its own worktree: one a new serial
 * start has to line up behind. A queued independent implementation is not
 * one; it waits for a parallel slot (see {@link hasQueuedImplementation}).
 */
export function hasQueuedBranchSession(timeline: BranchSessionQueueTimeline): boolean {
  return (
    timeline.commits.some(
      (commit) => isQueued(commit.sessionStatus) && occupiesBranchWorktree(commit)
    ) ||
    timeline.notes.some((note) => isQueued(note.sessionStatus)) ||
    timeline.reviews.some((review) => isQueued(review.sessionStatus))
  );
}

/** Whether the branch has an independent implementation waiting for a parallel slot. */
export function hasQueuedImplementation(timeline: BranchSessionQueueTimeline): boolean {
  return timeline.commits.some(
    (commit) => isQueued(commit.sessionStatus) && !occupiesBranchWorktree(commit)
  );
}

/** How many independent sessions are implementing on the branch: what the cap counts. */
export function runningImplementations(timeline: BranchSessionQueueTimeline): number {
  return timeline.commits.filter(
    (commit) => isRunning(commit.sessionStatus) && !occupiesBranchWorktree(commit)
  ).length;
}

/**
 * Whether the branch has a parallel slot for one more independent
 * implementation. `pendingImplementations` are the ones started from this
 * client that the timeline does not show yet.
 *
 * A timeline that carries no cap has no limit to mirror, so the slot reads
 * as free and the backend decides.
 */
export function parallelSlotFree(
  timeline: BranchSessionQueueTimeline,
  pendingImplementations = 0
): boolean {
  const cap = timeline.independentImplementCap;
  if (cap === undefined) return true;
  return runningImplementations(timeline) + pendingImplementations < cap;
}

/**
 * The kinds at work in the branch's own worktree. Sessions implementing in
 * side worktrees are left out, so serial work starts as if they were not
 * there.
 */
function runningBranchSessionTypes(timeline: BranchSessionQueueTimeline): Set<BranchSessionType> {
  const running = new Set<BranchSessionType>();

  if (
    timeline.commits.some(
      (commit) => isRunning(commit.sessionStatus) && occupiesBranchWorktree(commit)
    )
  ) {
    running.add('commit');
  }
  if (timeline.notes.some((note) => isRunning(note.sessionStatus))) {
    running.add('note');
  }
  if (timeline.reviews.some((review) => isRunning(review.sessionStatus))) {
    running.add('review');
  }

  return running;
}

export function canStartBranchSession({
  mode,
  commitMode = 'serial',
  timeline,
  hasPendingSessionStart = false,
  hasPendingQueuedSession = false,
  pendingImplementations = 0,
  hasPendingQueuedImplementation = false,
}: BranchSessionQueueOptions): boolean {
  // Every kind waits for a branch that has nowhere to run yet.
  if (!timeline) return false;

  // An independent commit session implements in a worktree of its own, so
  // nothing queued for the branch's worktree and nothing at work there holds
  // it back. It queues only when the parallel slots are taken, or behind an
  // implementation that is itself still queued, so that those start in the
  // order they were asked for.
  if (mode === 'commit' && commitMode === 'independent') {
    if (hasPendingQueuedImplementation || hasQueuedImplementation(timeline)) return false;
    return parallelSlotFree(timeline, pendingImplementations);
  }

  if (hasPendingSessionStart || hasPendingQueuedSession) return false;
  if (hasQueuedBranchSession(timeline)) return false;

  const running = runningBranchSessionTypes(timeline);
  if (running.has('commit')) return false;
  if (mode === 'note') return true;
  if (mode === 'commit') return running.size === 0;

  return !running.has(mode);
}

export function shouldQueueBranchSession(options: BranchSessionQueueOptions): boolean {
  return !canStartBranchSession(options);
}
