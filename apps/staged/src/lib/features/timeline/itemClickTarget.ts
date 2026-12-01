/**
 * What a click on a branch timeline row's body opens.
 *
 * A finished row opens its artifact: a commit or review its diff, a note its
 * dialog, an image its viewer. A row whose session is queued, running or
 * failed has no artifact to show yet, so it opens the session instead, the
 * way the row's chat button does; the host shows the note dialog with its
 * chat open for a note session and the session dialog for the rest.
 *
 * Rows with nothing to open (git state, provisioning, the load error, a row
 * being deleted, a placeholder with no session yet) return `null`, and the
 * timeline passes them no click handler, so they don't read as clickable.
 */

import type { SessionRowPhase } from './sessionRowState';

/** The fields of a timeline row that decide what its click opens. */
export interface ItemClickSource {
  /** The row's `TimelineItemType`. */
  type: string;
  /** Set on session-backed artifact rows (commits, notes, reviews) only. */
  phase?: SessionRowPhase;
  deleting?: boolean;
  sessionId?: string;
  commitSha?: string;
  noteId?: string;
  reviewId?: string;
  imageId?: string;
}

export type ItemClickTarget =
  | { kind: 'commit'; commitSha: string }
  | { kind: 'note'; noteId: string }
  | { kind: 'review'; reviewId: string }
  | { kind: 'image'; imageId: string }
  | { kind: 'session'; sessionId: string };

export function itemClickTarget(item: ItemClickSource): ItemClickTarget | null {
  if (item.deleting) return null;
  switch (item.type) {
    case 'commit':
      return item.commitSha ? { kind: 'commit', commitSha: item.commitSha } : null;
    case 'note':
      return item.noteId ? { kind: 'note', noteId: item.noteId } : null;
    case 'review':
      return item.reviewId ? { kind: 'review', reviewId: item.reviewId } : null;
    case 'image':
      return item.imageId ? { kind: 'image', imageId: item.imageId } : null;
  }
  // Only session-backed artifact rows carry a phase, and their finished types
  // are handled above, so what is left is queued, running or failed.
  if (item.sessionId && item.phase && item.phase !== 'done') {
    return { kind: 'session', sessionId: item.sessionId };
  }
  return null;
}
