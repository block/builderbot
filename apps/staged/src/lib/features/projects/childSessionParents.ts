/**
 * Which of a project's sessions ProjectSection asks for their in-flight repo
 * sessions (`loadChildSessions`: one request for all of them, which reads a
 * row per session asked about).
 *
 * A running project session is always asked: it is the one starting them. A
 * finished one can still have children going, and its row says so, but most
 * finished sessions have none and a project keeps every note it ever wrote.
 * Asking all of them on every status event would be a lookup per note for
 * an answer that is nearly always empty, so a finished session is asked:
 *
 * - while it has a wake-up armed, because what it waits on is the point of
 *   its row;
 * - until it has answered with no children once. After that it is left alone
 *   (`childless`), since a session starts repo sessions only while it runs.
 *
 * The session running again, or the project coming back on screen, takes it
 * out of `childless` (ProjectSection does both), so it is asked once more.
 * What this misses is a child resumed by hand under a parent that is already
 * known childless; the parent's row picks it up on the project's next visit.
 */

/** The sessions to ask, and which of them were asked as finished ones. */
export interface ChildSessionParents {
  /** Every session to ask, running ones first. */
  all: string[];
  /** The finished ones among them, whose answers update `childless`. */
  finished: string[];
}

export function childSessionParents(input: {
  /** Project sessions that are queued, running or disconnected. */
  running: readonly string[];
  /** Sessions of the project's other session-backed notes. */
  finished: readonly string[];
  /** Whether a session has a wake-up armed. */
  isArmed: (sessionId: string) => boolean;
  /** Finished sessions that last answered with no in-flight children. */
  childless: ReadonlySet<string>;
}): ChildSessionParents {
  const running = new Set(input.running);
  const finished = input.finished.filter(
    (id) => !running.has(id) && (input.isArmed(id) || !input.childless.has(id))
  );
  return { all: [...running, ...finished], finished };
}

/**
 * Record what the finished sessions answered: one with no in-flight children
 * joins `childless`, one with some leaves it.
 */
export function recordChildlessParents(
  childless: Set<string>,
  finishedAsked: readonly string[],
  childrenByParent: Readonly<Record<string, readonly unknown[]>>
): void {
  for (const id of finishedAsked) {
    if ((childrenByParent[id]?.length ?? 0) > 0) childless.delete(id);
    else childless.add(id);
  }
}
