import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { QueuedSessionMessage, Session, SessionMessage } from '../../types';

/**
 * The chat pane of an independent commit session that ended before its
 * commits landed on the branch. Such a session is not resumed where it
 * stopped: it goes back on its branch's queue to land. The pane offers that
 * as "Retry integration" for every ending, and a queued follow-up sent from
 * here leaves the session queued, not running.
 *
 * While it waits on that queue the session still takes a reply, which other
 * queued sessions do not: the backend keeps it for the landing and the row
 * keeps its place, so nothing starts ahead of the queue.
 */

const { sessionRow, queued, resumeSessionMock, sendQueuedSessionMessageMock, pollSessionMock } =
  vi.hoisted(() => {
    const sessionRow = { current: null as Session | null };
    const queued = { current: [] as QueuedSessionMessage[] };
    return {
      sessionRow,
      queued,
      resumeSessionMock: vi.fn(async (..._args: unknown[]) => ({
        outcome: 'queuedForIntegration' as const,
        message: null,
      })),
      sendQueuedSessionMessageMock: vi.fn(async (_id: string) => {}),
      pollSessionMock: vi.fn(async (_id: string, _request: unknown) => ({
        session: sessionRow.current,
        queuedMessages: queued.current,
        messages: [] as SessionMessage[],
        acpMetadataMessages: [],
      })),
    };
  });

vi.mock('./ChatComposer.svelte', async () => {
  const { default: PromptInputStub } = await import('./testStubs/PromptInputStub.svelte');
  return { default: PromptInputStub, composerControlClass: '' };
});
vi.mock('../agents/AcpFixedConfigPicker.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock('./PlanCard.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock('./PipelineSteps.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock('./tool-calls/ToolCallCard.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock('./tool-calls/ToolCallHeader.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock('./NoteActivityCard.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock(
  '../../shared/markdown/DiagramViewerModal.svelte',
  () => import('./testStubs/EmptyStub.svelte')
);
vi.mock('../branches/dragDrop', () => ({ subscribeDragDrop: () => () => {} }));
vi.mock('../agents/agent.svelte', () => ({ agentState: { providers: [] } }));
vi.mock('../settings/preferences.svelte', () => ({
  // Read by the send control the pane hands the composer stub.
  preferences: { composerSendMode: 'queue' },
  setAcpConfigPref: vi.fn(),
}));
vi.mock('../../shared/draftCache', () => ({
  createDraftWriteScheduler: () => ({
    scheduleSave: vi.fn(),
    saveNow: vi.fn(async () => {}),
    clearNow: vi.fn(async () => {}),
    flush: vi.fn(async () => {}),
  }),
  loadDraft: async () => null,
  loadDraftContent: async () => null,
}));
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  listenToEvent: () => () => {},
}));
vi.mock('../../commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../commands')>()),
  getSession: async () => sessionRow.current,
  getLatestSessionMessages: async () => ({ data: [] }),
  getSessionMessages: async () => ({ data: [] }),
  getFreshSessionMessages: async () => [],
  getSessionMessagesSince: async () => [],
  getSessionAcpMetadataMessages: async () => [],
  getSessionAcpMetadataMessagesSince: async () => [],
  listQueuedSessionMessages: async () => queued.current,
  resumeSession: resumeSessionMock,
  sendQueuedSessionMessage: sendQueuedSessionMessageMock,
  pollSession: pollSessionMock,
}));

import SessionChatPane from './SessionChatPane.svelte';
import { reactiveProps } from './testStubs/reactiveProps.svelte';
import { RESUME_PROMPT } from '../../shared/resumePrompt';

const SESSION_ID = 'independent-session';
const BRANCH_ID = 'branch-1';

/** What the backend writes on a landing that did not pass its checks. */
const NOT_LANDED =
  'The integration did not land: no commit on the branch. The branch worktree was put back as it was.';

function row(overrides: Partial<Session> = {}): Session {
  return {
    id: SESSION_ID,
    status: 'error',
    provider: null,
    workingDir: null,
    errorMessage: NOT_LANDED,
    completionReason: 'turn_complete',
    independentPhase: 'integrating',
    ...overrides,
  } as unknown as Session;
}

function queuedMessage(id: string, content: string): QueuedSessionMessage {
  return {
    id,
    sessionId: SESSION_ID,
    branchId: BRANCH_ID,
    content,
    imageIds: [],
    status: 'queued',
    lastError: null,
    createdAt: 1,
    updatedAt: 1,
    claimedAt: null,
    ownerPid: null,
    sentMessageId: null,
  };
}

