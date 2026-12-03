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
 *
 * One request names at most `MAX_KEYS_PER_REQUEST` keys, which is the most
 * the backend takes: it refuses a longer list outright. A tick that asks
 * about more goes out as several requests at once, each under the limit,
 * and an asker hears from the ones that carry its keys: it is rejected
 * only if one of those failed. A page that has been open for days asks
 * about every session it has seen when its event stream comes back, so the
 * set has no bound of its own.
 */

/**
 * The most keys one request names. The backend's `MAX_IDS_PER_REQUEST`
 * (`src-tauri/src/store/id_lists.rs`): the commands sent through a tick
 * batch refuse a list longer than that. `tickBatch.test.ts` reads the
 * number from the Rust source, so the two cannot drift apart.
 */
export const MAX_KEYS_PER_REQUEST = 2000;

export interface TickBatch<V> {
  /**
   * The entries for `keys`, from the request they are sent in: the one
   * being filled, or a new one that is sent at the next microtask. Asking
   * for no keys resolves to an empty record and sends nothing.
   */
  ask(keys: readonly string[]): Promise<Record<string, V>>;
}

export function createTickBatch<V>(
  /**
   * Send one request for `keys`: each key once, in the order first asked,
   * and never more than `maxKeys` of them.
   */
  send: (keys: string[]) => Promise<Record<string, V>>,
  /** The most keys `send` is given at once. A larger set is split. */
  maxKeys: number = MAX_KEYS_PER_REQUEST
): TickBatch<V> {
  /** The answer to one request, by the keys it carried. */
  type Answers = Map<string, Promise<Record<string, V>>>;
  /** The set being filled, until it is sent. */
  let filling: { keys: Set<string>; sent: Promise<Answers> } | null = null;

  /** Send `keys`, `maxKeys` to a request, and say which request has each. */
  function sendAll(keys: string[]): Answers {
    const answers: Answers = new Map();
    for (let from = 0; from < keys.length; from += maxKeys) {
      const piece = keys.slice(from, from + maxKeys);
      let answer: Promise<Record<string, V>>;
      try {
        answer = send(piece);
      } catch (e) {
        // A request that could not be sent fails its own askers, and the
        // pieces after it are still sent.
        answer = Promise.reject(e);
      }
      for (const key of piece) answers.set(key, answer);
    }
    return answers;
  }

  return {
    ask(keys) {
      if (keys.length === 0) return Promise.resolve({});
      if (!filling) {
        const batchKeys = new Set<string>();
        const batch = {
          keys: batchKeys,
          sent: Promise.resolve().then(() => {
            // Sent now: a key asked for from here on starts the next one.
            if (filling?.keys === batchKeys) filling = null;
            return sendAll([...batchKeys]);
          }),
        };
        filling = batch;
      }
      const { sent } = filling;
      for (const key of keys) filling.keys.add(key);
      return sent.then(async (answers) => {
        // The requests that carry this asker's keys: one, unless the set
        // was split and its keys fell either side of a cut.
        const carrying = new Set(keys.map((key) => answers.get(key)!));
        const mine: Record<string, V> = {};
        for (const answered of await Promise.all(carrying)) {
          for (const key of keys) {
            if (Object.prototype.hasOwnProperty.call(answered, key)) mine[key] = answered[key];
          }
        }
        return mine;
      });
    },
  };
}
