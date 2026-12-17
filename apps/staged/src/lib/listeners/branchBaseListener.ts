/**
 * Listener for a branch whose base followed its pull request on GitHub.
 *
 * The backend emits `branch-base-changed` when the PR status poll finds an
 * open pull request targeting another branch than the one stored as the
 * branch's base, and has written GitHub's over it (see `prs/pr_status.rs`).
 * The change is applied without asking. The branch list and the timeline
 * are refetched on the store's `branch-changed` as for any branch write, and
 * an open diff viewer reads its branch-scope diff again when that write
 * changed the base (`features/diff/branchBaseWatch.ts`), so all this
 * listener does is say that it happened.
 *
 * It lives at App level so the toast shows on whichever view the user is on:
 * the branch may be in a project that is not open. Every window and browser
 * client shows it, as each would otherwise see a base change with no
 * explanation.
 */

import { toast } from 'svelte-sonner';
import { listenToEvent, type UnlistenFn } from '../transport';
import { describeBranchBaseChange } from '../features/branches/branchBaseChange';
import { projectsDataStore } from '../stores/projectsData.svelte';
import type { BranchBaseChangedEvent } from '../types';

/** Mirrors `BRANCH_BASE_CHANGED_EVENT` in `prs/pr_status.rs`. */
export const BRANCH_BASE_CHANGED_EVENT = 'branch-base-changed';

/**
 * Long enough to read two sentences. Not held open: the capsule on the
 * branch card shows the new base, and nothing here needs an answer.
 */
const BASE_CHANGE_TOAST_MS = 12_000;

/** The branch's name, from the branch lists this client has loaded. */
function loadedBranchName(branchId: string): string | null {
  for (const branches of projectsDataStore.branchesByProject.values()) {
    const branch = branches.find((candidate) => candidate.id === branchId);
    if (branch) return branch.branchName;
  }
  return null;
}

export function listenForBranchBaseChanges(): UnlistenFn {
  return listenToEvent<BranchBaseChangedEvent>(BRANCH_BASE_CHANGED_EVENT, (event) => {
    const notice = describeBranchBaseChange(event, loadedBranchName(event.branchId));
    if (!notice) return;
    // One toast per branch: a second change while the first is still shown
    // replaces it, since only the base the branch has now is worth reading.
    toast.info(notice.title, {
      id: `${BRANCH_BASE_CHANGED_EVENT}:${event.branchId}`,
      description: notice.description,
      duration: BASE_CHANGE_TOAST_MS,
    });
  });
}
