import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { QueuedSessionMessage, Session, SessionMessage } from '../../types';

/**
 * The chat pane on a `queued` session: one waiting on the branch queue, which
 * a click on its timeline row now opens. Usually nothing has run, so the
 * transcript is empty and reads as the timeline row does ("Queued", or the
 * transfer label while the project is being transferred). A session an app
 * quit interrupted is re-queued with its conversation, which the pane shows.
 * Either way the composer takes no reply, because a reply to a session that
 * is not running resumes it, which would start it ahead of the queue. The
 * same goes for every other control in the pane that resumes a session: the
 * Send on a follow-up the re-queued session still holds, the Resume buttons,
 * and the note dialog's "New note" / "New commit".
 */

const {
  sessionRow,
  transcript,
  queuedReplies,
  eventListeners,
  resumeSessionMock,
  queueSessionMessageMock,
  sendQueuedSessionMessageMock,
  deleteQueuedSessionMessageMock,
} = vi.hoisted(() => {
  const sessionRow = { current: null as Session | null };
  const transcript = { current: [] as SessionMessage[] };
  const queuedReplies = { current: [] as QueuedSessionMessage[] };
  return {
    sessionRow,
    transcript,
    queuedReplies,
    eventListeners: new Map<string, Set<(payload: unknown) => void>>(),
    resumeSessionMock: vi.fn(async () => ({ outcome: 'started' })),
    queueSessionMessageMock: vi.fn(async () => {}),
    sendQueuedSessionMessageMock: vi.fn(async () => {}),
    // Removes the follow-up from what the pane's next read of the queue gets.
    deleteQueuedSessionMessageMock: vi.fn(async (id: string) => {
      queuedReplies.current = queuedReplies.current.filter((reply) => reply.id !== id);
    }),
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
  listenToEvent: (event: string, callback: (payload: unknown) => void) => {
    let listeners = eventListeners.get(event);
    if (!listeners) eventListeners.set(event, (listeners = new Set()));
    listeners.add(callback);
    return () => listeners.delete(callback);
  },
}));
vi.mock('../../commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../commands')>()),
  getSession: async () => sessionRow.current,
  getLatestSessionMessages: async () => ({ data: transcript.current }),
  getFreshSessionMessages: async () => [],
  getSessionAcpMetadataMessages: async () => [],
  getSessionAcpMetadataMessagesSince: async () => [],
  listQueuedSessionMessages: async () => queuedReplies.current,
  resumeSession: resumeSessionMock,
  queueSessionMessage: queueSessionMessageMock,
  sendQueuedSessionMessage: sendQueuedSessionMessageMock,
  deleteQueuedSessionMessage: deleteQueuedSessionMessageMock,
  pollSession: async () => ({
    session: sessionRow.current,
    queuedMessages: queuedReplies.current,
    messages: transcript.current,
    acpMetadataMessages: [],
  }),
}));
// The session stream while it is being established: it feeds the pane
// nothing, and the pane's fallback poll has not started, so the row the pane
// holds is the one its load fetched.
vi.mock('../../stores/sessionStream.svelte', () => ({
  sessionStream: {
    availability: 'connecting',
    onAvailability: () => () => {},
  },
}));

import SessionChatPane from './SessionChatPane.svelte';
import { reactiveProps } from './testStubs/reactiveProps.svelte';
import { projectsDataStore } from '../../stores/projectsData.svelte';
import { QUEUED_FOR_TRANSFER_LABEL } from '../projects/projectTransfer';

const SESSION_ID = 'queued-session';
const PROJECT_ID = 'project-1';

function row(overrides: Partial<Session> = {}): Session {
  return {
    id: SESSION_ID,
    status: 'queued',
    provider: null,
    workingDir: null,
    errorMessage: null,
    completionReason: null,
    ...overrides,
  } as unknown as Session;
}

function message(id: number, role: 'user' | 'assistant', content: string): SessionMessage {
  return { id, sessionId: SESSION_ID, role, content, createdAt: id * 1_000 } as SessionMessage;
}

/** A follow-up queued on the session while it ran, still waiting to be sent. */
function queuedReply(id: string, content: string): QueuedSessionMessage {
  return {
    id,
    sessionId: SESSION_ID,
    branchId: null,
    content,
    imageIds: [],
    status: 'queued',
    lastError: null,
    createdAt: 5_000,
    updatedAt: 5_000,
    claimedAt: null,
    ownerPid: null,
    sentMessageId: null,
  };
}

