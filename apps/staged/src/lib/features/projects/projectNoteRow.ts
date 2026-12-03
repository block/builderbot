/**
 * What a project-notes row reads: the type, title and subtitle ProjectSection
 * hands TimelineRow for one note. The branch timeline builds its note items
 * the same way; the two differ in that a project stub is untitled, so a failed
 * project row shows the failure copy as its title with no subtitle.
 *
 * A project session can also end its turn with repo sessions still going. If
 * it armed a wake-up for them, Staged starts its next turn when they end, and
 * the row reads as running until then: the spinner and the children's badges,
 * with nothing saying it is waiting. If it did not, the row is a finished one
 * that says how many are still running, ahead of the children's badges.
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

/**
 * The title a session waiting to be woken has already given its note, if it
 * has written one. A session in a turn does not show it: its row follows the
 * turn's live title.
 */
function waitingNoteTitle(
  note: ProjectNoteRowSource,
  wakeup: SessionWakeup | null | undefined
): string | undefined {
  if (!isWaitingOnWakeup(note.sessionStatus, wakeup)) return undefined;
  return note.title.trim() || undefined;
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
    //
    // A session waiting to be woken is here too. The stream brings a title
    // and a hint for a session in a turn only, so its row has neither: it
    // keeps the title of a note it has already written, and its subtitle is
    // the badges of the repo sessions it started.
    case 'queued':
    case 'running':
      row = {
        type: 'generating-note',
        title: live.liveTitle ?? waitingNoteTitle(note, live.wakeup) ?? 'Generating note…',
        secondaryMeta: runningSecondaryMeta(childBadges, live.liveHint),
      };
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
        title: note.title || 'Untitled note',
        secondaryMeta: finishedMeta ?? formatNoteTimestamp(note, live.nowMs),
      };
      break;
  }
  if (live.deleting) row.secondaryMeta = 'Deleting...';
  return row;
}
