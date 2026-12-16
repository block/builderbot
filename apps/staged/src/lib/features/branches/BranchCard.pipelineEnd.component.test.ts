import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, BranchTimeline, CommitTimelineItem, SessionStatusPayload } from '../../types';

// A squash or rebase the card started, followed to the end of its session
// through what the app really does: the command answers with a session id,
// the session's terminal event reaches the central status listener and the
// card, and the card loads its timeline again.
//
// The card, its timeline and rows, the placeholder store, the status
// listener and `invalidateBranchTimeline` are the real ones. Only the
// transport is replaced (events are delivered by hand), the backend commands
// answer from this file, and the card's dialogs and menus are stubbed out.
//
// The tests that existed while a refused squash left "Squashing… Generating
// commit" on the card never ended a session: they stopped at the command's
// answer, or fed the timeline a row that was already there. Here the reload
// after the terminal event returns what the backend returns, including a
// timeline with no row for the session at all.

interface ActionsBarProps {
  onSquashCommits?: () => void;
  onRebaseBranch?: () => void;
}

const { cmd, events, toast, actionsBar } = vi.hoisted(() => {
  const emptyTimeline: BranchTimeline = {
    commits: [],
    notes: [],
    reviews: [],
    images: [],
    gitState: null,
  };
  type Listener = (payload: unknown) => void;
  const listeners = new Map<string, Set<Listener>>();
  return {
    actionsBar: { props: null as ActionsBarProps | null },
    toast: { success: vi.fn(), error: vi.fn(), dismiss: vi.fn() },
    events: {
      listeners,
      /** Deliver a backend event to everything listening, as the transport does. */
      emit(event: string, payload: unknown) {
        for (const listener of [...(listeners.get(event) ?? [])]) listener(payload);
      },
    },
    cmd: {
      getBranchTimeline: vi.fn(
        async (_branchId: string, _options?: { force?: boolean }) => emptyTimeline
      ),
      squashCommits: vi.fn(async (_branchId: string, _provider?: string) => ({
        sessionId: 'session-squash',
        sessionStatus: 'running',
      })),
      rebaseBranch: vi.fn(async (_branchId: string, _provider?: string) => ({
        sessionId: 'session-rebase',
        sessionStatus: 'running',
      })),
    },
  };
});

