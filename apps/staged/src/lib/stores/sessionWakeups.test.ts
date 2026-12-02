import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { SessionWakeup, SessionWakeupPayload } from '../types';

// The store is a rune module; under plain vitest `$state` is stubbed as
// identity, which is all a Map-and-counter store needs.

const getSessionWakeup = vi.fn<(sessionId: string) => Promise<SessionWakeup>>();
const cancelSessionWakeup = vi.fn<(sessionId: string) => Promise<boolean>>();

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
function deferred<T = SessionWakeup>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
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
  cancelSessionWakeup.mockReset();
  cancelSessionWakeup.mockResolvedValue(true);
  vi.doMock('../commands', () => ({ getSessionWakeup, cancelSessionWakeup }));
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

  // A request sent before the stream dropped can be answered after it comes
  // back. Joined, its answer would be taken for the state after the gap.
  it('replaces a request already in flight when the listener is re-established', async () => {
    const before = deferred();
    const after = deferred();
    getSessionWakeup.mockReturnValueOnce(before.promise).mockReturnValueOnce(after.promise);
    const store = await freshStore();

    const stale = store.refresh('s1');
    store.refreshKnown();
    expect(getSessionWakeup).toHaveBeenCalledTimes(2);

    // The newer request says the wake-up was delivered during the gap; the
    // older one, answered last, still says armed.
    after.resolve(NONE);
    await store.refresh('s1');
    before.resolve(armed());
    await stale;
    expect(store.get('s1')).toBeNull();

    // Nothing is left in flight: a refresh asks afresh.
    getSessionWakeup.mockResolvedValueOnce(armed());
    await store.refresh('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(3);
    expect(store.get('s1')).toEqual(armed());
  });

  it('does not forget a session when a request that was replaced fails', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    const before = deferred();
    getSessionWakeup.mockReturnValueOnce(before.promise).mockResolvedValueOnce(armed());
    const store = await freshStore();

    const stale = store.refresh('s1');
    store.refreshKnown();
    await store.refresh('s1');
    before.reject(new Error('socket closed'));
    await stale;

    expect(store.get('s1')).toEqual(armed());
    store.ensure('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(2);
  });

  // Events come from this Staged process only. A wake-up another instance
  // delivered is announced to nobody here, so the armed ones are asked about
  // again whenever the page re-reads its sessions.
  it('asks again about the sessions with an armed wake-up, and only those', async () => {
    const store = await freshStore();
    store.applyEvent(event('waiting', armed()));
    store.applyEvent(event('also-waiting', armed({ targetSessionIds: ['child-7'] })));
    store.applyEvent(event('delivered', NONE));
    store.ensure('never-armed');
    await store.refresh('never-armed');
    getSessionWakeup.mockClear();

    // Another instance delivered the first; the second is still waiting.
    getSessionWakeup.mockImplementation(async (sessionId) =>
      sessionId === 'also-waiting' ? armed({ targetSessionIds: ['child-7'] }) : NONE
    );
    store.refreshArmed();
    await Promise.all([store.refresh('waiting'), store.refresh('also-waiting')]);

    expect(getSessionWakeup.mock.calls.map(([id]) => id).sort()).toEqual([
      'also-waiting',
      'waiting',
    ]);
    expect(store.get('waiting')).toBeNull();
    expect(store.get('also-waiting')?.targetSessionIds).toEqual(['child-7']);

    // Delivered: no longer armed, so no longer asked about.
    getSessionWakeup.mockClear();
    store.refreshArmed();
    await store.refresh('also-waiting');
    expect(getSessionWakeup.mock.calls).toEqual([['also-waiting']]);
  });

  // `refreshArmed` runs on every rehydration: focus, visibility, and each
  // minute the window is visible. An answer that says what is already known
  // used to count as a change, and re-ran everything that reads `get()`
  // (ProjectSection's child-session effect sends a request per parent).
  it('tells readers nothing when asking again finds the wake-up unchanged', async () => {
    const store = await freshStore();
    /** The counter readers subscribe to. Each bump re-runs them. */
    const version = () => (store as unknown as { version: number }).version;
    store.applyEvent(event('s1', armed()));
    const known = store.get('s1');
    const before = version();

    getSessionWakeup.mockImplementation(async () => armed());
    for (let round = 1; round <= 3; round++) {
      store.refreshArmed();
      // Sent by `refreshArmed` itself, before anything else asks.
      expect(getSessionWakeup).toHaveBeenCalledTimes(round);
      await store.refresh('s1');
      expect(getSessionWakeup).toHaveBeenCalledTimes(round);
    }
    expect(version()).toBe(before);
    expect(store.get('s1')).toBe(known);

    // The same from an event.
    store.applyEvent(event('s1', armed()));
    expect(version()).toBe(before);

    // Each field that can differ is a change.
    const changes: Partial<SessionWakeup>[] = [
      { checkInAt: 9_000 },
      { mode: 'any' },
      { targetSessionIds: ['child-1'] },
      { targetSessionIds: ['child-2', 'child-1'] },
      { armedAt: 2_000 },
    ];
    for (const change of changes) {
      const seen = version();
      getSessionWakeup.mockImplementation(async () => armed(change));
      store.refreshArmed();
      await store.refresh('s1');
      expect(version(), JSON.stringify(change)).toBeGreaterThan(seen);
      expect(store.get('s1')).toEqual(armed(change));
    }
  });

  // The order the `inFlight` guard in `ask` is for: a replaced request that
  // settles first must not take the newer one's place in flight with it.
  it('keeps the newer request in flight when the one it replaced settles first', async () => {
    const before = deferred();
    const after = deferred();
    getSessionWakeup.mockReturnValueOnce(before.promise).mockReturnValueOnce(after.promise);
    const store = await freshStore();

    const stale = store.refresh('s1');
    store.refreshKnown();
    before.resolve(armed());
    await stale;
    // Replaced, so its answer is not applied.
    expect(store.get('s1')).toBeNull();

    // Still in flight: a refresh joins it and sends nothing.
    const joined = store.refresh('s1');
    expect(getSessionWakeup).toHaveBeenCalledTimes(2);
    after.resolve(armed({ mode: 'any' }));
    await joined;
    expect(store.get('s1')).toEqual(armed({ mode: 'any' }));
  });

  it('joins a request in flight when asking again about the armed sessions', async () => {
    const request = deferred();
    const store = await freshStore();
    store.applyEvent(event('s1', armed()));
    getSessionWakeup.mockReturnValueOnce(request.promise);

    const refreshed = store.refresh('s1');
    store.refreshArmed();
    store.refreshArmed();
    expect(getSessionWakeup).toHaveBeenCalledTimes(1);
    request.resolve(NONE);
    await refreshed;
    expect(store.get('s1')).toBeNull();
  });

  describe('Stop waiting', () => {
    it('removes the wake-up and records it at once', async () => {
      const store = await freshStore();
      store.applyEvent(event('s1', armed()));

      await store.stop('s1');

      expect(cancelSessionWakeup.mock.calls).toEqual([['s1']]);
      expect(store.get('s1')).toBeNull();
      expect(store.isStopping('s1')).toBe(false);
    });

    it('clears a wake-up the backend says was already gone', async () => {
      cancelSessionWakeup.mockResolvedValue(false);
      const store = await freshStore();
      store.applyEvent(event('s1', armed()));

      await store.stop('s1');
      expect(store.get('s1')).toBeNull();
    });

    // The pane that asks is reused across sessions. The request in flight is
    // the session's: another session's Stop waiting is not held up by it.
    it('is in flight for the session it was asked for and no other', async () => {
      const request = deferred<boolean>();
      cancelSessionWakeup.mockReturnValueOnce(request.promise);
      const store = await freshStore();
      store.applyEvent(event('s1', armed()));
      store.applyEvent(event('s2', armed()));

      const stopped = store.stop('s1');
      expect(store.isStopping('s1')).toBe(true);
      expect(store.isStopping('s2')).toBe(false);
      expect(store.isStopping(null)).toBe(false);
      // Still shown as waiting until the request succeeds.
      expect(store.get('s1')).toEqual(armed());

      // The other session can be stopped meanwhile.
      await store.stop('s2');
      expect(cancelSessionWakeup.mock.calls).toEqual([['s1'], ['s2']]);
      expect(store.get('s2')).toBeNull();
      expect(store.isStopping('s1')).toBe(true);

      request.resolve(true);
      await stopped;
      expect(store.isStopping('s1')).toBe(false);
      expect(store.get('s1')).toBeNull();
    });

    it('sends one request for a session however often it is asked', async () => {
      const request = deferred<boolean>();
      cancelSessionWakeup.mockReturnValueOnce(request.promise);
      const store = await freshStore();
      store.applyEvent(event('s1', armed()));

      const first = store.stop('s1');
      const second = store.stop('s1');
      expect(cancelSessionWakeup).toHaveBeenCalledTimes(1);
      request.resolve(true);
      await Promise.all([first, second]);
      expect(store.get('s1')).toBeNull();
    });

    it('rejects when the request fails, keeps the wake-up, and can be asked again', async () => {
      cancelSessionWakeup.mockRejectedValueOnce(new Error('backend unavailable'));
      const store = await freshStore();
      store.applyEvent(event('s1', armed()));

      await expect(store.stop('s1')).rejects.toThrow('backend unavailable');
      expect(store.get('s1')).toEqual(armed());
      expect(store.isStopping('s1')).toBe(false);

      await store.stop('s1');
      expect(cancelSessionWakeup).toHaveBeenCalledTimes(2);
      expect(store.get('s1')).toBeNull();
    });
  });

  it('does not hand out the event’s own target list', async () => {
    const store = await freshStore();
    const payload = event('s1', armed());
    store.applyEvent(payload);
    payload.targetSessionIds.push('child-3');
    expect(store.get('s1')?.targetSessionIds).toEqual(['child-1', 'child-2']);
  });
});