let pane: ReturnType<typeof mount> | null = null;

async function mountPane() {
  const props = reactiveProps({
    active: true,
    sessionId: SESSION_ID,
    branchId: BRANCH_ID,
    hashtagItems: [],
  });
  const target = document.createElement('div');
  document.body.appendChild(target);
  pane = mount(SessionChatPane, { target, props });
  await settle();
}

async function settle() {
  for (let i = 0; i < 8; i++) {
    await tick();
  }
  flushSync();
}

function button(label: string): HTMLButtonElement | null {
  return (
    [...document.querySelectorAll<HTMLButtonElement>('button')].find(
      (b) => b.textContent?.trim() === label
    ) ?? null
  );
}

const sendQueuedButton = () =>
  document.querySelector<HTMLButtonElement>('button[aria-label="Send queued message"]');

const removeQueuedButton = () =>
  document.querySelector<HTMLButtonElement>('button[aria-label="Remove from queue"]');

function composer(): HTMLElement {
  const input = document.querySelector<HTMLElement>('[data-testid="prompt-input"]');
  if (!input) throw new Error('composer input not rendered');
  return input;
}

function typeInComposer(text: string) {
  const input = composer();
  input.textContent = text;
  input.dispatchEvent(new InputEvent('input', { bubbles: true }));
  flushSync();
}

/** Cmd+Enter, or a click the disabled control would not take: the pane's own guard. */
async function send() {
  document.querySelector<HTMLElement>('[data-testid="composer-send"]')!.click();
  await settle();
}

const centerState = () => document.querySelector('.center-state')?.textContent?.trim() ?? null;

