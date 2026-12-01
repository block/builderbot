import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  BranchTimeline as BranchTimelineData,
  CommitTimelineItem,
  NoteTimelineItem,
  ReviewTimelineItem,
} from '../../types';

// What a click on a row's body reaches, through the real timeline and its
// real rows: a queued, running or failed row opens its session
// (`onSessionClick`, the handler its chat button calls), and a finished row
// still opens its artifact and not the session. `itemClickTarget.test.ts` covers the decision alone;
// this covers the timeline building each row's phase from the timeline data
// and handing the row the right handler.

// The rows' live hints read the window's session stream. The test opens no
// stream, so a running row has no hint or live title and shows its stored
// title over the default "Generating …" line.
vi.mock('../../stores/sessionStream.svelte', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../stores/sessionStream.svelte')>()),
  sessionStream: {
    consume: () => ({ sync: () => {}, release: () => {} }),
    onAvailability: () => () => {},
    status: () => undefined,
    hintDerived: () => false,
    hint: () => undefined,
    title: () => undefined,
  },
}));

import BranchTimeline from './BranchTimeline.svelte';

type TimelineProps = ComponentProps<typeof BranchTimeline>;

function note(overrides: Partial<NoteTimelineItem>): NoteTimelineItem {
  return {
    id: 'note',
    title: 'Note',
    content: '',
    sessionId: null,
    sessionStatus: null,
    completionReason: null,
    isPollingForNote: false,
    createdAt: 1_000,
    updatedAt: 1_000,
    completedAt: null,
    suggestedNextCommitStep: null,
    suggestedNextNoteStep: null,
    subtype: null,
    lastChatMessageAt: null,
    chatReadAt: null,
    readAt: null,
    ...overrides,
  };
}

function commit(overrides: Partial<CommitTimelineItem>): CommitTimelineItem {
  return {
    id: null,
    sha: '',
    shortSha: '',
    subject: 'Commit',
    author: 'Dev',
    authorEmail: 'dev@example.com',
    timestamp: 1,
    sortTimestamp: 1,
    order: 0,
    sessionId: null,
    sessionStatus: null,
    completionReason: null,
    isOwnCommit: true,
    ...overrides,
  };
}

function review(overrides: Partial<ReviewTimelineItem>): ReviewTimelineItem {
  return {
    id: 'review',
    commitSha: 'abc1234',
    scope: 'branch',
    sessionId: null,
    sessionStatus: null,
    sessionProvider: null,
    completionReason: null,
    title: null,
    commentCount: 0,
    annotationCount: 0,
    warningCount: 0,
    createdAt: 1_000,
    updatedAt: 1_000,
    completedAt: null,
    ...overrides,
  };
}

function timelineOf(rows: Partial<BranchTimelineData>): BranchTimelineData {
  return { commits: [], notes: [], reviews: [], images: [], ...rows };
}

let component: ReturnType<typeof mount> | null = null;
let host: HTMLElement;

const handlers = {
  onSessionClick: vi.fn(),
  onCommitClick: vi.fn(),
  onNoteClick: vi.fn(),
  onReviewClick: vi.fn(),
};

function render(props: Partial<TimelineProps> & { timeline: BranchTimelineData }) {
  component = mount(BranchTimeline, { target: host, props: { ...handlers, ...props } });
  flushSync();
}

/** The row showing `title`. */
function rowTitled(title: string): HTMLElement {
  const found = [...host.querySelectorAll<HTMLElement>('.timeline-row')].filter(
    (row) => row.querySelector('.timeline-title')?.textContent?.trim() === title
  );
  if (found.length !== 1) throw new Error(`${found.length} rows titled "${title}"`);
  return found[0];
}

/** A click on the row's title: it bubbles to the row body as a real one does. */
function clickBody(row: HTMLElement) {
  const title = row.querySelector<HTMLElement>('.timeline-title');
  if (!title) throw new Error('title not rendered');
  title.click();
  flushSync();
}

