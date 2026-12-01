import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Session, SessionMessage } from '../../types';

/**
 * The chat pane on a `queued` session: one waiting on the branch queue, which
 * a click on its timeline row now opens. Nothing has run, so the transcript
 * is empty and says why; and the composer takes no reply, because a reply to
 * a session that is not running resumes it, which would start it ahead of the
 * queue.
 */

const { sessionRow, transcript, eventListeners, resumeSessionMock, queueSessionMessageMock } =
  vi.hoisted(() => {
    const sessionRow = { current: null as Session | null };
    const transcript = { current: [] as SessionMessage[] };
    return {
      sessionRow,
      transcript,
      eventListeners: new Map<string, Set<(payload: unknown) => void>>(),
      resumeSessionMock: vi.fn(async () => ({ outcome: 'started' })),
      queueSessionMessageMock: vi.fn(async () => {}),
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
  listQueuedSessionMessages: async () => [],
  resumeSession: resumeSessionMock,
  queueSessionMessage: queueSessionMessageMock,
  pollSession: async () => ({
    session: sessionRow.current,
    queuedMessages: [],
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

const SESSION_ID = 'queued-session';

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

let pane: ReturnType<typeof mount> | null = null;

async function mountPane() {
  const props = reactiveProps({ active: true, sessionId: SESSION_ID, hashtagItems: [] });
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

describe('SessionChatPane with a queued session', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
    transcript.current = [];
    eventListeners.clear();
    resumeSessionMock.mockClear();
    queueSessionMessageMock.mockClear();
    vi.spyOn(console, 'error').mockImplementation(() => {});
  });

  afterEach(() => {
    if (pane) unmount(pane);
    pane = null;
    vi.restoreAllMocks();
  });

  it('says the session is queued where the empty transcript would say "No messages"', async () => {
    sessionRow.current = row();
    await mountPane();

    expect(centerState()).toBe('Queued — starts when the branch is free');
    expect(document.body.textContent).not.toContain('No messages');
    expect(document.body.textContent).not.toContain('Waiting for response');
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
