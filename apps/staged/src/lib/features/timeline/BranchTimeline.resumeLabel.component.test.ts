import { flushSync, mount, tick, unmount } from 'svelte';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  BranchTimeline as BranchTimelineData,
  CommitTimelineItem,
  IndependentPhase,
  NoteTimelineItem,
  ReviewTimelineItem,
} from '../../types';

/**
 * The label a branch timeline hands the Resume button of a paused row. A
 * paused session that will resume by itself reads "Resume now"; one left for
 * a manual resume reads "Resume", like any session that ended. The answer is
 * the row's `willAutoResume`, sent by the backend with each commit, note and
 * review.
 *
 * An independent commit session keeps that promise only where its button is
 * a Resume. One that paused while landing is not resumed where it stopped:
 * its button puts it back on the branch's queue and reads "Retry
 * integration", whether or not the scheduler will do the same by itself.
 */

vi.mock('./TimelineRow.svelte', () => import('../sessions/testStubs/TimelineRowStub.svelte'));
vi.mock(
  './TimelineContextMenu.svelte',
  () => import('../sessions/testStubs/TimelineContextMenuStub.svelte')
);
// No row here is running, so there are no live hints to fetch.
vi.mock('./liveSessionHints', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./liveSessionHints')>()),
  createLiveSessionRows: () => ({
    sync: () => {},
    hint: () => undefined,
    title: () => undefined,
    destroy: () => {},
  }),
}));

import BranchTimeline from './BranchTimeline.svelte';

type Paused = {
  sessionId: string;
  willAutoResume?: boolean;
  independentPhase?: IndependentPhase;
};

/** The session fields of a row whose session paused on the network. */
function paused({ sessionId, willAutoResume }: Paused) {
  return {
    sessionId,
    sessionStatus: 'paused',
    completionReason: 'rate_limited',
    rateLimitKind: 'network',
    willAutoResume,
  };
}

function pendingCommit(row: Paused): CommitTimelineItem {
  return {
    id: `commit-${row.sessionId}`,
    sha: '',
    shortSha: '',
    subject: 'Fix the flake',
    author: '',
    authorEmail: '',
    timestamp: 1_000,
    sortTimestamp: 1_000,
    order: 0,
    isOwnCommit: true,
    independentPhase: row.independentPhase ?? null,
    ...paused(row),
  } as CommitTimelineItem;
}

function emptyNote(row: Paused): NoteTimelineItem {
  return {
    id: `note-${row.sessionId}`,
    title: 'Audit',
    content: '',
    isPollingForNote: false,
    createdAt: 2_000_000,
    updatedAt: 2_000_000,
    completedAt: null,
    suggestedNextCommitStep: null,
    suggestedNextNoteStep: null,
    subtype: null,
    lastChatMessageAt: null,
    chatReadAt: null,
    readAt: null,
    ...paused(row),
  } as NoteTimelineItem;
}

function emptyReview(row: Paused): ReviewTimelineItem {
  return {
    id: `review-${row.sessionId}`,
    commitSha: 'abc1234',
    scope: 'commit',
    sessionProvider: 'claude',
    title: null,
    commentCount: 0,
    annotationCount: 0,
    warningCount: 0,
    createdAt: 3_000_000,
    updatedAt: 3_000_000,
    completedAt: null,
    ...paused(row),
  } as ReviewTimelineItem;
}

let timelineView: ReturnType<typeof mount> | null = null;

async function mountTimeline(timeline: Partial<BranchTimelineData>) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  timelineView = mount(BranchTimeline, {
    target,
    props: {
      timeline: { commits: [], notes: [], reviews: [], images: [], gitState: null, ...timeline },
      onResumeClick: () => {},
    },
  });
  for (let i = 0; i < 8; i++) await tick();
  flushSync();
}

function resumeLabel(sessionId: string): string | undefined {
  const row = document.querySelector<HTMLElement>(
    `[data-testid="timeline-row"][data-session-id="${sessionId}"]`
  );
  if (!row) throw new Error(`no row for ${sessionId}`);
  return row.querySelector('[data-testid="row-resume"]')?.textContent?.trim();
}

// jsdom has no ResizeObserver; the timeline measures its own height with one.
beforeAll(() => {
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
});

afterAll(() => {
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
});

describe('BranchTimeline Resume label on a paused row', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
  });

  afterEach(() => {
    if (timelineView) unmount(timelineView);
    timelineView = null;
  });

  const kinds: [string, (row: Paused) => Partial<BranchTimelineData>][] = [
    ['commit', (row) => ({ commits: [pendingCommit(row)] })],
    ['note', (row) => ({ notes: [emptyNote(row)] })],
    ['review', (row) => ({ reviews: [emptyReview(row)] })],
  ];

  for (const [kind, timelineWith] of kinds) {
    it(`reads "Resume now" on a paused ${kind} that will resume by itself`, async () => {
      await mountTimeline(timelineWith({ sessionId: 'waiting', willAutoResume: true }));
      expect(resumeLabel('waiting')).toBe('Resume now');
    });

    it(`reads "Resume" on a paused ${kind} left for a manual resume`, async () => {
      await mountTimeline(timelineWith({ sessionId: 'manual', willAutoResume: false }));
      expect(resumeLabel('manual')).toBe('Resume');
    });

    it(`reads "Resume" on a paused ${kind} whose row does not say`, async () => {
      await mountTimeline(timelineWith({ sessionId: 'unknown' }));
      expect(resumeLabel('unknown')).toBe('Resume');
    });
  }

  it('keeps the promise on an independent commit paused while implementing', async () => {
    await mountTimeline({
      commits: [
        pendingCommit({
          sessionId: 'waiting',
          willAutoResume: true,
          independentPhase: 'implementing',
        }),
        pendingCommit({
          sessionId: 'manual',
          willAutoResume: false,
          independentPhase: 'implementing',
        }),
      ],
    });

    expect(resumeLabel('waiting')).toBe('Resume now');
    expect(resumeLabel('manual')).toBe('Resume');
  });

  it('reads "Retry integration" on an independent commit paused while landing', async () => {
    await mountTimeline({
      commits: [
        pendingCommit({
          sessionId: 'waiting',
          willAutoResume: true,
          independentPhase: 'awaiting_integration',
        }),
        pendingCommit({
          sessionId: 'manual',
          willAutoResume: false,
          independentPhase: 'awaiting_integration',
        }),
      ],
    });

    expect(resumeLabel('waiting')).toBe('Retry integration');
    expect(resumeLabel('manual')).toBe('Retry integration');
  });
});