vi.mock('svelte-sonner', () => ({ toast }));
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  listenToEvent: (event: string, listener: (payload: unknown) => void) => {
    const set = events.listeners.get(event) ?? new Set();
    events.listeners.set(event, set);
    set.add(listener);
    return () => set.delete(listener);
  },
}));
// `invalidateBranchTimeline` is left as it is: it is how the listener tells
// the card to load again.
vi.mock('../../commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../commands')>()),
  listProjectNotes: async () => [],
  getBranchTimelineWithRevalidation: () => ({ cached: null, fresh: null }),
  refreshBranchGitState: async () => {},
  // What the listener asks for when it is established.
  getActiveSessions: async () => [],
  getSessionReconcileStates: async () => [],
  getSessionWakeups: async () => ({}),
  ...cmd,
}));
// The rows' live hints read the window's session stream, which is not open.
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
vi.mock('./dragDrop', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./dragDrop')>()),
  subscribeDragDrop: () => () => {},
}));
vi.mock(
  '../timeline/ImageViewerModal.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('../sessions/SessionModal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock(
  '../sessions/NewSessionModal.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('../notes/NoteModal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../notes/WriteNoteModal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock(
  '../../shared/ConfirmDeleteDialog.svelte',
  () => import('../sessions/testStubs/ConfirmDeleteDialogStub.svelte')
);
vi.mock('./BranchCardHeaderInfo.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock(
  './BranchImagePicker.svelte',
  () => import('../sessions/testStubs/BranchImagePickerStub.svelte')
);
// The "more" menu renders nothing and records the props the card gave it:
// "Squash Commits" and "Rebase Branch" are its items, covered by its own
// component test.
vi.mock('./BranchCardActionsBar.svelte', () => ({
  default: (_anchor: unknown, props: ActionsBarProps) => {
    actionsBar.props = props;
  },
}));

import BranchCard from './BranchCard.svelte';
import { getPendingSessionItems, removePendingSession } from './branchSessionLaunch.svelte';
import { listenForSessionStatus } from '../../listeners/sessionStatusListener';

const branch: Branch = {
  id: 'branch-1',
  projectId: 'project-1',
  projectRepoId: null,
  branchName: 'cart-ui',
  baseBranch: 'cart-api',
  prNumber: null,
  headRepo: null,
  branchType: 'local',
  workspaceName: null,
  workstationId: null,
  workspaceStatus: null,
  setupComplete: true,
  worktreePath: '/tmp/worktree',
  createdAt: 1,
  updatedAt: 1,
  prState: null,
  prChecksStatus: null,
  prReviewDecision: null,
  prMergeable: null,
  prDraft: null,
  prUrl: null,
  prUpdatedAt: null,
  prFetchedAt: null,
  prHeadSha: null,
  prTitle: null,
  deferredPush: null,
  deferredPushRequestedAt: null,
};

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

/** The branch's own commit, which is on the timeline throughout. */
const ownCommit = commit({ sha: 'a'.repeat(40), shortSha: 'aaaaaaa', subject: 'feat: cart ui' });

function timelineOf(...pending: CommitTimelineItem[]): BranchTimeline {
  return { commits: [ownCommit, ...pending], notes: [], reviews: [], images: [], gitState: null };
}

/** What the squash's guard printed, as the backend's error carries it. */
const REFUSAL =
  'Restack first: 1 commit(s) up to abc1234 on this branch belong to its parent, and a squash would fold them into the one commit it makes. Rebase this branch, which leaves them behind, then squash.';
const REFUSAL_ERROR = `Check for a parent's commits failed:\n\n${REFUSAL}\n`;

/**
 * The session the next squash or rebase is answered with. A new one for each
 * test, as every start has in the app: the placeholder store remembers the
 * sessions that ended.
 */
let sessionId = '';
let sessionCount = 0;

/** The squash's row while it runs: its pending commit. */
function runningSquashRow(): CommitTimelineItem {
  return commit({
    id: 'commit-squash',
    subject: 'Squash commits',
    sessionId,
    sessionStatus: 'running',
    pipelineKind: 'squash',
    timestamp: 2,
    sortTimestamp: 2,
  });
}

/** The same row once the guard refused: the backend keeps it. */
function refusedSquashRow(): CommitTimelineItem {
  return {
    ...runningSquashRow(),
    sessionStatus: 'error',
    completionReason: 'turn_complete',
    sessionErrorMessage: REFUSAL_ERROR,
  };
}

/** The branch's own commit as the card shows it, which is the oldest row. */
const OWN_COMMIT_ROW = expect.stringContaining('feat: cart ui');

let card: ReturnType<typeof mount> | null = null;
let stopListening: (() => void) | null = null;

/** Every row on the card's timeline, as `title | subtitle`. */
function rows(): string[] {
  flushSync();
  return [...document.querySelectorAll<HTMLElement>('.timeline-row')].map((row) => {
    const title = row.querySelector('.timeline-title')?.textContent?.trim() ?? '';
    const meta = row.querySelector('.meta-item')?.textContent?.trim() ?? '';
    return `${title} | ${meta}`;
  });
}

function rowTitled(title: string): HTMLElement | undefined {
  return [...document.querySelectorAll<HTMLElement>('.timeline-row')].find(
    (row) => row.querySelector('.timeline-title')?.textContent?.trim() === title
  );
}

/** Mounts the card and waits for its first timeline. */
async function mountCard() {
  const target = document.createElement('div');
  document.body.appendChild(target);
  card = mount(BranchCard, { target, props: { branch, deleting: false } });
  await vi.waitFor(() => expect(rows()).toEqual([OWN_COMMIT_ROW]));
}

/** The backend's terminal event for a session of this branch. */
function sessionEnds(endedSessionId: string, payload: Partial<SessionStatusPayload>) {
  events.emit('session-status-changed', {
    sessionId: endedSessionId,
    branchId: branch.id,
    projectId: branch.projectId,
    ...payload,
  });
}

beforeEach(() => {
  // jsdom has none; the timeline watches its footer's width with one.
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    }
  );
  // jsdom has none either. A placeholder that is taken away slides out, and
  // the row is in the document until that animation finishes: this one
  // finishes as soon as it is asked to.
  Element.prototype.animate = () =>
    ({
      cancel() {},
      currentTime: 0,
      playState: 'finished',
      set onfinish(finished: (() => void) | null) {
        queueMicrotask(() => finished?.());
      },
    }) as unknown as Animation;
  sessionId = `session-${++sessionCount}`;
  const started = async () => ({ sessionId, sessionStatus: 'running' });
  cmd.squashCommits.mockImplementation(started);
  cmd.rebaseBranch.mockImplementation(started);
  cmd.getBranchTimeline.mockResolvedValue(timelineOf());
  stopListening = listenForSessionStatus();
});

afterEach(() => {
  if (card) unmount(card);
  card = null;
  stopListening?.();
  stopListening = null;
  document.body.innerHTML = '';
  // A placeholder a failing test left is not the next test's.
  for (const item of getPendingSessionItems(branch.id)) removePendingSession(branch.id, item.key);
  actionsBar.props = null;
  events.listeners.clear();
  toast.error.mockClear();
  for (const fn of Object.values(cmd)) fn.mockReset();
  delete (Element.prototype as Partial<Element>).animate;
  vi.unstubAllGlobals();
});

