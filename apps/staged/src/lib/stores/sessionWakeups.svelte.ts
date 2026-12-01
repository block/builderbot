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
 */

import { getSessionWakeup } from '../commands';
import type { SessionWakeup, SessionWakeupPayload } from '../types';

class SessionWakeupsStore {
  private armed = new Map<string, SessionWakeup>();
  private version = $state(0);
  /** Sessions whose wake-up is known: asked about, or reported by an event. */
  private known = new Set<string>();
  /** Events applied per session, so a snapshot can tell one overtook it. */
  private eventCounts = new Map<string, number>();
  private inFlight = new Map<string, Promise<void>>();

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
    const pending = this.inFlight.get(sessionId);
    if (pending) return pending;
    this.known.add(sessionId);
    const eventsBefore = this.eventCounts.get(sessionId) ?? 0;
    const request = getSessionWakeup(sessionId)
      .then((wakeup) => {
        // An event landed while this was in flight: it is newer.
        if ((this.eventCounts.get(sessionId) ?? 0) !== eventsBefore) return;
        this.set(sessionId, wakeup);
      })
      .catch((e) => {
        console.error('Failed to fetch session wake-up:', e);
        if ((this.eventCounts.get(sessionId) ?? 0) === eventsBefore) this.known.delete(sessionId);
      })
      .finally(() => {
        this.inFlight.delete(sessionId);
      });
    this.inFlight.set(sessionId, request);
    return request;
  }

  /**
   * Ask again about every session known so far. For a listener that has just
   * been (re)established: whatever changed while it was down was not heard.
   */
  refreshKnown(): void {
    for (const sessionId of [...this.known]) void this.refresh(sessionId);
  }

  /** Forget everything. For tests. */
  reset(): void {
    this.armed.clear();
    this.known.clear();
    this.eventCounts.clear();
    this.inFlight.clear();
    this.version++;
  }

  private set(sessionId: string, wakeup: SessionWakeup | null): void {
    if (!wakeup?.armed) {
      if (this.armed.delete(sessionId)) this.version++;
      return;
    }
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
