/**
 * What the PR button says about a pull request: its status word, what a
 * click on the button does when that is not "open the pull request", and
 * the "Blocked by #N" beside the status of a stacked one.
 *
 * Pure, so the tables can be tested without mounting the button.
 */

import type { Branch } from '../../types';
import type { PrState } from '../../stores/prState.svelte';
import type { PushState } from '../../stores/pushState.svelte';
import { retargetedPrNumber } from './changeBase';
import type { PrPushAction } from './prButtonGitState';
import type { RestackAction, StackParent } from './stackFlags';

/** A pull request as GitHub last reported it. */
export interface PrStatusFields {
  prNumber: number | null;
  /** "OPEN", "CLOSED" or "MERGED", when known. */
  state: string | null;
  draft: boolean | null;
  checks: string | null;
  reviewDecision: string | null;
  mergeable: boolean | null;
}

/**
 * The status of a pull request that conflicts with its base while its
 * branch carries commits of its parent. Those commits are the usual cause:
 * after a parent is squash-merged and the pull request retargeted, they
 * conflict with their own squash until the branch is restacked.
 */
export const NEEDS_RESTACK = 'Needs restack';

/** The pull request conflicts with its base and its branch has a restack. */
function conflictNeedsRestack(pr: PrStatusFields, restack: RestackAction | null): boolean {
  return pr.mergeable === false && restack !== null;
}

/**
 * The status word the button shows for a pull request, or null when it has
 * none to show (the button then reads "View PR #N").
 *
 * `restack` is the restack the branch's rebase is while it carries commits
 * of its parent (`restackAction`), or null. It changes what a conflict is
 * called, and puts that conflict ahead of "Approved": an approved pull
 * request that cannot merge until its branch is restacked says so, as its
 * tooltip does, and a click then restacks (`prOffersRestack`). Without a
 * restack an approved pull request that conflicts reads "Approved", as it
 * did before stacks.
 */
export function prStatusText(pr: PrStatusFields, restack: RestackAction | null): string | null {
  if (!pr.prNumber) return null;

  if (pr.state === 'MERGED') return 'Merged';
  if (pr.state === 'CLOSED') return 'Closed';
  if (pr.draft) return 'Draft';

  if (pr.checks === 'FAILURE') return 'Checks failing';
  if (pr.checks === 'PENDING') return 'Checks pending';

  if (pr.reviewDecision === 'CHANGES_REQUESTED') return 'Changes requested';
  if (conflictNeedsRestack(pr, restack)) return NEEDS_RESTACK;
  if (pr.reviewDecision === 'APPROVED') return 'Approved';

  if (pr.mergeable === false) return 'Has conflicts';
  if (pr.checks === 'SUCCESS') return 'Open';

  return null;
}

/**
 * The first line of the button's tooltip while it shows a pull request's
 * status: the status, or "View PR #N" when there is nothing to say but
 * that a click opens it.
 */
export function prStatusActionTitle(pr: PrStatusFields, restack: RestackAction | null): string {
  if (pr.state === 'MERGED') return 'Merged';
  if (pr.state === 'CLOSED') return 'Closed';
  if (pr.draft) return 'Draft';
  if (pr.checks === 'FAILURE') return 'Checks failing';
  if (pr.checks === 'PENDING') return 'Checks pending';
  if (pr.reviewDecision === 'CHANGES_REQUESTED') return 'Changes requested';
  if (conflictNeedsRestack(pr, restack)) return NEEDS_RESTACK;
  if (pr.mergeable === false) return 'Has conflicts';
  return `View PR${pr.prNumber ? ` #${pr.prNumber}` : ''}`;
}

export interface PrOffersRestackInput {
  prState: PrState;
  pushState: PushState;
  pushAction: PrPushAction;
  /** What `prStatusText` gave. */
  statusText: string | null;
  /** The card can start the branch's rebase right now. */
  canRestack: boolean;
}

/**
 * Whether a click on the button restacks the branch instead of opening its
 * pull request: the button reads "Needs restack", the card can start the
 * rebase, and no push is in flight, failed or on offer. The pull request is
 * then opened from the menu ("View PR #N").
 */
export function prOffersRestack({
  prState,
  pushState,
  pushAction,
  statusText,
  canRestack,
}: PrOffersRestackInput): boolean {
  if (prState !== 'created' || statusText !== NEEDS_RESTACK || !canRestack) return false;
  return (pushState === 'idle' || pushState === 'done') && pushAction === 'none';
}

/** "Blocked by #N", beside the status of a stacked pull request. */
export interface PrBlockedBy {
  /** The parent's pull request. */
  prNumber: number;
  label: string;
  /** The tooltip line, which says what the label abbreviates. */
  title: string;
}

/**
 * What blocks the pull request of a stacked branch: the pull request of the
 * project branch it is stacked on, while both may be open. "Approved" on
 * such a pull request reads as ready to merge, and it cannot reach the
 * branch under its parent until the parent's pull request is merged.
 *
 * `prState` is the branch's own pull request state as the button has it.
 * `parent` is the project branch `branch.stack.parentBranchId` names, when
 * the list has it, and `baseName` the branch's base as its capsule shows
 * it. A pull request that is not known to be merged or closed may be open
 * (`retargetedPrNumber`).
 */
export function prBlockedBy(
  branch: Pick<Branch, 'prNumber' | 'stack'>,
  prState: string | null,
  parent: StackParent | null,
  baseName: string
): PrBlockedBy | null {
  if (retargetedPrNumber({ prNumber: branch.prNumber, prState }) == null) return null;
  if (branch.stack?.parentBranchId == null || !parent) return null;
  const parentPr = retargetedPrNumber(parent);
  if (parentPr == null) return null;

  const parentBase = parent.baseBranch?.trim().replace(/^origin\//, '');
  const until = parentBase
    ? `so its changes reach ${parentBase} only after PR #${parentPr} is merged`
    : `so it cannot land until PR #${parentPr} is merged`;
  return {
    prNumber: parentPr,
    label: `Blocked by #${parentPr}`,
    title: `Blocked by #${parentPr}: this pull request targets ${baseName}, ${until}.`,
  };
}
