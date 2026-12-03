import { describe, expect, it, vi } from 'vitest';
import { createTickBatch } from './tickBatch';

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
});
