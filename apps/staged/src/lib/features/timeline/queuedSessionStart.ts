import { isImplementingPhase } from '../../shared/independentPhase';
import type { IndependentPhase, PipelineKind } from '../../types';
import {
  parallelUnavailableReason,
  type ParallelSessionProvider,
} from '../sessions/parallelSession';

/**
 * What a queued row would occupy on the branch if it started.
 *
 * `independent-implement` is an independent commit session that has yet to
 * implement its change. It starts in a side worktree of its own, so it
 * occupies none of the branch's; what it takes is one of the branch's
 * parallel slots. Once its implementation is finished the same session is a
 * plain `commit` on the queue, waiting to land in the branch's worktree.
 */
export type QueuedSessionKind = 'commit' | 'independent-implement' | 'note' | 'review';

/** The kind a queued commit row would start as, from its session's phase. */
export function queuedCommitKind(phase: IndependentPhase | null | undefined): QueuedSessionKind {
  return isImplementingPhase(phase) ? 'independent-implement' : 'commit';
}

/**
 * Whether "Start now" should be offered on a queued session row.
 *
 * The action starts that specific row ahead of the queue, so the queue's own
 * rules — FIFO order, one running session per kind, waiting out a push or
 * pull — are not reasons to withhold it. Three reasons remain:
 *
 * - **Provisioning.** With no worktree yet (or a remote workspace still
 *   starting) the backend cannot resolve a working directory, so the start fails
 *   at the worktree lookup. Nothing to offer until it finishes, and the queue
 *   drains on its own the moment it does.
 * - **A reset-to-origin or discard.** Every kind waits for it. A reset throws
 *   away local commits: a review started beside it records a tip that is gone
 *   once the reset lands, and the timeline hides a review whose tip is no
 *   longer on the branch. Both take seconds, so the item simply comes back
 *   when they finish.
 * - **A writer owns the worktree.** A running commit session, rebase, or
 *   squash, or an in-flight push or pull, holds the worktree, so a queued
 *   commit (including a queued rebase or squash) is withheld: it would put a
 *   second writer in the tree. A pull moves the tree itself. A push only reads
 *   it, but a failed push — a pre-push hook checking the very tree the commit
 *   would be editing, say — is handed to an agent that edits the tree to fix it
 *   (all but a plain push's non-fast-forward rejection). Notes and reviews are
 *   offered beside all of them: starting one beside a running writer is the
 *   action's main use case, and reading a tree mid-edit is the trade it makes.
 *
 * An independent implementation is the exception to the last two. It runs in
 * a worktree of its own, so a writer in the branch's worktree is no reason
 * to withhold it, and neither is a reset or discard there. What limits it is
 * the cap on sessions implementing in parallel, which "Start now" does not
 * jump: the cap is about the machine, not about queue order. It is offered
 * while a parallel slot is free. A session waiting to land is a `commit`
 * here and follows the writer rule above.
 *
 * Reset-to-origin and discard run outside the session queue, and the flags
 * behind `worktreeOperationRunning` only know about the ones this client
 * started — so this check is the fast local withhold, not the safety net. The
 * backend marks the branch while either runs and refuses a forced start from
 * any connected client, which is what catches a reset or discard another
 * window started.
 *
 * The item is omitted rather than rendered disabled: the row already reads as
 * queued, and it comes back on its own once the branch frees up.
 */
export function canStartQueuedSessionNow(args: {
  /** Which kind of session the queued row would start. */
  kind: QueuedSessionKind;
  /**
   * A commit session, rebase, or squash is running in the branch's worktree.
   * A session implementing in a side worktree is not one.
   */
  commitSessionRunning: boolean;
  /** A push, pull, reset-to-origin, or discard is in flight on the branch. */
  gitActionRunning: boolean;
  /** A reset-to-origin or discard is in flight on the branch. */
  worktreeOperationRunning: boolean;
  /** The branch has no usable worktree yet. */
  provisioning: boolean;
  /**
   * The branch has room for one more session implementing in parallel. Only
   * read for an `independent-implement` row; true when left out.
   */
  parallelSlotFree?: boolean;
}): boolean {
  if (args.provisioning) return false;
  if (args.kind === 'independent-implement') return args.parallelSlotFree ?? true;
  if (args.worktreeOperationRunning) return false;
  if (args.kind !== 'commit') return true;
  return !args.commitSessionRunning && !args.gitActionRunning;
}

/** The label of the action that {@link startInParallelOffer} decides on. */
export const START_IN_PARALLEL_LABEL = 'Start in parallel';

/** How "Start in parallel" appears on a row's menu. */
export interface StartInParallelOffer {
  /**
   * Why the session cannot run in parallel here, in the words the composer's
   * "Run in parallel" switch uses, or null when the action can be taken.
   */
  unavailableReason: string | null;
}

/**
 * Whether "Start in parallel" is on the menu of a queued commit row, and
 * whether it can be taken.
 *
 * The action turns a commit session that is waiting on the branch's queue
 * into an independent one and starts it at once, in a worktree of its own.
 * This is a copy of what the backend decides for itself
 * (`session_commands/convert.rs`); the backend's answer is the one that
 * counts, and a refusal there is shown as the error it returns.
 *
 * **Which rows.** Only a commit session that is queued as a serial session
 * and has never started. Not a session that is independent already, in any
 * phase; not a queued rebase or squash, which is a commit row too; and not
 * a session that was put back on the queue to resume its conversation
 * (`resumesConversation`), whose work so far is in the branch's worktree.
 * Notes and reviews are not commit rows and never reach this.
 *
 * **Omitted** where the session could not start straight away for a reason
 * that passes on its own, which is the convention "Start now" set (see
 * {@link canStartQueuedSessionNow}): the branch has no worktree yet, or
 * every parallel slot is taken, as for a queued implementation.
 *
 * **Disabled, with the reason,** where the mode itself is not available, as
 * the composer's switch is: a remote branch, an agent that cannot work in a
 * second directory, no installed agent, or agents not yet discovered
 * ({@link parallelUnavailableReason}). These do not pass on their own, so
 * the row says why instead of leaving the action out.
 *
 * `providerId` is the agent the session would run on: the one its row names,
 * else the first one installed, which is what a session without one runs on.
 */
export function startInParallelOffer(args: {
  /** The row's session phase; set on an independent session only. */
  independentPhase?: IndependentPhase | null;
  /** Set on a queued rebase or squash. */
  pipelineKind?: PipelineKind | null;
  /** The session has a conversation to resume, so it has run before. */
  resumesConversation?: boolean;
  /** The branch has no usable worktree yet. */
  provisioning: boolean;
  /** The branch has room for one more session implementing in parallel. */
  parallelSlotFree: boolean;
  /** The branch is on a remote workstation. */
  remote: boolean;
  /** The agent the row's session names, if it names one. */
  sessionProvider?: string | null;
  /** The installed agents, as the backend reported them, in its order. */
  providers: readonly ParallelSessionProvider[];
  /** Whether agent discovery has answered yet. */
  providersLoaded: boolean;
}): StartInParallelOffer | null {
  if (args.independentPhase || args.pipelineKind || args.resumesConversation) return null;
  if (args.provisioning) return null;
  const unavailableReason = parallelUnavailableReason({
    remote: args.remote,
    providerId: args.sessionProvider || args.providers[0]?.id,
    providers: args.providers,
    providersLoaded: args.providersLoaded,
  });
  if (unavailableReason) return { unavailableReason };
  if (!args.parallelSlotFree) return null;
  return { unavailableReason: null };
}
