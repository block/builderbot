/**
 * The wake-ups sessions have armed, as this client knows them.
 *
 * A project session that started long-running repo sessions can end its turn
 * and ask Staged to start a new one when they end. While it waits it is
 * `completed`, not in a status of its own, so the wait is reported beside the
 * status: by `session-wakeup-changed` when it changes, and by
 * `get_session_wakeup` for a client that was not listening when it did.
 *
 * This is where both land. The event carries the wake-up as it is now, so an
 * event replaces whatever was known. A snapshot is asked for per session, by
 * the surfaces that show a session which may be waiting (a project's notes
 * list, a chat pane), and an event that lands while one is in flight wins
 * over it: the event is the newer of the two.
 *
 * Only armed wake-ups are kept. A session that was asked about and has none
 * is remembered as asked, so the notes list asks once per session and not on
 * every reload of the list.
 *
 * Events are heard from this Staged process only. Another instance on the
 * same database can deliver or arm a wake-up without a word here, and an
 * event whose store read failed is never sent. So what is known is also
 * asked for again at the moments the page re-reads its sessions: the armed
 * ones on every rehydration (`refreshArmed`), everything known when the
 * event listener comes back (`refreshKnown`), and a project's finished
 * sessions when the project comes back on screen (`refresh`).
 *
 * Stop waiting lives here too, so that the request in flight belongs to the
 * session it was made for and not to whichever pane made it.
 */

import { cancelSessionWakeup, getSessionWakeup } from '../commands';
import type { SessionWakeup, SessionWakeupPayload } from '../types';

/** Whether two armed wake-ups say the same thing. */
function sameWakeup(a: SessionWakeup, b: SessionWakeup): boolean {
  return (
    a.mode === b.mode &&
    a.checkInAt === b.checkInAt &&
    a.armedAt === b.armedAt &&
    a.targetSessionIds.length === b.targetSessionIds.length &&
    a.targetSessionIds.every((id, index) => id === b.targetSessionIds[index])
  );
}

class SessionWakeupsStore {
  private armed = new Map<string, SessionWakeup>();
  private version = $state(0);
  /** Sessions whose wake-up is known: asked about, or reported by an event. */
  private known = new Set<string>();
  /** Events applied per session, so a snapshot can tell one overtook it. */
  private eventCounts = new Map<string, number>();
  /** The latest request per session. An answer to an earlier one is dropped. */
  private inFlight = new Map<string, Promise<void>>();
  /** Sessions with a Stop waiting request in flight. */
  private stopping = new Set<string>();

  /** A `session-wakeup-changed` event: the session's wake-up as it is now. */
  applyEvent(payload: SessionWakeupPayload): void {
    const { sessionId } = payload;
    this.eventCounts.set(sessionId, (this.eventCounts.get(sessionId) ?? 0) + 1);
    this.known.add(sessionId);
    this.set(sessionId, payload);
  }

  /**
   * The session's wake-up was removed by this client (Stop waiting). The
   * event that says so is on its way; this is for the row to change now, and
   * for a client whose event stream is down.
   */
  markCleared(sessionId: string): void {
    // Counts as a report: a snapshot asked for before the removal would
    // otherwise put the wake-up back.
    this.eventCounts.set(sessionId, (this.eventCounts.get(sessionId) ?? 0) + 1);
    this.known.add(sessionId);
    this.set(sessionId, null);
  }

  /** The session's armed wake-up, or null when it has none that is known. */
  get(sessionId: string | null | undefined): SessionWakeup | null {
    this.version;
    if (!sessionId) return null;
    return this.armed.get(sessionId) ?? null;
  }

  /** Ask for the session's wake-up unless it is already known or being asked for. */
  ensure(sessionId: string): void {
    if (this.known.has(sessionId)) return;
    void this.refresh(sessionId);
  }

  /**
   * Ask for the session's wake-up, whatever is known. A request already in
   * flight for it is joined: events cover what changes after it was sent.
   * Never rejects; a failed request is logged and the session is forgotten,
   * so the next `ensure` asks again.
   */
  refresh(sessionId: string): Promise<void> {
    return this.inFlight.get(sessionId) ?? this.ask(sessionId);
  }

