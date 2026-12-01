import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { SessionWakeup, SessionWakeupPayload } from '../types';

// The store is a rune module; under plain vitest `$state` is stubbed as
// identity, which is all a Map-and-counter store needs.

const getSessionWakeup = vi.fn<(sessionId: string) => Promise<SessionWakeup>>();

async function freshStore() {
  const { sessionWakeupsStore } = await import('./sessionWakeups.svelte');
  return sessionWakeupsStore;
}

const NONE: SessionWakeup = {
  armed: false,
  mode: null,
  targetSessionIds: [],
  checkInAt: null,
  armedAt: null,
};

function armed(overrides: Partial<SessionWakeup> = {}): SessionWakeup {
  return {
    armed: true,
    mode: 'all',
    targetSessionIds: ['child-1', 'child-2'],
    checkInAt: 5_000,
    armedAt: 1_000,
    ...overrides,
  };
}

function event(sessionId: string, wakeup: SessionWakeup): SessionWakeupPayload {
  return { sessionId, projectId: 'project-1', ...wakeup };
}

/** A request the test answers when it chooses to. */
function deferred() {
  let resolve!: (wakeup: SessionWakeup) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<SessionWakeup>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

beforeEach(() => {
  vi.resetModules();
  vi.stubGlobal('$state', (value: unknown) => value);
  getSessionWakeup.mockReset();
  getSessionWakeup.mockResolvedValue(NONE);
  vi.doMock('../commands', () => ({ getSessionWakeup }));
});

afterEach(() => {
  vi.doUnmock('../commands');
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('sessionWakeupsStore', () => {
  it('knows nothing about a session nobody asked about', async () => {
    const store = await freshStore();
    expect(store.get('s1')).toBeNull();
    expect(store.get(null)).toBeNull();
    expect(store.get(undefined)).toBeNull();
    expect(getSessionWakeup).not.toHaveBeenCalled();
  });

  it('keeps the wake-up an event reports and drops it when a later event says it is gone', async () => {
    const store = await freshStore();
    store.applyEvent(event('s1', armed({ mode: 'any' })));
    // The wake-up alone: the event's session and project are not part of it.
    expect(store.get('s1')).toEqual(armed({ mode: 'any' }));
    expect(store.get('s2')).toBeNull();

    // Replaced: the event carries the wake-up as it is now.
    store.applyEvent(event('s1', armed({ targetSessionIds: ['child-3'] })));
    expect(store.get('s1')?.targetSessionIds).toEqual(['child-3']);

    store.applyEvent(event('s1', NONE));
    expect(store.get('s1')).toBeNull();
  });

  it('asks once for a session it has not heard about, and keeps the answer', async () => {
    getSessionWakeup.mockResolvedValue(armed());
    const store = await freshStore();

    store.ensure('s1');
    store.ensure('s1');
    await store.refresh('s1');
    expect(getSessionWakeup.mock.calls).toEqual([['s1']]);
    expect(store.get('s1')).toEqual(armed());

    // Known now: the notes list reloading does not ask again.
    store.ensure('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(1);
  });

  it('remembers a session with no wake-up as asked', async () => {
    const store = await freshStore();
    store.ensure('s1');
    await store.refresh('s1');
    expect(store.get('s1')).toBeNull();

    store.ensure('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(1);
  });

  it('does not ask about a session an event already reported', async () => {
    const store = await freshStore();
    store.applyEvent(event('s1', armed()));
    store.ensure('s1');
    expect(getSessionWakeup).not.toHaveBeenCalled();
  });

  it('asks again on refresh whatever is known, joining a request already in flight', async () => {
    const first = deferred();
    getSessionWakeup.mockReturnValueOnce(first.promise);
    const store = await freshStore();

    const one = store.refresh('s1');
    const two = store.refresh('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(1);
    first.resolve(armed());
    await Promise.all([one, two]);
    expect(store.get('s1')).toEqual(armed());

    // The wake-up was delivered while nobody was listening.
    getSessionWakeup.mockResolvedValueOnce(NONE);
    await store.refresh('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(2);
    expect(store.get('s1')).toBeNull();
  });

  it('lets an event that lands while a snapshot is in flight win over it', async () => {
    const request = deferred();
    getSessionWakeup.mockReturnValueOnce(request.promise);
    const store = await freshStore();

    const refreshed = store.refresh('s1');
    // Asked while it was armed; delivered before the answer came back.
    store.applyEvent(event('s1', NONE));
    request.resolve(armed());
    await refreshed;
    expect(store.get('s1')).toBeNull();
  });

  it('keeps a wake-up stopped here stopped when an older snapshot answers', async () => {
    const request = deferred();
    getSessionWakeup.mockReturnValueOnce(request.promise);
    const store = await freshStore();
    store.applyEvent(event('s1', armed()));

    const refreshed = store.refresh('s1');
    store.markCleared('s1');
    expect(store.get('s1')).toBeNull();
    request.resolve(armed());
    await refreshed;
    expect(store.get('s1')).toBeNull();

    // And it is known: nothing asks again until something changes.
    store.ensure('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(1);
  });

  it('logs a failed request, keeps what it knew, and asks again next time', async () => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => {});
    getSessionWakeup.mockRejectedValueOnce(new Error('offline'));
    const store = await freshStore();

    store.ensure('s1');
    await store.refresh('s1');
    expect(error).toHaveBeenCalledWith('Failed to fetch session wake-up:', expect.any(Error));
    expect(store.get('s1')).toBeNull();

    getSessionWakeup.mockResolvedValueOnce(armed());
    store.ensure('s1');
    await store.refresh('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(2);
    expect(store.get('s1')).toEqual(armed());
  });

  it('keeps what an event reported when the request it overtook fails', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    const request = deferred();
    getSessionWakeup.mockReturnValueOnce(request.promise);
    const store = await freshStore();

    const refreshed = store.refresh('s1');
    store.applyEvent(event('s1', armed()));
    request.reject(new Error('offline'));
    await refreshed;
    expect(store.get('s1')).toEqual(armed());
    // The event made it known, so the failure does not make it unknown.
    store.ensure('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(1);
  });

  it('asks again about every session it knows when the listener is re-established', async () => {
    const store = await freshStore();
    store.applyEvent(event('s1', armed()));
    store.ensure('s2');
    await store.refresh('s2');
    getSessionWakeup.mockClear();

    // s1's wake-up was delivered, and s2 armed one, while the stream was down.
    getSessionWakeup.mockImplementation(async (sessionId) =>
      sessionId === 's2' ? armed({ targetSessionIds: ['child-9'] }) : NONE
    );
    store.refreshKnown();
    await Promise.all([store.refresh('s1'), store.refresh('s2')]);

    expect(getSessionWakeup.mock.calls.map(([id]) => id).sort()).toEqual(['s1', 's2']);
    expect(store.get('s1')).toBeNull();
    expect(store.get('s2')?.targetSessionIds).toEqual(['child-9']);
  });

  it('does not hand out the event’s own target list', async () => {
    const store = await freshStore();
    const payload = event('s1', armed());
    store.applyEvent(payload);
    payload.targetSessionIds.push('child-3');
    expect(store.get('s1')?.targetSessionIds).toEqual(['child-1', 'child-2']);
  });
});
