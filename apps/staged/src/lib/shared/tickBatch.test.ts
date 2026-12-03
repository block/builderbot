import { describe, expect, it, vi } from 'vitest';
import idListsSource from '../../../src-tauri/src/store/id_lists.rs?raw';
import { MAX_KEYS_PER_REQUEST, createTickBatch } from './tickBatch';

/** A request the test answers when it chooses to. */
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('createTickBatch', () => {
  it('sends everything asked about in one tick as one request', async () => {
    const send = vi.fn(async (keys: string[]) =>
      Object.fromEntries(keys.map((key) => [key, key.toUpperCase()]))
    );
    const batch = createTickBatch(send);

    const answers = await Promise.all([batch.ask(['a']), batch.ask(['b', 'c']), batch.ask(['d'])]);

    expect(send.mock.calls).toEqual([[['a', 'b', 'c', 'd']]]);
    expect(answers).toEqual([{ a: 'A' }, { b: 'B', c: 'C' }, { d: 'D' }]);
  });

  it('sends nothing until the code that is asking has finished', async () => {
    const send = vi.fn(async () => ({}));
    const batch = createTickBatch(send);

    const asked = batch.ask(['a']);
    expect(send).not.toHaveBeenCalled();
    await asked;

    expect(send).toHaveBeenCalledTimes(1);
  });

  it('names a key once however many askers named it', async () => {
    const send = vi.fn(async () => ({ a: 1 }));
    const batch = createTickBatch(send);

    const answers = await Promise.all([batch.ask(['a', 'a']), batch.ask(['a', 'b'])]);

    expect(send.mock.calls).toEqual([[['a', 'b']]]);
    expect(answers).toEqual([{ a: 1 }, { a: 1 }]);
  });

  it('gives each asker only the keys it named, and only those answered', async () => {
    const batch = createTickBatch(async () => ({ a: [1], c: [3] }));

    const [first, second] = await Promise.all([batch.ask(['a', 'b']), batch.ask(['c'])]);

    expect(first).toEqual({ a: [1] });
    expect(second).toEqual({ c: [3] });
  });

  it('does not take an inherited property for an answer', async () => {
    const batch = createTickBatch<unknown>(async () => ({}));

    expect(await batch.ask(['toString', 'constructor'])).toEqual({});
  });

  it('puts what is asked after a request was sent in the next request', async () => {
    const first = deferred<Record<string, number>>();
    const send = vi
      .fn<(keys: string[]) => Promise<Record<string, number>>>()
      .mockReturnValueOnce(first.promise)
      .mockResolvedValueOnce({ b: 2 });
    const batch = createTickBatch(send);

    const early = batch.ask(['a']);
    await Promise.resolve();
    expect(send.mock.calls).toEqual([[['a']]]);

    // The first request is still in flight; this is not added to it.
    const late = batch.ask(['b']);
    expect(await late).toEqual({ b: 2 });
    expect(send.mock.calls).toEqual([[['a']], [['b']]]);

    first.resolve({ a: 1 });
    expect(await early).toEqual({ a: 1 });
  });

  it('closes a request at the first microtask after its first ask, not at the end of the task', async () => {
    const send = vi.fn(async (keys: string[]) =>
      Object.fromEntries(keys.map((key) => [key, key.toUpperCase()]))
    );
    const batch = createTickBatch(send);

    // Queued before the first ask: it runs before the request is sent.
    const queuedBefore = Promise.resolve().then(() => batch.ask(['b']));
    const first = batch.ask(['a']);
    // Queued after it, in the same task: the request has gone by then.
    const queuedAfter = Promise.resolve().then(() => batch.ask(['c']));
    const afterAnAwait = (async () => {
      await Promise.resolve();
      return batch.ask(['d']);
    })();

    expect(await Promise.all([first, queuedBefore, queuedAfter, afterAnAwait])).toEqual([
      { a: 'A' },
      { b: 'B' },
      { c: 'C' },
      { d: 'D' },
    ]);
    expect(send.mock.calls).toEqual([[['a', 'b']], [['c', 'd']]]);
  });

  it('resolves an ask for no keys without a request', async () => {
    const send = vi.fn(async () => ({}));
    const batch = createTickBatch(send);

    expect(await batch.ask([])).toEqual({});
    await Promise.resolve();

    expect(send).not.toHaveBeenCalled();
  });

  it('rejects every asker of a request that failed, and asks again afterwards', async () => {
    const offline = new Error('offline');
    const send = vi
      .fn<(keys: string[]) => Promise<Record<string, number>>>()
      .mockRejectedValueOnce(offline)
      .mockResolvedValueOnce({ a: 1 });
    const batch = createTickBatch(send);

    const settled = await Promise.allSettled([batch.ask(['a']), batch.ask(['b'])]);
    expect(settled).toEqual([
      { status: 'rejected', reason: offline },
      { status: 'rejected', reason: offline },
    ]);

    expect(await batch.ask(['a'])).toEqual({ a: 1 });
    expect(send).toHaveBeenCalledTimes(2);
  });

  it('rejects its askers when the request cannot be sent at all', async () => {
    const batch = createTickBatch<number>(() => {
      throw new Error('no transport');
    });

    await expect(batch.ask(['a'])).rejects.toThrow('no transport');
  });
  // The backend refuses a list longer than its limit, and a tick can ask
  // about any number of keys. A set over the limit goes out in pieces.
  describe('a set larger than one request may name', () => {
    const upper = (keys: string[]) =>
      Object.fromEntries(keys.map((key) => [key, key.toUpperCase()]));

    it('is sent as several requests, none over the limit, each key once', async () => {
      const send = vi.fn(async (keys: string[]) => upper(keys));
      const batch = createTickBatch(send, 3);

      const answers = await Promise.all([
        batch.ask(['a', 'b']),
        // Either side of the first cut.
        batch.ask(['c', 'd']),
        batch.ask(['e', 'f', 'g']),
        // In the first piece and the last.
        batch.ask(['a', 'g']),
      ]);

      expect(send.mock.calls).toEqual([[['a', 'b', 'c']], [['d', 'e', 'f']], [['g']]]);
      expect(answers).toEqual([
        { a: 'A', b: 'B' },
        { c: 'C', d: 'D' },
        { e: 'E', f: 'F', g: 'G' },
        { a: 'A', g: 'G' },
      ]);
    });

    it('sends a set of exactly the limit as one request', async () => {
      const send = vi.fn(async (keys: string[]) => upper(keys));
      const batch = createTickBatch(send, 3);

      await Promise.all([batch.ask(['a']), batch.ask(['b', 'c'])]);

      expect(send.mock.calls).toEqual([[['a', 'b', 'c']]]);
    });

    it('sends the pieces together, not one after another', async () => {
      const first = deferred<Record<string, string>>();
      const send = vi
        .fn<(keys: string[]) => Promise<Record<string, string>>>()
        .mockReturnValueOnce(first.promise)
        .mockImplementation(async (keys) => upper(keys));
      const batch = createTickBatch(send, 2);

      const early = batch.ask(['a', 'b']);
      const late = batch.ask(['c']);
      // The second piece is answered while the first is still in flight.
      expect(await late).toEqual({ c: 'C' });
      expect(send.mock.calls).toEqual([[['a', 'b']], [['c']]]);

      first.resolve({ a: 'A' });
      expect(await early).toEqual({ a: 'A' });
    });

    it('rejects only the askers whose keys were in a request that failed', async () => {
      const offline = new Error('offline');
      const send = vi
        .fn<(keys: string[]) => Promise<Record<string, string>>>()
        .mockImplementationOnce(async (keys) => upper(keys))
        .mockRejectedValueOnce(offline)
        .mockImplementation(async (keys) => upper(keys));
      const batch = createTickBatch(send, 2);

      const settled = await Promise.allSettled([
        batch.ask(['a']),
        batch.ask(['b', 'c']),
        batch.ask(['d']),
        batch.ask(['e']),
      ]);

      expect(send.mock.calls).toEqual([[['a', 'b']], [['c', 'd']], [['e']]]);
      expect(settled).toEqual([
        { status: 'fulfilled', value: { a: 'A' } },
        { status: 'rejected', reason: offline },
        { status: 'rejected', reason: offline },
        { status: 'fulfilled', value: { e: 'E' } },
      ]);
    });

    it('still sends the later pieces when one cannot be sent at all', async () => {
      const send = vi
        .fn<(keys: string[]) => Promise<Record<string, string>>>()
        .mockImplementationOnce(() => {
          throw new Error('no transport');
        })
        .mockImplementation(async (keys) => upper(keys));
      const batch = createTickBatch(send, 1);

      const [first, second] = await Promise.allSettled([batch.ask(['a']), batch.ask(['b'])]);

      expect(first.status).toBe('rejected');
      expect(second).toEqual({ status: 'fulfilled', value: { b: 'B' } });
    });

    it('splits at the backend limit unless told otherwise', async () => {
      const send = vi.fn(async (keys: string[]) => upper(keys));
      const batch = createTickBatch(send);
      const keys = Array.from({ length: MAX_KEYS_PER_REQUEST + 1 }, (_, n) => `k${n}`);

      const answered = await batch.ask(keys);

      expect(send.mock.calls.map(([sentKeys]) => sentKeys.length)).toEqual([
        MAX_KEYS_PER_REQUEST,
        1,
      ]);
      expect(send.mock.calls.flatMap(([sentKeys]) => sentKeys)).toEqual(keys);
      expect(Object.keys(answered)).toHaveLength(keys.length);
    });

    // Nothing at runtime connects the two numbers: one is a Rust constant
    // and one is this module's. Read from the Rust source, so that lowering
    // the backend's limit without this one fails here and not as requests
    // the backend refuses.
    it('uses the limit the backend refuses a request over', () => {
      const declared = /pub const MAX_IDS_PER_REQUEST: usize = ([\d_]+);/.exec(idListsSource);

      expect(declared, 'MAX_IDS_PER_REQUEST in store/id_lists.rs').not.toBeNull();
      expect(MAX_KEYS_PER_REQUEST).toBe(Number(declared![1].replaceAll('_', '')));
    });
  });
});