  /**
   * Ask again about every session known so far. For a listener that has just
   * been (re)established: whatever changed while it was down was not heard.
   *
   * A request already in flight is not joined but replaced. It may have been
   * answered before the listener went down, and its answer would overwrite
   * what was missed during the gap.
   */
  refreshKnown(): void {
    for (const sessionId of [...this.known]) void this.ask(sessionId);
  }

  /**
   * Ask again about every session with an armed wake-up. For the moments the
   * page re-reads its sessions: a wake-up another Staged instance delivered,
   * or one whose removal was never announced, would otherwise read as
   * waiting until restart. They are few, so this is cheap to do often.
   */
  refreshArmed(): void {
    for (const sessionId of [...this.armed.keys()]) void this.refresh(sessionId);
  }

  /**
   * Stop waiting: remove the session's wake-up. The backend announces the
   * removal to every client; it is recorded here as soon as the request
   * succeeds, so the surfaces showing the wait change with the click. A
   * `false` answer (already delivered or removed) clears it just the same.
   *
   * Rejects when the request fails, with the wake-up left as it was known.
   * A call for a session whose stop is already in flight does nothing.
   */
  async stop(sessionId: string): Promise<void> {
    if (this.stopping.has(sessionId)) return;
    this.stopping.add(sessionId);
    this.version++;
    try {
      await cancelSessionWakeup(sessionId);
      this.markCleared(sessionId);
    } finally {
      this.stopping.delete(sessionId);
      this.version++;
    }
  }

  /** Whether a Stop waiting request is in flight for the session. */
  isStopping(sessionId: string | null | undefined): boolean {
    this.version;
    return !!sessionId && this.stopping.has(sessionId);
  }

  /** Forget everything. For tests. */
  reset(): void {
    this.armed.clear();
    this.known.clear();
    this.eventCounts.clear();
    this.inFlight.clear();
    this.stopping.clear();
    this.version++;
  }

  /**
   * Send a request for the session's wake-up, replacing any in flight: only
   * the latest request's answer is applied, and only if no event landed
   * after it was sent.
   */
  private ask(sessionId: string): Promise<void> {
    this.known.add(sessionId);
    const eventsBefore = this.eventCounts.get(sessionId) ?? 0;
    // Neither replaced by a later request nor overtaken by an event, which
    // is newer than any answer.
    const current = () =>
      this.inFlight.get(sessionId) === request &&
      (this.eventCounts.get(sessionId) ?? 0) === eventsBefore;
    const request: Promise<void> = getSessionWakeup(sessionId)
      .then((wakeup) => {
        if (current()) this.set(sessionId, wakeup);
      })
      .catch((e) => {
        console.error('Failed to fetch session wake-up:', e);
        if (current()) this.known.delete(sessionId);
      })
      .finally(() => {
        if (this.inFlight.get(sessionId) === request) this.inFlight.delete(sessionId);
      });
    this.inFlight.set(sessionId, request);
    return request;
  }

  /**
   * Record the session's wake-up as reported. Readers are told only when it
   * differs from what was known: the armed ones are asked about again on
   * every rehydration (`refreshArmed`), and an answer that changes nothing
   * would otherwise re-run everything that reads `get()`, some of which
   * sends requests of its own.
   */
  private set(sessionId: string, wakeup: SessionWakeup | null): void {
    if (!wakeup?.armed) {
      if (this.armed.delete(sessionId)) this.version++;
      return;
    }
    const stored = this.armed.get(sessionId);
    if (stored && sameWakeup(stored, wakeup)) return;
    this.armed.set(sessionId, {
      armed: true,
      mode: wakeup.mode,
      targetSessionIds: [...wakeup.targetSessionIds],
      checkInAt: wakeup.checkInAt,
      armedAt: wakeup.armedAt,
    });
    this.version++;
  }
}

export const sessionWakeupsStore = new SessionWakeupsStore();