function expectNoArtifactOpened() {
  expect(handlers.onCommitClick).not.toHaveBeenCalled();
  expect(handlers.onNoteClick).not.toHaveBeenCalled();
  expect(handlers.onReviewClick).not.toHaveBeenCalled();
}

beforeEach(() => {
  // jsdom has none; the timeline watches its footer's width with one.
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  host = document.createElement('div');
  document.body.appendChild(host);
  for (const handler of Object.values(handlers)) handler.mockClear();
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  host.remove();
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
});

describe('BranchTimeline row body click', () => {
  // One timeline with a queued, a running, a failed and a finished row of
  // each kind, so every click has other rows' sessions to be confused with.
  const timeline = timelineOf({
    notes: [
      note({
        id: 'note-queued',
        title: 'Queued note',
        sessionId: 'note-queued-session',
        sessionStatus: 'queued',
      }),
      note({
        id: 'note-running',
        title: 'Running note',
        sessionId: 'note-running-session',
        sessionStatus: 'running',
      }),
      // Its session ended without writing the note.
      note({
        id: 'note-failed',
        title: 'Failed note',
        sessionId: 'note-failed-session',
        sessionStatus: 'error',
        completionReason: 'error',
      }),
      note({
        id: 'note-done',
        title: 'Finished note',
        content: 'The plan.',
        sessionId: 'note-done-session',
        sessionStatus: 'completed',
        updatedAt: 2_000,
        completedAt: 2_000,
      }),
    ],
    commits: [
      commit({
        id: 'commit-queued',
        subject: 'Queued commit',
        sessionId: 'commit-queued-session',
        sessionStatus: 'queued',
      }),
      commit({
        id: 'commit-running',
        subject: 'Running commit',
        sessionId: 'commit-running-session',
        sessionStatus: 'running',
      }),
      // Its session ended without making the commit.
      commit({
        id: 'commit-failed',
        subject: 'Failed commit',
        sessionId: 'commit-failed-session',
        sessionStatus: 'error',
        completionReason: 'error',
      }),
      commit({
        sha: 'abc1234def',
        shortSha: 'abc1234',
        subject: 'Finished commit',
        sessionId: 'commit-done-session',
        sessionStatus: 'completed',
      }),
    ],
    reviews: [
      review({
        id: 'review-queued',
        title: 'Queued review',
        sessionId: 'review-queued-session',
        sessionStatus: 'queued',
      }),
      review({
        id: 'review-running',
        title: 'Running review',
        sessionId: 'review-running-session',
        sessionStatus: 'running',
      }),
      review({
        id: 'review-done',
        title: 'Finished review',
        commentCount: 2,
        sessionId: 'review-done-session',
        sessionStatus: 'completed',
        completedAt: 2_000,
      }),
    ],
  });

  it.each([
    // The row's look: a queued row reads as pending, a failed one as failed.
    ['Queued note', 'pending', 'note-queued-session'],
    ['Failed note', 'failed', 'note-failed-session'],
    ['Queued commit', 'pending', 'commit-queued-session'],
    ['Failed commit', 'failed', 'commit-failed-session'],
    ['Queued review', 'pending', 'review-queued-session'],
  ] as const)('opens the session of the "%s" row', (title, look, sessionId) => {
    render({ timeline });
    const row = rowTitled(title);
    // The timeline read the row as queued or failed, not as a finished one.
    expect(row.classList.contains(look)).toBe(true);
    expect(row.classList.contains('clickable')).toBe(true);

    clickBody(row);

    expect(handlers.onSessionClick).toHaveBeenCalledTimes(1);
    expect(handlers.onSessionClick).toHaveBeenCalledWith(sessionId);
    expectNoArtifactOpened();
  });

  it.each([
    // What the row says it is doing: only a running row reads "Generating …"
    // (a queued one reads "Queued"), so the timeline built the running type.
    ['Running note', 'Generating note', 'note-running-session'],
    ['Running commit', 'Generating commit', 'commit-running-session'],
    ['Running review', 'Generating review', 'review-running-session'],
  ] as const)('opens the session of the "%s" row', (title, activity, sessionId) => {
    render({ timeline });
    const row = rowTitled(title);
    expect(row.textContent).toContain(activity);
    expect(row.textContent).not.toContain('Queued');
    expect(row.classList.contains('pending')).toBe(true);
    expect(row.classList.contains('clickable')).toBe(true);

    clickBody(row);

    expect(handlers.onSessionClick).toHaveBeenCalledTimes(1);
    expect(handlers.onSessionClick).toHaveBeenCalledWith(sessionId);
    expectNoArtifactOpened();
  });

  it('opens the session of a failed review row', () => {
    // A review whose session ended with nothing to show has no title either.
    render({
      timeline: timelineOf({
        reviews: [
          review({
            id: 'review-failed',
            sessionId: 'review-failed-session',
            sessionStatus: 'error',
            completionReason: 'error',
          }),
        ],
      }),
    });
    const row = rowTitled('Code Review');
    expect(row.classList.contains('failed')).toBe(true);

    clickBody(row);

    expect(handlers.onSessionClick).toHaveBeenCalledTimes(1);
    expect(handlers.onSessionClick).toHaveBeenCalledWith('review-failed-session');
    expectNoArtifactOpened();
  });

  it('opens a finished note on the note, not on its session', () => {
    render({ timeline });
    const row = rowTitled('Finished note');
    expect(row.classList.contains('pending')).toBe(false);
    expect(row.classList.contains('failed')).toBe(false);

    clickBody(row);

    expect(handlers.onNoteClick).toHaveBeenCalledTimes(1);
    expect(handlers.onNoteClick).toHaveBeenCalledWith({
      noteId: 'note-done',
      title: 'Finished note',
      content: 'The plan.',
      sessionId: 'note-done-session',
      updatedAt: 2_000,
      subtype: null,
    });
    expect(handlers.onSessionClick).not.toHaveBeenCalled();
  });

  it('opens a finished commit on its diff, not on its session', () => {
    render({ timeline });

    clickBody(rowTitled('Finished commit'));

    expect(handlers.onCommitClick).toHaveBeenCalledTimes(1);
    expect(handlers.onCommitClick).toHaveBeenCalledWith('abc1234def');
    expect(handlers.onSessionClick).not.toHaveBeenCalled();
  });

  it('opens a finished review on the review, not on its session', () => {
    render({ timeline });

    clickBody(rowTitled('Finished review'));

    expect(handlers.onReviewClick).toHaveBeenCalledTimes(1);
    expect(handlers.onReviewClick).toHaveBeenCalledWith('review-done');
    expect(handlers.onSessionClick).not.toHaveBeenCalled();
  });

  it('opens the session of a placeholder row for a session not on the timeline yet', () => {
    render({
      timeline: timelineOf({}),
      pendingItems: [
        { key: 'pending-1', type: 'queued-note', title: 'Starting note', sessionId: 'new-session' },
      ],
    });

    clickBody(rowTitled('Starting note'));

    expect(handlers.onSessionClick).toHaveBeenCalledTimes(1);
    expect(handlers.onSessionClick).toHaveBeenCalledWith('new-session');
  });

  it('leaves a queued, running or failed row unclickable when the host opens no sessions', () => {
    render({ timeline, onSessionClick: undefined });

    for (const title of [
      'Queued note',
      'Running note',
      'Failed note',
      'Queued commit',
      'Running commit',
      'Failed commit',
    ]) {
      const row = rowTitled(title);
      expect(row.classList.contains('clickable')).toBe(false);
      clickBody(row);
    }
    expectNoArtifactOpened();
    // A finished row keeps its own handler.
    expect(rowTitled('Finished note').classList.contains('clickable')).toBe(true);
  });
});
