/**
 * "Change base": what the dialog says and checks before it asks the app to
 * give a branch another base (see `prs/retarget.rs` for what the app does).
 *
 * The dialog is opened two ways. "Change Base…" in the card's menu takes any
 * base and then offers a restack. The "parent merged" chip opens it on the
 * merged parent's own base and restacks as part of the same step. So does
 * "Create PR" on such a branch, in place of creating the pull request.
 */

import type { Branch } from '../../types';
import { formatBaseBranch } from './branchCardHelpers';

export type ChangeBaseMode = 'change' | 'retarget-and-restack';

/**
 * The pull request a base change retargets on GitHub: the branch links one
 * that is not known to be merged or closed. One whose state has not been
 * fetched yet counts, as it does in the app.
 */
export function retargetedPrNumber(branch: Pick<Branch, 'prNumber' | 'prState'>): number | null {
  if (branch.prNumber == null) return null;
  const state = branch.prState?.toUpperCase();
  return state === 'MERGED' || state === 'CLOSED' ? null : branch.prNumber;
}

/**
 * Why `draft` cannot be sent as the new base of a branch based on
 * `currentBase`, or null when it can. Both are compared without `origin/`.
 * The app checks the rest: a name git would refuse, the branch itself, a
 * branch stacked on it.
 */
export function changeBaseRefusal(draft: string, currentBase: string): string | null {
  const name = formatBaseBranch(draft.trim());
  if (!name) return 'Enter the branch to base this branch on.';
  if (name === formatBaseBranch(currentBase.trim())) {
    return `This branch is already based on '${name}'.`;
  }
  return null;
}

export interface ChangeBaseCopy {
  title: string;
  /** The submit button, and what it reads while the change is being made. */
  submit: string;
  submitting: string;
  /** What changing the base does, one sentence per line. */
  consequences: string[];
}

/**
 * The dialog's wording. `prNumber` is the pull request that is retargeted
 * (`retargetedPrNumber`). `restackUnavailableReason` is why the branch
 * cannot be rebased right now, when it cannot; the restack is then left out
 * of what the dialog promises.
 */
export function changeBaseCopy(
  mode: ChangeBaseMode,
  prNumber: number | null,
  restackUnavailableReason: string | null = null
): ChangeBaseCopy {
  const consequences = [
    prNumber != null
      ? `PR #${prNumber} is retargeted on GitHub first. If GitHub refuses, the base is not changed.`
      : 'This branch has no open pull request, so only its base in Staged changes. Nothing is pushed.',
  ];
  const restacks = mode === 'retarget-and-restack' && !restackUnavailableReason;
  if (restacks) {
    consequences.push(
      'Then the branch is restacked: its own commits are rebased onto the new base, and the commits it has from its merged parent are left behind.'
    );
  } else if (mode === 'retarget-and-restack') {
    const reason = restackUnavailableReason?.replace(/\.$/, '');
    consequences.push(`It cannot be restacked right now: ${reason}.`);
  } else {
    consequences.push(
      'The branch is not rebased. Its diff and commit list are then read against the new base.'
    );
  }
  return restacks
    ? {
        title: 'Retarget and Restack',
        submit: 'Retarget and Restack',
        submitting: 'Retargeting...',
        consequences,
      }
    : { title: 'Change Base', submit: 'Change Base', submitting: 'Changing...', consequences };
}

/**
 * Why the dialog opened when a pull request was asked for: the branch is
 * still based on a merged parent, and a pull request onto that goes
 * nowhere. `parentMerged` is the "parent merged" chip's tooltip, which
 * names the parent and its pull request.
 */
export function retargetBeforePrReason(parentMerged: string): string {
  return `${parentMerged} Retarget and restack it first, then create its pull request.`;
}
