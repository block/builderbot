import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ChildSessionInfo, Session, SessionMessage, SessionWakeup } from '../../types';

/**
 * The chat pane of a project session that waits on repo sessions: the notice
 * that says so with its Stop waiting action, and the transcript of the turn
 * Staged starts when the wait is over, whose opening message is one
 * `<wake-up>` block that nobody typed.
 */

const SESSION_ID = 'waiting-session';

const { state, commandMocks } = vi.hoisted(() => ({
  state: { transcript: [] as SessionMessage[], status: 'completed' },
  commandMocks: {
    getSessionWakeups: vi.fn<(sessionIds: string[]) => Promise<Record<string, SessionWakeup>>>(),
    cancelSessionWakeup: vi.fn<(sessionId: string) => Promise<boolean>>(),
    listChildSessions: vi.fn<(sessionId: string) => Promise<ChildSessionInfo[]>>(),
  },
}));

vi.mock('./ChatComposer.svelte', async () => {
  const { default: PromptInputStub } = await import('./testStubs/PromptInputStub.svelte');
  return { default: PromptInputStub, composerControlClass: '' };
});
vi.mock('../agents/AcpFixedConfigPicker.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock('./PlanCard.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock('./PipelineSteps.svelte', () => import('./testStubs/EmptyStub.svelte'));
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
vi.mock('../../commands', async (importOriginal) => {
  const session = (id: string) =>
    ({ id, status: state.status, provider: null, workingDir: null }) as unknown as Session;
  return {
    ...(await importOriginal<typeof import('../../commands')>()),
    getSession: async (id: string) => session(id),
    getLatestSessionMessages: async () => ({ data: state.transcript }),
    getSessionAcpMetadataMessages: async () => [],
    getSessionAcpMetadataMessagesSince: async () => [],
    listQueuedSessionMessages: async () => [],
    pollSession: async (id: string, request: { sinceId: number }) => ({
      session: session(id),
      queuedMessages: [],
      messages: state.transcript.filter((m) => m.id >= request.sinceId),
      acpMetadataMessages: [],
    }),
    ...commandMocks,
  };
});

import SessionChatPane from './SessionChatPane.svelte';
import { sessionWakeupsStore } from '../../stores/sessionWakeups.svelte';
import { reactiveProps } from './testStubs/reactiveProps.svelte';

const NO_WAKEUP: SessionWakeup = {
  armed: false,
  mode: null,
  targetSessionIds: [],
  checkInAt: null,
  armedAt: null,
};
const ARMED: SessionWakeup = {
  armed: true,
  mode: 'all',
  targetSessionIds: ['child-1', 'child-2'],
  checkInAt: null,
  armedAt: 1,
};

/** Shaped as `session_wakeups/message.rs` builds it: one block, nothing outside it. */
const WAKE_UP_MESSAGE = [
  '<wake-up>',
  'Staged started this turn because every repo session you asked to be woken for has ended. Nobody typed this message.',
  '',
  'The repo sessions, as they are now:',
  '- `rs_1` (commit in block/builderbot): completed, result: #commit:0a1b2c3',
  '</wake-up>',
].join('\n');

function row(id: number, role: SessionMessage['role'], content: string) {
  return { id, sessionId: SESSION_ID, role, content, createdAt: id } as SessionMessage;
}

async function settle() {
  for (let i = 0; i < 8; i++) {
    await tick();
  }
  flushSync();
}

const notice = () => document.querySelector<HTMLElement>('[data-testid="session-wakeup-notice"]');
const noticeMessage = () =>
  document.querySelector('[data-testid="session-wakeup-message"]')?.textContent?.trim();
const cardLabels = () =>
  [...document.querySelectorAll('.context-card .context-label')].map((el) =>
    el.textContent?.trim()
  );
const bubbles = () =>
  [...document.querySelectorAll('.human-message')].map((el) => el.textContent?.trim());

function stopButton(): HTMLButtonElement {
  const found = [...document.querySelectorAll<HTMLButtonElement>('button')].find(
    (b) => b.textContent?.trim() === 'Stop waiting'
  );
  if (!found) throw new Error('no Stop waiting button');
  return found;
}

/** Every session asked about has the wake-up armed. */
async function armedForAll(sessionIds: string[]): Promise<Record<string, SessionWakeup>> {
  return Object.fromEntries(sessionIds.map((id) => [id, ARMED]));
}

describe('SessionChatPane for a session waiting on repo sessions', () => {
  let pane: ReturnType<typeof mount> | null = null;

  async function mountPane() {
    const props = reactiveProps({ active: true, sessionId: SESSION_ID, hashtagItems: [] });
    const target = document.createElement('div');
    document.body.appendChild(target);
    pane = mount(SessionChatPane, { target, props });
    await settle();
    return props;
  }

  beforeEach(() => {
    document.body.innerHTML = '';
    vi.spyOn(console, 'error').mockImplementation(() => {});
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => {
      cb(0);
      return 0;
    });
    Element.prototype.animate = () =>
      ({ onfinish: null, cancel() {}, playState: 'finished' }) as unknown as Animation;
    sessionWakeupsStore.reset();
    state.status = 'completed';
    state.transcript = [
      row(1, 'user', 'Start the two migrations'),
      row(2, 'assistant', 'Both are running.'),
    ];
    for (const mock of Object.values(commandMocks)) mock.mockReset();
    commandMocks.getSessionWakeups.mockImplementation(async () => ({}));
    commandMocks.cancelSessionWakeup.mockImplementation(async () => true);
    commandMocks.listChildSessions.mockImplementation(async () => []);
  });

  afterEach(() => {
    if (pane) unmount(pane);
    pane = null;
    delete (Element.prototype as Partial<Element>).animate;
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('shows no notice for a finished session that asked for no wake-up', async () => {
    await mountPane();
    // Asked on open: a wake-up armed before the pane listened is not announced again.
    expect(commandMocks.getSessionWakeups.mock.calls).toEqual([[[SESSION_ID]]]);
    expect(notice()).toBeNull();
  });

  it('says what a waiting session waits on, having asked for its wake-up on open', async () => {
    commandMocks.getSessionWakeups.mockImplementation(armedForAll);
    await mountPane();
    expect(noticeMessage()).toBe('Waiting on 2 repo sessions');
  });

  it('shows the notice when the wake-up is announced while the pane is open, and drops it when it is delivered', async () => {
    await mountPane();
    expect(notice()).toBeNull();

    sessionWakeupsStore.applyEvent({ sessionId: SESSION_ID, projectId: 'p1', ...ARMED });
    await settle();
    expect(notice()).not.toBeNull();

    sessionWakeupsStore.applyEvent({ sessionId: SESSION_ID, projectId: 'p1', ...NO_WAKEUP });
    await settle();
    expect(notice()).toBeNull();
  });

  it('does not call a session waiting while its turn is still running', async () => {
    // The wake-up is armed mid-turn; the wait starts when the turn ends.
    state.status = 'running';
    commandMocks.getSessionWakeups.mockImplementation(armedForAll);
    await mountPane();
    expect(notice()).toBeNull();
  });

  it('removes the wake-up and nothing else on Stop waiting', async () => {
    commandMocks.getSessionWakeups.mockImplementation(armedForAll);
    await mountPane();

    stopButton().click();
    await settle();

    expect(commandMocks.cancelSessionWakeup.mock.calls).toEqual([[SESSION_ID]]);
    // Gone with the click, ahead of the event that announces the removal.
    expect(notice()).toBeNull();
    expect(sessionWakeupsStore.get(SESSION_ID)).toBeNull();
  });

  it('keeps the notice and says why when Stop waiting fails', async () => {
    commandMocks.getSessionWakeups.mockImplementation(armedForAll);
    commandMocks.cancelSessionWakeup.mockImplementation(async () => {
      throw new Error('backend unavailable');
    });
    await mountPane();

    stopButton().click();
    await settle();

    expect(notice()).not.toBeNull();
    expect(stopButton().disabled).toBe(false);
    expect(document.body.textContent).toContain('Failed to stop waiting: backend unavailable');
  });

  // The pane is reused across sessions. A Stop waiting still in flight for
  // the session it showed before must not disable the next session's button.
  it('keeps Stop waiting available for another session while one is being stopped', async () => {
    const OTHER_ID = 'other-waiting-session';
    commandMocks.getSessionWakeups.mockImplementation(armedForAll);
    let finishStop!: (removed: boolean) => void;
    commandMocks.cancelSessionWakeup.mockImplementationOnce(
      () => new Promise<boolean>((resolve) => (finishStop = resolve))
    );
    const props = await mountPane();

    stopButton().click();
    await settle();
    expect(stopButton().disabled).toBe(true);

    props.sessionId = OTHER_ID;
    await settle();
    expect(notice()).not.toBeNull();
    expect(stopButton().disabled).toBe(false);

    // And it works there, while the first request is still out.
    stopButton().click();
    await settle();
    expect(commandMocks.cancelSessionWakeup.mock.calls).toEqual([[SESSION_ID], [OTHER_ID]]);
    expect(notice()).toBeNull();
    expect(sessionWakeupsStore.get(SESSION_ID)).toEqual(ARMED);

    // Back on the first session, its stop is still in flight, then lands.
    props.sessionId = SESSION_ID;
    await settle();
    expect(stopButton().disabled).toBe(true);
    finishStop(true);
    await settle();
    expect(notice()).toBeNull();
  });

  // The in-flight flag is the session's, and so is the error. It used to be
  // written to the pane whichever session it showed by then.
  it('does not report a failed Stop waiting on the session the pane moved on to', async () => {
    const OTHER_ID = 'other-waiting-session';
    commandMocks.getSessionWakeups.mockImplementation(armedForAll);
    let failStop!: (error: Error) => void;
    commandMocks.cancelSessionWakeup.mockImplementationOnce(
      () => new Promise<boolean>((_resolve, reject) => (failStop = reject))
    );
    const props = await mountPane();

    stopButton().click();
    await settle();
    props.sessionId = OTHER_ID;
    await settle();

    failStop(new Error('backend unavailable'));
    await settle();
    expect(document.body.textContent).not.toContain('Failed to stop waiting');
    expect(console.error).toHaveBeenCalledWith(
      `Failed to stop waiting for session ${SESSION_ID}:`,
      expect.any(Error)
    );
    // The other session is as it was: still waiting, its button usable.
    expect(notice()).not.toBeNull();
    expect(stopButton().disabled).toBe(false);

    // The session it failed for still waits and can be asked again.
    props.sessionId = SESSION_ID;
    await settle();
    expect(sessionWakeupsStore.get(SESSION_ID)).toEqual(ARMED);
    expect(notice()).not.toBeNull();
    expect(stopButton().disabled).toBe(false);
    expect(document.body.textContent).not.toContain('Failed to stop waiting');
  });

  it('renders the wake-up message as a card with no user bubble under it', async () => {
    state.transcript = [
      ...state.transcript,
      row(3, 'user', WAKE_UP_MESSAGE),
      row(4, 'assistant', 'Both migrations have landed.'),
    ];
    await mountPane();

    expect(cardLabels()).toEqual(['Woken by Staged']);
    // The one bubble is the message the user typed; the wake-up adds none.
    expect(bubbles()).toEqual(['Start the two migrations']);
    // Collapsed like any other context card, so its body is not on screen.
    expect(document.querySelector('.context-card-content')).toBeNull();

    document.querySelector<HTMLElement>('.context-card-header')!.click();
    flushSync();
    expect(document.querySelector('.context-card-content')?.textContent).toContain(
      'Nobody typed this message.'
    );
  });
});