describe('SessionChatPane with an independent commit session that has yet to land', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
    queued.current = [];
    resumeSessionMock.mockClear();
    sendQueuedSessionMessageMock.mockClear();
    pollSessionMock.mockClear();
    vi.spyOn(console, 'error').mockImplementation(() => {});
  });

  afterEach(() => {
    if (pane) unmount(pane);
    pane = null;
    vi.restoreAllMocks();
  });

  it('offers Retry integration beside the reason a landing failed its check', async () => {
    // An error with its turn complete: not a resumable ending, and the row
    // carries the reason, so the pane shows it as an error.
    sessionRow.current = row();
    await mountPane();

    expect(document.body.textContent).toContain(NOT_LANDED);
    expect(button('Resume')).toBeNull();
    const retry = button('Retry integration');
    expect(retry).not.toBeNull();

    retry!.click();
    await settle();

    expect(resumeSessionMock).toHaveBeenCalledTimes(1);
    expect(resumeSessionMock.mock.calls[0].slice(0, 2)).toEqual([SESSION_ID, RESUME_PROMPT]);
    // Back on the branch's queue: nothing left to retry, and no turn to poll.
    expect(button('Retry integration')).toBeNull();
    expect(document.querySelector('.thinking')).toBeNull();
  });

  it('offers it on a stopped landing whose worktree was left needing attention', async () => {
    sessionRow.current = row({
      status: 'cancelled',
      completionReason: 'interrupted',
      errorMessage: 'The branch worktree could not be put back and needs attention.',
    });
    await mountPane();

    expect(button('Retry integration')).not.toBeNull();
    expect(button('Resume')).toBeNull();
  });

  it('offers it for an ending that left no reason to show', async () => {
    sessionRow.current = row({ errorMessage: null });
    await mountPane();

    expect(document.body.textContent).toContain(
      'This session’s commits have not landed on the branch.'
    );
    expect(document.body.textContent).not.toContain('This session can be resumed.');
    expect(button('Retry integration')).not.toBeNull();
  });

  it('keeps the plain error, with no action, for a failed serial session', async () => {
    sessionRow.current = row({ independentPhase: null, errorMessage: 'The agent failed.' });
    await mountPane();

    expect(document.body.textContent).toContain('The agent failed.');
    expect(button('Retry integration')).toBeNull();
    expect(button('Resume')).toBeNull();
  });

  it('offers nothing once the commits have landed', async () => {
    sessionRow.current = row({
      status: 'completed',
      errorMessage: null,
      independentPhase: 'integrated',
    });
    await mountPane();

    expect(button('Retry integration')).toBeNull();
    expect(button('Resume')).toBeNull();
  });

  it('reads as queued, not running, after a queued follow-up is sent', async () => {
    sessionRow.current = row();
    queued.current = [queuedMessage('queued-1', 'also update the changelog')];
    await mountPane();
    expect(sendQueuedButton()).not.toBeNull();
    expect(button('Retry integration')).not.toBeNull();

    sendQueuedButton()!.click();
    await settle();

    expect(sendQueuedSessionMessageMock).toHaveBeenCalledWith('queued-1');
    // The backend kept the message for the landing and queued the session.
    // No turn started, so no thinking row appears. The message stays on the
    // list, to be removed but not sent: a queued session's follow-up has no
    // Send, and this one goes with the landing.
    expect(sendQueuedButton()).toBeNull();
    expect(removeQueuedButton()).not.toBeNull();
    expect(document.querySelector('.thinking')).toBeNull();
    // Queued, so the ended-session notice and its action are gone.
    expect(button('Retry integration')).toBeNull();
    expect(document.body.textContent).toContain('also update the changelog');
  });

  it('still starts a turn when a serial session’s queued follow-up is sent', async () => {
    sessionRow.current = row({
      status: 'cancelled',
      completionReason: 'interrupted',
      errorMessage: null,
      independentPhase: null,
    });
    queued.current = [queuedMessage('queued-1', 'carry on')];
    // The backend has written `running` on the row by the time the send
    // returns, and the pane reads the session back at once where the
    // fallback poll is what feeds it, as it is here.
    sendQueuedSessionMessageMock.mockImplementationOnce(async () => {
      sessionRow.current = row({
        status: 'running',
        completionReason: null,
        errorMessage: null,
        independentPhase: null,
      });
    });
    await mountPane();
    pollSessionMock.mockClear();

    sendQueuedButton()!.click();
    await settle();

    expect(sendQueuedSessionMessageMock).toHaveBeenCalledWith('queued-1');
    // A turn started: the pane is live, so the queue offers no Send, and it
    // read the session back, which a session put on the queue to land does
    // not.
    expect(pollSessionMock).toHaveBeenCalled();
    expect(sendQueuedButton()).toBeNull();
    expect(document.body.textContent).toContain('carry on');
  });

  describe('while it is queued', () => {
    /** On the branch's queue to land: it has run its implementation turn. */
    function queuedToLand(): Session {
      return row({
        status: 'queued',
        errorMessage: null,
        completionReason: null,
        independentPhase: 'awaiting_integration',
      });
    }

    it('takes a reply while it waits to land, and keeps it for the landing', async () => {
      sessionRow.current = queuedToLand();
      // The backend queues the message to go with the landing.
      resumeSessionMock.mockImplementationOnce(async () => {
        queued.current = [queuedMessage('queued-1', 'also update the changelog')];
        return { outcome: 'queuedForIntegration' as const, message: null };
      });
      await mountPane();

      expect(composer().dataset.sessionBlock).toBe('');

      typeInComposer('also update the changelog');
      await send();

      expect(resumeSessionMock).toHaveBeenCalledTimes(1);
      expect(resumeSessionMock.mock.calls[0].slice(0, 2)).toEqual([
        SESSION_ID,
        'also update the changelog',
      ]);
      // Still queued: no turn started, and the reply is listed for the
      // landing with nothing to send it to before then.
      expect(document.querySelector('.thinking')).toBeNull();
      expect(document.querySelector('.queue-item-text')?.textContent?.trim()).toBe(
        'also update the changelog'
      );
      expect(sendQueuedButton()).toBeNull();
      expect(removeQueuedButton()).not.toBeNull();
      expect(composer().dataset.sessionBlock).toBe('');
    });

    it('offers no Send on a follow-up it already holds for the landing', async () => {
      sessionRow.current = queuedToLand();
      queued.current = [queuedMessage('queued-1', 'also update the changelog')];
      await mountPane();

      expect(document.body.textContent).toContain('also update the changelog');
      expect(sendQueuedButton()).toBeNull();
      expect(removeQueuedButton()).not.toBeNull();
    });

    it('takes no reply while it waits for a parallel slot, and says what it waits for', async () => {
      sessionRow.current = row({
        status: 'queued',
        errorMessage: null,
        completionReason: null,
        independentPhase: 'implementing',
      });
      await mountPane();

      // As its timeline row reads.
      expect(centerState()).toBe('Queued — waiting for a parallel slot');
      expect(composer().dataset.sessionBlock).toBe('queued');

      typeInComposer('Start now please');
      await send();

      expect(resumeSessionMock).not.toHaveBeenCalled();
    });
  });
});
