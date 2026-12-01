/**
 * What a project-notes row reads: the type, title and subtitle ProjectSection
 * hands TimelineRow for one note. The branch timeline builds its note items
 * the same way; the two differ in that a project stub is untitled, so a failed
 * project row shows the failure copy as its title with no subtitle.
 *
 * A project session can also end its turn with repo sessions still going. If
 * it armed a wake-up for them it is waiting: the row says what on, and a note
 * it has not written yet reads as waiting, not failed. If it did not, the row
 * says how many are still running. Either line takes the subtitle's place,
 * ahead of the children's badges.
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
  /** The session's armed wake-up, when it has one. */
  wakeup?: SessionWakeup | null;
};

export function projectNoteRow(
  note: ProjectNoteRowSource,
  live: ProjectNoteRowLive
): ProjectNoteRow {
  const childBadges = live.childBadges ?? [];
  // What a finished session's row says about its repo sessions, if anything.
  const finishedMeta = finishedSecondaryMeta(note.sessionStatus, live.wakeup, childBadges);
  let row: ProjectNoteRow;
  switch (noteRowPhase(note, live.wakeup)) {
    // Project sessions start running, so a queued status never reaches a
    // project note today; if one did it would read as running, as before.
    case 'queued':
    case 'running':
      row = {
        type: 'generating-note',
        title: live.liveTitle ?? 'Generating note…',
        secondaryMeta: runningSecondaryMeta(childBadges, live.liveHint),
      };
      break;
    // Nothing written yet, and none expected until the session is woken. The
    // stub is untitled, so what it waits on is the title; with badges the
    // subtitle would only repeat it.
    case 'waiting':
      row = {
        type: 'waiting-note',
        title: finishedMeta ?? 'Waiting on repo sessions',
        secondaryMeta: undefined,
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
