import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Session, SessionMessage } from '../../types';

/**
 * The chat pane's notice for a session paused on a provider limit or a
 * network failure: its Resume button reads "Resume now" only when the
 * session will resume by itself (`Session.willAutoResume`, the backend's
 * answer), and the words beside it agree with the button.
 */

const { sessionRow, transcript, eventListeners, pollSessionMock } = vi.hoisted(() => {
  const sessionRow = { current: null as Session | null };
  const transcript = { current: [] as SessionMessage[] };
  return {
    sessionRow,
    transcript,
    eventListeners: new Map<string, Set<(payload: unknown) => void>>(),
    pollSessionMock: vi.fn(async (_id: string, _request: unknown) => ({
      session: sessionRow.current,
      queuedMessages: [],
      messages: transcript.current,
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
  pollSession: pollSessionMock,
}));

// The session stream as it is while it is being established: it feeds the
// pane nothing, so the row the pane shows is the one it loaded, changed only
// by the status events these tests send.
vi.mock('../../stores/sessionStream.svelte', () => ({
  sessionStream: {
    availability: 'connecting',
    onAvailability: () => () => {},
  },
}));

import SessionChatPane from './SessionChatPane.svelte';
import { reactiveProps } from './testStubs/reactiveProps.svelte';

const SESSION_ID = 'paused-session';

function row(overrides: Partial<Session> = {}): Session {
  return {
    id: SESSION_ID,
    status: 'paused',
    provider: 'claude',
    workingDir: null,
    errorMessage: null,
    completionReason: 'rate_limited',
    rateLimitKind: 'network',
    ...overrides,
  } as unknown as Session;
}

/** The scheduler's bookkeeping for a network pause waiting behind the gate. */
const WAITING = {
  staged: {
    rateLimitAutoRecovery: {
      attempt: 0,
      maxAttempts: 8,
      nextRetryAt: Date.UTC(2026, 10, 25, 22, 1),
      reason: 'network_wait',
    },
  },
};
/** The bookkeeping of a pause marked manual-only: its turn stopped mid tool call. */
const MANUAL_ONLY = {
  staged: {
    rateLimitAutoRecovery: {
      attempt: 0,
      maxAttempts: 8,
      nextRetryAt: null,
      unsafeToAutoResume: true,
      reason: 'pending_tool_call',
    },
  },
};

function emit(event: string, payload: unknown) {
  for (const listener of eventListeners.get(event) ?? []) listener(payload);
  flushSync();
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

function button(label: string): HTMLButtonElement | null {
  return (
    [...document.querySelectorAll<HTMLButtonElement>('button')].find(
      (b) => b.textContent?.trim() === label
    ) ?? null
  );
}

describe('SessionChatPane with a paused session', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
    transcript.current = [];
    eventListeners.clear();
    pollSessionMock.mockClear();
    vi.spyOn(console, 'error').mockImplementation(() => {});
  });

  afterEach(() => {
    if (pane) unmount(pane);
    pane = null;
    vi.restoreAllMocks();
  });

  it('offers "Resume now" for a pause that will resume by itself', async () => {
    sessionRow.current = row({ willAutoResume: true, providerMetadata: WAITING });
    await mountPane();

    expect(document.body.textContent).toContain(
      'Paused: network unavailable. Resumes when the connection returns.'
    );
    expect(button('Resume now')).not.toBeNull();
    expect(button('Resume')).toBeNull();
  });

  it('offers plain "Resume" for a pause left for a manual resume', async () => {
    sessionRow.current = row({ willAutoResume: false, providerMetadata: MANUAL_ONLY });
    await mountPane();

    expect(document.body.textContent).toContain(
      'Paused: network unavailable. Resume manually when ready.'
    );
    expect(button('Resume')).not.toBeNull();
    expect(button('Resume now')).toBeNull();
  });

  it('goes by the backend’s answer, not by what the bookkeeping looks like', async () => {
    // Bookkeeping that reads as waiting for the network, on a session the
    // backend says will not resume.
    sessionRow.current = row({ willAutoResume: false, providerMetadata: WAITING });
    await mountPane();

    expect(document.body.textContent).toContain(
      'Paused: network unavailable. Resume manually when ready.'
    );
    expect(button('Resume')).not.toBeNull();
    expect(button('Resume now')).toBeNull();
  });

  it('promises nothing for an API-limit pause the scheduler gave up on', async () => {
    sessionRow.current = row({
      rateLimitKind: 'five_hour',
      willAutoResume: false,
      providerMetadata: {
        staged: {
          rateLimitAutoRecovery: {
            attempt: 9,
            maxAttempts: 8,
            nextRetryAt: null,
            gaveUpAt: Date.UTC(2026, 10, 25, 22, 1),
            reason: 'retry_cap_exceeded',
          },
        },
      },
    });
    await mountPane();

    expect(document.body.textContent).toContain('Auto-retry gave up after 9 attempts.');
    expect(button('Resume')).not.toBeNull();
    expect(button('Resume now')).toBeNull();
  });

  it('keeps the promise through a status event that repeats the row’s status', async () => {
    sessionRow.current = row({ willAutoResume: true, providerMetadata: WAITING });
    await mountPane();

    emit('session-status-changed', {
      sessionId: SESSION_ID,
      status: 'paused',
      completionReason: 'rate_limited',
    });
    await settle();

    expect(button('Resume now')).not.toBeNull();
  });

  it('keeps the promise for an independent commit session paused while implementing', async () => {
    sessionRow.current = row({
      willAutoResume: true,
      providerMetadata: WAITING,
      independentPhase: 'implementing',
    });
    await mountPane();

    expect(document.body.textContent).toContain(
      'Paused: network unavailable. Resumes when the connection returns.'
    );
    expect(button('Resume now')).not.toBeNull();
    expect(button('Retry integration')).toBeNull();
  });

  it('offers "Retry integration" for one paused while landing, promised or not', async () => {
    // It is not resumed where it stopped: the button puts it back on its
    // branch's queue to land, which is also what the scheduler does for it.
    sessionRow.current = row({
      willAutoResume: true,
      providerMetadata: WAITING,
      independentPhase: 'awaiting_integration',
    });
    await mountPane();

    expect(button('Retry integration')).not.toBeNull();
    expect(button('Resume now')).toBeNull();
    expect(button('Resume')).toBeNull();
  });

  it('offers "Retry integration" for one paused while landing and left to the user', async () => {
    sessionRow.current = row({
      willAutoResume: false,
      providerMetadata: MANUAL_ONLY,
      independentPhase: 'awaiting_integration',
    });
    await mountPane();

    expect(button('Retry integration')).not.toBeNull();
    expect(button('Resume now')).toBeNull();
    expect(button('Resume')).toBeNull();
  });

  it('drops the promise when a status event ends the pause before the row arrives', async () => {
    sessionRow.current = row({ willAutoResume: true, providerMetadata: WAITING });
    await mountPane();
    expect(button('Resume now')).not.toBeNull();

    // A Stop: the event names the new status, and the row that says the
    // session will no longer resume has not been read yet.
    emit('session-status-changed', {
      sessionId: SESSION_ID,
      status: 'cancelled',
      completionReason: 'interrupted',
    });
    await settle();

    expect(button('Resume')).not.toBeNull();
    expect(button('Resume now')).toBeNull();
  });
});
