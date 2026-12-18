/**
 * Copy for a branch whose base was changed for it.
 *
 * While a branch's pull request is open, the base GitHub has for it is the
 * branch's base: the PR status poll writes it over the stored one when they
 * differ (`prs::pr_status::record_pr_status`). That happens with nobody
 * clicking anything, and the branch's diff, commit list and review scope
 * change with it, so the app says so.
 */

import type { BranchBaseChangedEvent } from '../../types';

/** Mirrors `BASE_CHANGE_FROM_GITHUB` in `prs/pr_status.rs`. */
export const BASE_CHANGE_FROM_GITHUB = 'github';

export interface BranchBaseChangeNotice {
  title: string;
  description: string;
}

/**
 * What to tell the user about `event`, or null for a change that needs no
 * telling: one from a source this build does not know, which a newer backend
 * could send for a change the user made themselves.
 *
 * `branchName` is the branch's name where the app has its branch list
 * loaded, and null where it does not: the event names the branch by id.
 */
export function describeBranchBaseChange(
  event: BranchBaseChangedEvent,
  branchName: string | null
): BranchBaseChangeNotice | null {
  if (event.source !== BASE_CHANGE_FROM_GITHUB) return null;
  const subject = branchName ?? 'The branch';
  return {
    title: `PR #${event.prNumber} now targets ${event.to}`,
    description: `${subject} was based on ${event.from}. Its base changed to ${event.to} to match GitHub.`,
  };
}