let pane: ReturnType<typeof mount> | null = null;

async function mountPane(
  projectId: string | null = null,
  extra: { onStartNewSession?: () => Promise<boolean> } = {}
) {
  const props = reactiveProps({
    active: true,
    sessionId: SESSION_ID,
    projectId,
    hashtagItems: [],
    ...extra,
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

/** The queued-reply list's rows, as the text of each follow-up. */
const queuedReplyTexts = () =>
  [...document.querySelectorAll('.queue-item-text')].map((el) => el.textContent?.trim());

const sendQueuedButton = () =>
  document.querySelector<HTMLButtonElement>('button[aria-label="Send queued message"]');

const removeQueuedButton = () =>
  document.querySelector<HTMLButtonElement>('button[aria-label="Remove from queue"]');

/** The end notice's Resume ("Resume now" on a rate-limited session), if shown. */
const resumeButton = () =>
  [...document.querySelectorAll<HTMLButtonElement>('button')].find((button) =>
    /^Resume( now)?$/.test(button.textContent?.trim() ?? '')
  ) ?? null;

describe('SessionChatPane with a queued session', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
    transcript.current = [];
    queuedReplies.current = [];
    eventListeners.clear();
    resumeSessionMock.mockClear();
    queueSessionMessageMock.mockClear();
    sendQueuedSessionMessageMock.mockClear();
    deleteQueuedSessionMessageMock.mockClear();
    vi.spyOn(console, 'error').mockImplementation(() => {});
    // jsdom has no Web Animations; a session that starts running slides its
    // activity row in. The animation never finishes, which no test waits on.
    Element.prototype.animate = (() => ({
      cancel: () => {},
      onfinish: null,
    })) as unknown as Element['animate'];
  });

  afterEach(() => {
    if (pane) unmount(pane);
    pane = null;
    delete (Element.prototype as Partial<Element>).animate;
    vi.restoreAllMocks();
  });

  it('says the session is queued where the empty transcript would say "No messages"', async () => {
    sessionRow.current = row();
    await mountPane();

    // The timeline row's label, with no reason: the pane is not told why the
    // session is held.
    expect(centerState()).toBe('Queued');
    expect(document.body.textContent).not.toContain('No messages');
    expect(document.body.textContent).not.toContain('Waiting for response');
  });

  it('gives the transfer as the reason only while the project is being transferred', async () => {
    vi.spyOn(projectsDataStore, 'isProjectTransferring').mockImplementation(
      (projectId) => projectId === PROJECT_ID
    );
    sessionRow.current = row();
    await mountPane(PROJECT_ID);

    expect(centerState()).toBe(QUEUED_FOR_TRANSFER_LABEL);
    expect(composer().dataset.sessionBlock).toBe('queued');
  });

  it('shows the transcript of a re-queued session, with the composer still blocked', async () => {
    // An app quit interrupted the session mid-turn; the backend put it back
    // on the branch queue with the conversation it had.
    transcript.current = [
      message(1, 'user', 'Fix the flaky login test'),
      message(2, 'assistant', 'Looking at the retry loop first.'),
    ];
    sessionRow.current = row();
    await mountPane();

    expect(centerState()).toBeNull();
    expect(document.body.textContent).toContain('Fix the flaky login test');
    expect(document.body.textContent).toContain('Looking at the retry loop first.');
    expect(composer().dataset.sessionBlock).toBe('queued');

    typeInComposer('Carry on');
    await send();

    expect(resumeSessionMock).not.toHaveBeenCalled();
    expect(queueSessionMessageMock).not.toHaveBeenCalled();
  });

  it('blocks the composer, so a reply cannot start the session ahead of the queue', async () => {
    sessionRow.current = row();
    await mountPane();

    expect(composer().dataset.sessionBlock).toBe('queued');

    typeInComposer('Start now please');
    await send();

    expect(resumeSessionMock).not.toHaveBeenCalled();
    expect(queueSessionMessageMock).not.toHaveBeenCalled();
    // The draft stays in the box for when the session has started.
    expect(composer().dataset.value).toBe('Start now please');
  });

  describe('holding a follow-up queued before an app quit re-queued it', () => {
    // The follow-up was queued while the session ran. The quit interrupted
    // the turn, and on relaunch the branch was busy, so the session went back
    // on the branch queue with its follow-up still waiting.
    beforeEach(() => {
      transcript.current = [
        message(1, 'user', 'Fix the flaky login test'),
        message(2, 'assistant', 'Looking at the retry loop first.'),
      ];
      queuedReplies.current = [queuedReply('reply-1', 'Then run the whole suite')];
    });

    it('lists the follow-up with no Send, so it cannot start the session ahead of the queue', async () => {
      sessionRow.current = row();
      await mountPane();

      expect(queuedReplyTexts()).toEqual(['Then run the whole suite']);
      expect(sendQueuedButton()).toBeNull();
      expect(sendQueuedSessionMessageMock).not.toHaveBeenCalled();
      expect(resumeSessionMock).not.toHaveBeenCalled();
    });

    it('still removes the follow-up', async () => {
      sessionRow.current = row();
      await mountPane();

      const remove = removeQueuedButton();
      expect(remove).not.toBeNull();
      expect(remove!.disabled).toBe(false);
      remove!.click();
      await settle();

      expect(deleteQueuedSessionMessageMock).toHaveBeenCalledTimes(1);
      expect(deleteQueuedSessionMessageMock).toHaveBeenCalledWith('reply-1');
      expect(queuedReplyTexts()).toEqual([]);
      expect(sendQueuedSessionMessageMock).not.toHaveBeenCalled();
    });

    it('offers the Send once the session is no longer queued', async () => {
      // The same follow-up on a session that ran and stopped: the Send the
      // queued session withholds is there, and sends that follow-up.
      sessionRow.current = row({ status: 'cancelled' } as Partial<Session>);
      await mountPane();

      const sendQueued = sendQueuedButton();
      expect(sendQueued).not.toBeNull();
      sendQueued!.click();
      await settle();

      expect(sendQueuedSessionMessageMock).toHaveBeenCalledTimes(1);
      expect(sendQueuedSessionMessageMock).toHaveBeenCalledWith('reply-1');
    });
  });

  it.each(['app_quit', 'rate_limited', 'detached'])(
    'offers no Resume on a queued session, even one still carrying the %s reason',
    async (completionReason) => {
      // The backend clears the reason when it re-queues a session; a row that
      // kept one must still not be resumable from the pane.
      transcript.current = [message(1, 'user', 'Fix the flaky login test')];
      sessionRow.current = row({ completionReason } as Partial<Session>);
      await mountPane();

      expect(resumeButton()).toBeNull();
    }
  );

  it('offers Resume once the same session has stopped', async () => {
    transcript.current = [message(1, 'user', 'Fix the flaky login test')];
    sessionRow.current = row({
      status: 'cancelled',
      completionReason: 'app_quit',
    } as Partial<Session>);
    await mountPane();

    expect(resumeButton()).not.toBeNull();
  });

  it.each(['note', 'commit'] as const)(
    'starts no new %s from the draft while the session is queued',
    async (kind) => {
      // The note dialog's "New note" / "New commit": the real composer shows
      // them disabled with the rest of the submit control; the pane's own
      // guard is what a click here reaches.
      const onStartNewSession = vi.fn(async () => true);
      sessionRow.current = row();
      await mountPane(null, { onStartNewSession });

      typeInComposer('Write this up');
      document.querySelector<HTMLElement>(`[data-testid="composer-new-${kind}"]`)!.click();
      await settle();

      expect(onStartNewSession).not.toHaveBeenCalled();
      expect(composer().dataset.value).toBe('Write this up');
    }
  );

  it.each(['completed', 'error', 'cancelled', 'paused'])(
    'leaves an empty %s session on "No messages" with the composer open',
    async (status) => {
      sessionRow.current = row({ status } as Partial<Session>);
      await mountPane();

      expect(centerState()).toBe('No messages');
      expect(composer().dataset.sessionBlock).toBe('');
    }
  );

  it('waits for the response, composer open, once the session is running', async () => {
    sessionRow.current = row({ status: 'running' } as Partial<Session>);
    await mountPane();

    expect(centerState()).toBe('Waiting for response…');
    expect(composer().dataset.sessionBlock).toBe('');
  });
});