describe('BranchCard when a squash its guard refused ends', () => {
  /** Starts the squash and waits for its "Squashing…" placeholder. */
  async function squashStarted() {
    actionsBar.props!.onSquashCommits!();
    await vi.waitFor(() =>
      expect(rows()).toEqual([OWN_COMMIT_ROW, 'Squashing… | Generating commit'])
    );
    expect(cmd.squashCommits).toHaveBeenCalledWith('branch-1', undefined);
  }

  it('replaces the spinner with a failed row that says why nothing was squashed', async () => {
    await mountCard();
    // The session is over before a timeline with its row has been loaded:
    // the fetch and the guard take a second or two.
    await squashStarted();

    cmd.getBranchTimeline.mockResolvedValue(timelineOf(refusedSquashRow()));
    sessionEnds(sessionId, {
      status: 'error',
      errorMessage: REFUSAL_ERROR,
      completionReason: 'turn_complete',
    });

    await vi.waitFor(() => expect(rows()).toEqual([OWN_COMMIT_ROW, `Squash commits | ${REFUSAL}`]));
    expect(cmd.getBranchTimeline).toHaveBeenLastCalledWith('branch-1', { force: true });
    expect(getPendingSessionItems('branch-1')).toEqual([]);

    const row = rowTitled('Squash commits')!;
    // The line is cut short on the card: its title has all of it.
    expect(row.querySelector('.meta-item')?.getAttribute('title')).toBe(REFUSAL);
    // Nothing was left half done, so there is nothing to resume.
    expect(row.textContent).not.toContain('Resume');
    expect(row.textContent).not.toContain('Session finished');
  });

  // What the backend did before it kept the row, and what it still does for
  // a squash or rebase that is stopped, or a rebase with nothing to do: the
  // session ends and no timeline has a row for it.
  it.each([
    ['was refused and left no row', { status: 'error', errorMessage: REFUSAL_ERROR }],
    ['was stopped', { status: 'cancelled', completionReason: 'interrupted' }],
    ['finished with nothing to show', { status: 'completed', completionReason: 'turn_complete' }],
  ] as const)('drops the spinner of a session that %s', async (_ending, payload) => {
    await mountCard();
    await squashStarted();
    const loadsBefore = cmd.getBranchTimeline.mock.calls.length;

    sessionEnds(sessionId, payload);

    // With the event, not with the reload: the reload has no row to prune by.
    expect(getPendingSessionItems('branch-1')).toEqual([]);
    await vi.waitFor(() => expect(rows()).toEqual([OWN_COMMIT_ROW]));
    // And it is still gone once the reload the event forced has landed.
    await vi.waitFor(() => expect(cmd.getBranchTimeline).toHaveResolvedTimes(loadsBefore + 1));
    expect(cmd.getBranchTimeline).toHaveBeenLastCalledWith('branch-1', { force: true });
    expect(rows()).toEqual([OWN_COMMIT_ROW]);
  });

  it('puts up no spinner when the session ended before the command answered', async () => {
    await mountCard();
    let answer!: (value: { sessionId: string; sessionStatus: string }) => void;
    cmd.squashCommits.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    actionsBar.props!.onSquashCommits!();

    cmd.getBranchTimeline.mockResolvedValue(timelineOf(refusedSquashRow()));
    sessionEnds(sessionId, { status: 'error', errorMessage: REFUSAL_ERROR });
    answer({ sessionId, sessionStatus: 'running' });

    await vi.waitFor(() => expect(rows()).toEqual([OWN_COMMIT_ROW, `Squash commits | ${REFUSAL}`]));
    expect(getPendingSessionItems('branch-1')).toEqual([]);
  });

  it('leaves the spinner of a session that is still running to its timeline row', async () => {
    await mountCard();
    await squashStarted();

    // Another session of the branch ends; this one goes on.
    cmd.getBranchTimeline.mockResolvedValue(timelineOf(runningSquashRow()));
    sessionEnds('some-other-session', { status: 'completed' });

    await vi.waitFor(() =>
      expect(rows()).toEqual([OWN_COMMIT_ROW, 'Squash commits | Generating commit'])
    );
  });
});

describe('BranchCard when a rebase ends with no row', () => {
  it('drops the "Rebasing…" spinner of a rebase that had nothing to do', async () => {
    await mountCard();
    actionsBar.props!.onRebaseBranch!();
    await vi.waitFor(() =>
      expect(rows()).toEqual([OWN_COMMIT_ROW, 'Rebasing… | Generating commit'])
    );

    sessionEnds(sessionId, { status: 'completed', completionReason: 'turn_complete' });

    expect(getPendingSessionItems('branch-1')).toEqual([]);
    await vi.waitFor(() => expect(rows()).toEqual([OWN_COMMIT_ROW]));
  });
});
