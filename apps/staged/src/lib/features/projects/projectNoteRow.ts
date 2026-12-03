/**
 * What a project-notes row reads: the type, title and subtitle ProjectSection
 * hands TimelineRow for one note. The branch timeline builds its note items
 * the same way; the two differ in that a project stub is untitled, so a failed
 * project row shows the failure copy as its title with no subtitle.
 *
 * A project session can also end its turn with repo sessions still going. If
 * it armed a wake-up for them, Staged starts its next turn when they end, and
 * the row reads as running until then: the spinner and the children's badges,
 * with nothing saying it is waiting. A note it has already written keeps its
 * own words under the spinner: its title, and its date when there are no
 * badges to show. If it did not arm one, the row is a finished one that says
 * how many are still running, ahead of the children's badges.
 */

import type { ProjectNote, SessionWakeup } from '../../types';
import type { TimelineItemType } from '../timeline/TimelineRow.svelte';
import { formatNoteTimestamp } from '../notes/noteTimestamps';
import {
  finishedSecondaryMeta,
  runningSecondaryMeta,
  type ChildSessionBadgeProps,
} from '../timeline/childSessionBadges';
import { failedArtifactSubtitle } from '../timeline/sessionFailureCopy';
import { isWaitingOnWakeup } from '../sessions/sessionWakeup';
import { noteRowPhase } from '../timeline/sessionRowState';

export type ProjectNoteRow = {
  type: TimelineItemType;
  title: string;
  secondaryMeta: string | undefined;
};

export type ProjectNoteRowSource = Pick<
  ProjectNote,
  | 'sessionId'
  | 'sessionStatus'
  | 'content'
  | 'title'
  | 'completionReason'
  | 'createdAt'
  | 'updatedAt'
  | 'completedAt'
  | 'rateLimitResetsAt'
  | 'rateLimitKind'
>;

export type ProjectNoteRowLive = {
  deleting: boolean;
  /** Clock for the done row's relative timestamp. */
  nowMs: number;
  /** The running session's ACP title, once it has one. */
  liveTitle?: string;
  /** The running session's newest message: agent output, or a reply sent since. */
  liveHint?: string;
  /**
   * Repo sessions the session has in flight. They take a running row's
   * subtitle over, and follow a finished row's line about them.
   */
  childBadges?: ChildSessionBadgeProps[];
  /**
   * The session's armed wake-up, when it has one. A session waiting on it
   * reads as running (`noteRowPhase`).
   */
  wakeup?: SessionWakeup | null;
};

/** The title of a note that has been written. */
function writtenNoteTitle(note: ProjectNoteRowSource): string {
  return note.title || 'Untitled note';
}

/**
 * Whether the session is waiting to be woken with its note already written:
 * without the wake-up, the row would be the finished note's.
 */
function isWaitingWithWrittenNote(
  note: ProjectNoteRowSource,
  wakeup: SessionWakeup | null | undefined
): boolean {
  return isWaitingOnWakeup(note.sessionStatus, wakeup) && noteRowPhase(note) === 'done';
}

export function projectNoteRow(
  note: ProjectNoteRowSource,
  live: ProjectNoteRowLive
): ProjectNoteRow {
  const childBadges = live.childBadges ?? [];
  // What a finished session's row says about its repo sessions, if anything.
  const finishedMeta = finishedSecondaryMeta(childBadges);
  let row: ProjectNoteRow;
  switch (noteRowPhase(note, live.wakeup)) {
    // Project sessions start running, so a queued status never reaches a
    // project note today; if one did it would read as running, as before.
    case 'queued':
    case 'running':
      if (isWaitingWithWrittenNote(note, live.wakeup)) {
        // No turn is running, so nothing is being generated and the stream
        // brings no title or hint. The row says what the finished note's row
        // says: its title and when it was written. The badges of the repo
        // sessions it started take the date's place, as they take a running
        // row's hint.
        row = {
          type: 'generating-note',
          title: writtenNoteTitle(note),
          secondaryMeta: childBadges.length > 0 ? undefined : formatNoteTimestamp(note, live.nowMs),
        };
      } else {
        // In a turn, or waiting to be woken before writing its note. A
        // waiting session has no live title or hint, so its row reads as a
        // running one does before the stream has brought any.
        row = {
          type: 'generating-note',
          title: live.liveTitle ?? 'Generating note…',
          secondaryMeta: runningSecondaryMeta(childBadges, live.liveHint),
        };
      }
      break;
    case 'failed':
      row = {
        type: 'failed-note',
        title: failedArtifactSubtitle(note.completionReason, 'note', {
          rateLimitResetsAt: note.rateLimitResetsAt,
          rateLimitKind: note.rateLimitKind,
        }),
        secondaryMeta: finishedMeta,
      };
      break;
    case 'done':
      row = {
        type: 'note',
        title: writtenNoteTitle(note),
        secondaryMeta: finishedMeta ?? formatNoteTimestamp(note, live.nowMs),
      };
      break;
  }
  if (live.deleting) row.secondaryMeta = 'Deleting...';
  return row;
}
