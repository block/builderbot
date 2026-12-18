/**
 * Copy for the "Detect existing PR" outcome dialog.
 *
 * The backend reports structured reasons so the matching rules live in one
 * place; this turns them into sentences the rejected-PR dialog can list.
 */

import type { PrRejectionReason, RejectedPrCandidate } from '../../types';

export function describePrRejectionReason(reason: PrRejectionReason): string {
  switch (reason.kind) {
    case 'notOpen':
      return `It is ${reason.state}; only an open pull request is linked.`;
    case 'wrongBase':
      return `It targets ${reason.actual}, but this branch is based on ${reason.expected}.`;
    case 'wrongHeadRepo': {
      const expected = reason.expected.join(' or ');
      return reason.actual
        ? `Its head branch lives in ${reason.actual}, not ${expected}.`
        : `Its head repository no longer exists (this branch pushes to ${expected}).`;
    }
  }
}

/**
 * What "Link anyway" does besides the link, for the dialog to say before the
 * user presses it: an open PR's base is the branch's base, so linking a PR
 * that targets another branch moves this branch's base to it
 * (`link_branch_pr` writes both). The branch's diff, a rebase and a review
 * are against the new base from then on.
 *
 * Null for a candidate that cannot be linked, which has no button.
 */
export function describeLinkAnywayBaseChange(candidate: RejectedPrCandidate): string | null {
  if (!candidate.linkable) return null;
  const mismatch = candidate.reasons.find((reason) => reason.kind === 'wrongBase');
  if (!mismatch) return null;
  return `This PR targets ${mismatch.actual}. Linking it changes this branch's base to ${mismatch.actual}.`;
}

/** The "Link anyway" button's tooltip: the same consequence, with the PR named. */
export function linkAnywayTitle(candidate: RejectedPrCandidate): string {
  const mismatch = candidate.reasons.find((reason) => reason.kind === 'wrongBase');
  return mismatch
    ? `Link PR #${candidate.prNumber} and change this branch's base from ${mismatch.expected} to ${mismatch.actual}.`
    : `Link PR #${candidate.prNumber} to this branch.`;
}
