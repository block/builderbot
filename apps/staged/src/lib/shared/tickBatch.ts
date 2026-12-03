/**
 * One request for everything asked about in the same tick.
 *
 * A list asks about each of its rows: a wake-up per session, the in-flight
 * children per project session. Sent as they are asked, that is a request
 * per row, all at once, and each one takes a store reader in the backend. A
 * phone coming back from the background sends them all together, and on a
 * loaded machine they queued behind each other for the readers.
 *
 * Here the keys asked about are collected until the first microtask after
 * the first of them was asked for, then sent as one request to a command
 * that answers for a set of keys under one reader. Whatever asks
 * synchronously one after another (a loop over rows, the effects of one
 * flush) shares a request, and so does a microtask that was already queued
 * when the first key was asked for. What is asked later is in the next
 * request, and that includes an ask made after an `await` in the same
 * task: the request does not wait for the task and all its microtasks to
 * finish. Nothing waits on a timer.
 *
 * The answer is a record with an entry only for the keys that have
 * something, as the backend sends it. Each asker gets the entries for the
 * keys it named. If the request fails, every asker in it is rejected with
 * the same error.
 */
export interface TickBatch<V> {
  /**
   * The entries for `keys`, from the request they are sent in: the one
   * being filled, or a new one that is sent at the next microtask. Asking
   * for no keys resolves to an empty record and sends nothing.
   */
  ask(keys: readonly string[]): Promise<Record<string, V>>;
}

export function createTickBatch<V>(
  /** Send one request for `keys`: each key once, in the order first asked. */
  send: (keys: string[]) => Promise<Record<string, V>>
): TickBatch<V> {
  /** The request being filled, until it is sent. */
  let filling: { keys: Set<string>; answer: Promise<Record<string, V>> } | null = null;

  return {
    ask(keys) {
      if (keys.length === 0) return Promise.resolve({});
      if (!filling) {
        const batchKeys = new Set<string>();
        const batch = {
          keys: batchKeys,
          answer: Promise.resolve().then(() => {
            // Sent now: a key asked for from here on starts the next one.
            if (filling?.keys === batchKeys) filling = null;
            return send([...batchKeys]);
          }),
        };
        filling = batch;
      }
      const { answer } = filling;
      for (const key of keys) filling.keys.add(key);
      return answer.then((answered) => {
        const mine: Record<string, V> = {};
        for (const key of keys) {
          if (Object.prototype.hasOwnProperty.call(answered, key)) mine[key] = answered[key];
        }
        return mine;
      });
    },
  };
}
