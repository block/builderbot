import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ChildSessionInfo, SessionWakeup } from '../../types';

const { listChildSessions, eventHandlers } = vi.hoisted(() => ({
  listChildSessions: vi.fn(async (_sessionId: string): Promise<ChildSessionInfo[]> => []),
  /** The notice's transport listeners, keyed by event name. */
  eventHandlers: new Map<string, (payload: unknown) => unknown>(),
}));

vi.mock('../../commands', () => ({ listChildSessions }));
vi.mock('../../transport', () => ({
  listenToEvent: (event: string, handler: (payload: unknown) => unknown) => {
    eventHandlers.set(event, handler);
    return () => eventHandlers.delete(event);
  },
}));

import SessionWakeupNotice from './SessionWakeupNotice.svelte';
import { STOP_WAITING_TITLE } from './sessionWakeup';
import { reactiveProps } from './testStubs/reactiveProps.svelte';

function wakeup(overrides: Partial<SessionWakeup> = {}): SessionWakeup {
  return {
    armed: true,
    mode: 'all',
    targetSessionIds: ['child-1', 'child-2', 'child-3'],
    checkInAt: null,
    armedAt: 1,
    ...overrides,
  };
}

function child(
  sessionId: string,
  status: ChildSessionInfo['status'] = 'running'
): ChildSessionInfo {
  return { sessionId, sessionType: 'commit', status, title: sessionId, branchId: 'branch-1' };
}

let notice: ReturnType<typeof mount> | null = null;

function render(initial: { wakeup: SessionWakeup; stopping?: boolean }) {
  const onStopWaiting = vi.fn();
  const props = reactiveProps({
    sessionId: 'session-1',
    stopping: false,
    ...initial,
    onStopWaiting,
  });
  const target = document.createElement('div');
  document.body.appendChild(target);
  notice = mount(SessionWakeupNotice, { target, props });
  flushSync();
  return { props, onStopWaiting };
}

/** Let the child count's request and the effects it sets off run. */
async function settle() {
  for (let i = 0; i < 6; i++) await tick();
  flushSync();
}

const message = () =>
  document.querySelector('[data-testid="session-wakeup-message"]')?.textContent?.trim();
/** Everything the notice shows, button included, with whitespace collapsed. */
const noticeText = () =>
  document
    .querySelector('[data-testid="session-wakeup-notice"]')
    ?.textContent?.replace(/\s+/g, ' ')
    .trim();

/** Words for how Staged ends a wait, which the notice does not show. */
const INTERNALS = /\bturns?\b|check[- ]?in|\bStaged\b/i;

function stopButton(): HTMLButtonElement {
  const found = [...document.querySelectorAll<HTMLButtonElement>('button')].find(
    (b) => b.textContent?.trim() === 'Stop waiting'
  );
  if (!found) throw new Error('no Stop waiting button');
  return found;
}

async function emitStatus(sessionId: string, status: string) {
  const handler = eventHandlers.get('session-status-changed');
  if (!handler) throw new Error('session-status-changed listener not registered');
  await handler({ sessionId, status });
  await settle();
}

beforeEach(() => {
  eventHandlers.clear();
  listChildSessions.mockReset();
  listChildSessions.mockImplementation(async () => []);
});

afterEach(() => {
  if (notice) unmount(notice);
  notice = null;
  document.body.innerHTML = '';
  vi.restoreAllMocks();
});

