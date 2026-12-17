/**
 * Telling an open diff viewer that its branch's base changed.
 *
 * A branch-scope diff is `merge-base(base, tip)..tip`, so it is a diff
 * against the branch's base. That base can change while the viewer is open:
 * the pull request status poll follows GitHub when a pull request is
 * retargeted, "Change Base" and "Link anyway" write one, and any of them can
 * come from another window. The backend reads the stored base on every
 * call, so a viewer that kept its file list would show a list diffed against
 * the old base and open each further file against the new one.
 *
 * Every write of a base publishes `branch-changed` for the branch. Only the
 * poll also sends `branch-base-changed`, so this goes by `branch-changed`:
 * the branch is read again, and the base it has is compared with the one
 * last seen. Bases are compared by name, as the backend compares them, so
 * `main` and `origin/main` are one base.
 */

import * as commands from '../../api/commands';
import { listenToEvent } from '../../transport';
import type { Branch, BranchChangedEvent } from '../../types';

export interface BranchBaseWatchHandlers {
  /** Every read of the branch, the first one included. */
  onBranch?: (branch: Branch) => void;
  /**
   * The branch's base is another branch than at the read before. Not called
   * for the first read, which is what later ones are compared with.
   */
  onBaseChanged: (branch: Branch, previousBase: string) => void;
}

/** A base as a bare branch name. */
export function baseName(baseBranch: string): string {
  return baseBranch.trim().replace(/^origin\//, '');
}

/**
 * Read `branchId` now and after each `branch-changed` that can be about it:
 * one that names it, or the feed's lag recovery, which names nothing.
 * Returns the function that stops the watch.
 *
 * Changes that arrive while a read is in flight are answered by one more
 * read after it, so a burst of writes costs two reads and the last write is
 * always seen. A read that fails, or finds the branch deleted, changes
 * nothing: the diff route closes itself when its branch is gone.
 */
export function watchBranchBase(branchId: string, handlers: BranchBaseWatchHandlers): () => void {
  let stopped = false;
  let reading = false;
  let readAgain = false;
  let seenBase: string | null = null;

  async function read(): Promise<void> {
    if (reading) {
      readAgain = true;
      return;
    }
    reading = true;
    try {
      do {
        readAgain = false;
        let branch: Branch | null = null;
        try {
          branch = await commands.getBranch(branchId);
        } catch (e) {
          console.warn('Failed to load branch:', e);
        }
        if (stopped) return;
        if (!branch) continue;
        const base = baseName(branch.baseBranch);
        const previous = seenBase;
        seenBase = base;
        handlers.onBranch?.(branch);
        if (previous !== null && previous !== base) {
          handlers.onBaseChanged(branch, previous);
        }
      } while (readAgain && !stopped);
    } finally {
      reading = false;
    }
  }

  const unlisten = listenToEvent<BranchChangedEvent>('branch-changed', (payload) => {
    if (payload.branchId === null || payload.branchId === branchId) void read();
  });
  void read();

  return () => {
    stopped = true;
    unlisten();
  };
}