describe('SessionWakeupNotice', () => {
  it('spins: a waiting session is still at work through its repo sessions', () => {
    render({ wakeup: wakeup() });

    const spinner = document.querySelector('[data-testid="session-wakeup-spinner"]');
    expect(spinner?.tagName.toLowerCase()).toBe('svg');
    expect(spinner?.classList.contains('animate-spin')).toBe(true);
    // The alert lays itself out around an svg that is its direct child.
    expect(spinner?.parentElement?.dataset.testid).toBe('session-wakeup-notice');
  });

  it('says what the session waits on, counting the named sessions still in flight', async () => {
    // One of the three has ended; a child it did not name is going too.
    listChildSessions.mockImplementation(async () => [
      child('child-1'),
      child('child-3', 'paused'),
      child('child-x'),
    ]);
    render({ wakeup: wakeup() });
    // Every session named, until the session's children have been read.
    expect(message()).toBe('Waiting on 3 repo sessions');

    await settle();
    expect(listChildSessions.mock.calls).toEqual([['session-1']]);
    expect(message()).toBe('Waiting on 2 repo sessions');
  });

  it('is one line: what is waited on and Stop waiting, nothing about how the wait ends', async () => {
    listChildSessions.mockImplementation(async () => [child('child-1'), child('child-2')]);
    render({ wakeup: wakeup({ targetSessionIds: ['child-1', 'child-2'] }) });
    await settle();

    expect(noticeText()).toBe('Waiting on 2 repo sessions Stop waiting');
    expect(noticeText()).not.toContain('Staged starts a new turn here');
    expect(noticeText()).not.toContain('If that has not happened');
    expect(noticeText()).not.toMatch(INTERNALS);
    // The message is the description's only child: no second line under it.
    const description = document.querySelector('[data-slot="alert-description"]');
    expect(description?.children).toHaveLength(1);
    expect(description?.textContent?.trim()).toBe('Waiting on 2 repo sessions');
  });

  it('counts one repo session in the singular', async () => {
    listChildSessions.mockImplementation(async () => [child('child-1')]);
    render({ wakeup: wakeup({ targetSessionIds: ['child-1'] }) });
    await settle();
    expect(noticeText()).toBe('Waiting on 1 repo session Stop waiting');
  });

  it('says a wake-up for the first of several to end waits on any of them', async () => {
    listChildSessions.mockImplementation(async () => [child('child-1'), child('child-2')]);
    render({ wakeup: wakeup({ mode: 'any', targetSessionIds: ['child-1', 'child-2'] }) });
    await settle();
    expect(noticeText()).toBe('Waiting on any of 2 repo sessions Stop waiting');
    expect(noticeText()).not.toContain('when the first one ends');
  });

  // The notice used to add "If that has not happened, Staged checks in around
  // <time>." under the message, and "A check-in is due. Staged starts a new
  // turn here soon." once the time had passed.
  it.each([
    ['ahead', 90 * 60_000],
    ['due', -60 * 60_000],
  ])('says nothing about a check-in that is %s', async (_when, offset) => {
    listChildSessions.mockImplementation(async () => [child('child-1')]);
    const checkInAt = Date.now() + offset;
    render({ wakeup: wakeup({ targetSessionIds: ['child-1'], checkInAt }) });
    await settle();
    expect(noticeText()).toBe('Waiting on 1 repo session Stop waiting');
    expect(noticeText()).not.toMatch(INTERNALS);
    expect(document.querySelector('[data-testid="session-wakeup-check-in"]')).toBeNull();
  });

  it('recounts when a session it waits on changes status, and ignores other sessions', async () => {
    listChildSessions.mockImplementation(async () => [child('child-1'), child('child-2')]);
    render({ wakeup: wakeup({ targetSessionIds: ['child-1', 'child-2'] }) });
    await settle();
    expect(message()).toBe('Waiting on 2 repo sessions');

    await emitStatus('some-other-session', 'completed');
    expect(listChildSessions).toHaveBeenCalledTimes(1);

    listChildSessions.mockImplementation(async () => [child('child-2')]);
    await emitStatus('child-1', 'completed');
    expect(listChildSessions).toHaveBeenCalledTimes(2);
    expect(message()).toBe('Waiting on 1 repo session');
  });

  it('recounts for a wake-up that replaces the one it showed', async () => {
    listChildSessions.mockImplementation(async () => [child('child-1'), child('child-9')]);
    const { props } = render({ wakeup: wakeup({ targetSessionIds: ['child-1'] }) });
    await settle();
    expect(message()).toBe('Waiting on 1 repo session');

    props.wakeup = wakeup({ targetSessionIds: ['child-1', 'child-9'] });
    await settle();
    expect(listChildSessions).toHaveBeenCalledTimes(2);
    expect(message()).toBe('Waiting on 2 repo sessions');
    // The old wake-up's targets are no longer listened for.
    await emitStatus('child-9', 'running');
    expect(listChildSessions).toHaveBeenCalledTimes(3);
  });

  it('falls back to every session named when the children cannot be read', async () => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => {});
    listChildSessions.mockImplementation(async () => {
      throw new Error('offline');
    });
    render({ wakeup: wakeup() });
    await settle();
    expect(error).toHaveBeenCalled();
    expect(message()).toBe('Waiting on 3 repo sessions');
  });

  it('wires Stop waiting to its handler and says what it leaves running', () => {
    const { onStopWaiting } = render({ wakeup: wakeup() });
    const stop = stopButton();
    expect(stop.title).toBe(STOP_WAITING_TITLE);
    expect(stop.title).toContain('They keep running');
    expect(stop.title).not.toMatch(INTERNALS);
    // The visible text names the button; the tooltip is not its label.
    expect(stop.getAttribute('aria-label')).toBeNull();
    stop.click();
    expect(onStopWaiting).toHaveBeenCalledTimes(1);
  });

  it('holds Stop waiting while a stop is in flight', () => {
    const { props, onStopWaiting } = render({ wakeup: wakeup(), stopping: true });
    expect(stopButton().disabled).toBe(true);
    stopButton().click();
    expect(onStopWaiting).not.toHaveBeenCalled();

    props.stopping = false;
    flushSync();
    expect(stopButton().disabled).toBe(false);
  });
});
