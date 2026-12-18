/**
 * Global listener for `session-status-changed` Tauri events.
 *
 * Updates four independent state stores on session completion:
 * 1. projectState  — aggregate view of all sessions in a project (project tiles)
 * 2. prState       — branch-specific PR creation workflow state (PR buttons)
 * 3. pushState     — branch-specific push workflow state (push operations)
 * 4. pullState     — branch-specific queued-pull state (pull footer row)
 *
 * Session lookups are delegated to the unified sessionRegistry for consistency.
 *
 * Busy state follows a snapshot-then-deltas model: the backend is the source
 * of truth, and this module hydrates the registry from the
 * `get_active_sessions` snapshot (on startup, on WebSocket reconnect via
 * transport.ts, on the page-lifecycle `cache-stale` resume signal, and — in
 * Tauri mode, which has neither of those — on window focus and a slow
 * interval), then applies `session-status-changed` deltas on top. Sessions
 * the snapshot proves dead are swept, and a swept session still rendering a pr/push
 * workflow chip is reconciled against its persisted terminal status — a
 * client that was offline through the whole completion missed both the
 * domain event and the terminal event, so the chip would otherwise stay
 * stuck in "Creating PR…" / "Pushing…". Unread state is the only client-local
 * busy-state signal left untouched.
 *
 * Completion outcomes are parsed and persisted by the backend at the terminal
 * transition (PR number, cleared PR status) and arrive as `pr-created` /
 * `push-completed` domain events emitted *before* the terminal
 * `session-status-changed` event. The handlers here are idempotent renderers
 * — they perform no writes, so any number of connected clients can process
 * the same events safely.
 *
 * `disconnected` sessions (Blox sessions that lost their connection mid-turn)
 * carry no live busy state, so they are tracked apart from the registry, in
 * `disconnectedSessionsStore`: added by their status event, dropped by any
 * other, and re-derived from the same snapshot. `session-reconcile-changed`
 * (where the backend's attempts to catch up with them stand) lands there too,
 * with its own `get_session_reconcile_states` snapshot taken whenever the
 * listener is established.
 *
 * `session-background-hold` is folded into projectState as a sub-state of a
 * running session, so the project row can say "waiting on background work"
 * instead of spinning generically for up to the hold cap. The hold also rides
 * on the `get_active_sessions` snapshot as `holding`, applied in the snapshot
 * loop for each running session hydration keeps, so a hold event missed while
 * this client was away is picked up by the next hydration.
 *
 * `session-wakeup-changed` lands in `sessionWakeupsStore`: a project session
 * that ended its turn to wait on repo sessions is `completed`, and the wait
 * is reported beside the status. It has no place in the `get_active_sessions`
 * snapshot (the session is not active), so the store asks per session.
 */

import { toast } from 'svelte-sonner';
import { isTauri, listenToEvent, type UnlistenFn } from '../transport';
import { invalidateBranchTimeline } from '../commands';
import * as commands from '../api/commands';
import {
  endPendingSession,
  pendingSessionStarted,
} from '../features/branches/branchSessionLaunch.svelte';
import { navigation } from '../features/layout/navigation.svelte';
import { projectStateStore } from '../stores/projectState.svelte';
import { prStateStore } from '../stores/prState.svelte';
import { pullStateStore } from '../stores/pullState.svelte';
import { pushStateStore } from '../stores/pushState.svelte';
import { sessionRegistry, type SessionType } from '../stores/sessionRegistry.svelte';
import { disconnectedSessionsStore } from '../stores/disconnectedSessions.svelte';
import { sessionWakeupsStore } from '../stores/sessionWakeups.svelte';
import { onRehydrate, signalRehydrate } from './rehydrateSignal';
import type {
  ActiveSessionInfo,
  PrCreatedPayload,
  PushCompletedPayload,
  Session,
  SessionBackgroundHoldPayload,
  SessionReconcileEvent,
  SessionStatus,
  SessionStatusPayload,
  SessionWakeupPayload,
} from '../types';

// Tauri windows re-hydrate on their own schedule (see listenForSessionStatus).
// Focus fires in bursts (every app switch), so return-to-window hydrations are
// rate-limited; the interval is the floor on how long a missed terminal event
// can leave a spinner stuck.
const REHYDRATE_INTERVAL_MS = 60_000;
const REHYDRATE_MIN_GAP_MS = 5_000;
let lastHydrationStartedAt = 0;

// Terminal deltas processed while a snapshot fetch is in flight are newer
// than that snapshot, which may still report the session as running — the
// register loop in hydrateActiveSessions must not resurrect them. Entries are
// keyed by arrival time so overlapping hydrations each compare against their
// own fetch start; the map is cleared once no fetch is in flight.
let hydrationFetchesInFlight = 0;
const terminalWhileFetching = new Map<string, number>();
// Every status delta processed while a snapshot fetch is in flight, by
// arrival time: the snapshot's `disconnected` rows must not re-add a session
// that has since moved on (a reconcile claiming it back to `running`), nor
// drop one that disconnected mid-fetch. Same lifetime as the map above.
const statusWhileFetching = new Map<string, number>();

// Reconcile events that arrived while a `get_session_reconcile_states` fetch
// was in flight, by session; newer than that snapshot. Cleared with the last
// fetch.
let reconcileFetchesInFlight = 0;
const reconcileWhileFetching = new Set<string>();

/** How long a "Force push skipped" toast is up: see `handleSkippedPush`. */
const SKIPPED_PUSH_TOAST_MS = 8_000;

export function listenForSessionStatus(): UnlistenFn {
  const unlistenEvents = listenToEvent<SessionStatusPayload>(
    'session-status-changed',
    handleSessionStatusChanged
  );
  const unlistenPrCreated = listenToEvent<PrCreatedPayload>('pr-created', handlePrCreated);
  const unlistenPushCompleted = listenToEvent<PushCompletedPayload>(
    'push-completed',
    handlePushCompleted
  );
  const unlistenBackgroundHold = listenToEvent<SessionBackgroundHoldPayload>(
    'session-background-hold',
    handleBackgroundHold
  );
  const unlistenWakeup = listenToEvent<SessionWakeupPayload>(
    'session-wakeup-changed',
    (payload) => sessionWakeupsStore.applyEvent(payload),
    {
      // Emitted on change only. A listener that has just come up (a
      // reconnected socket) asks again about the sessions it already knows;
      // one it has not met yet is asked about by the surface that shows it.
      onEstablished: () => sessionWakeupsStore.refreshKnown(),
    }
  );
  // In a desktop window the listener is established once, before any wake-up
  // is known, and events come from this Staged process alone. A wake-up
  // delivered or removed by another instance on the same database, or one
  // whose event the backend could not build, would read as waiting until
  // restart. Each rehydration re-reads the session statuses for the same
  // reason, so the armed wake-ups are asked about again then.
  const unlistenWakeupRehydrate = onRehydrate(() => sessionWakeupsStore.refreshArmed());
  const unlistenReconcile = listenToEvent<SessionReconcileEvent>(
    'session-reconcile-changed',
    handleReconcileChanged,
    {
      // Emitted on change only, so a client that wasn't listening (a fresh
      // window, a reconnected socket) asks where things stand, from inside the
      // hook that says the listener is live: nothing can fall between.
      onEstablished: () => void hydrateReconcileStates(),
    }
  );

  // Snapshot-then-deltas: hydrate now (app/page startup) and again after a
  // long hide (the page-lifecycle `cache-stale` resume signal). WebSocket
  // reconnects re-hydrate from transport.ts, next to the PR-poll interest
  // replay.
  void hydrateActiveSessions();
  const onCacheStale = () => void hydrateActiveSessions();
  window.addEventListener('cache-stale', onCacheStale);
  // A desktop window gets neither of those: `cache-stale` never fires in
  // Tauri mode and there is no socket to reconnect, so without its own
  // triggers it hydrates exactly once and a terminal event missed afterwards
  // (a session owned by another Staged instance on the shared DB, a row
  // finalized by the backend's dead-owner sweep) spins for the life of the
  // window.
  const unlistenRehydrate = isTauri ? listenForRehydrateTriggers() : () => {};

  return () => {
    unlistenRehydrate();
    window.removeEventListener('cache-stale', onCacheStale);
    unlistenEvents();
    unlistenPrCreated();
    unlistenPushCompleted();
    unlistenBackgroundHold();
    unlistenWakeup();
    unlistenWakeupRehydrate();
    unlistenReconcile();
  };
}

function listenForRehydrateTriggers(): UnlistenFn {
  const onReturn = () => {
    if (document.visibilityState === 'hidden') return;
    if (Date.now() - lastHydrationStartedAt < REHYDRATE_MIN_GAP_MS) return;
    void hydrateActiveSessions();
  };
  window.addEventListener('focus', onReturn);
  document.addEventListener('visibilitychange', onReturn);
  // A hidden (minimised, occluded) window skips the periodic tick so it is not
  // polling `get_active_sessions` for as long as it lives; `visibilitychange`
  // above does the catch-up hydration when it comes back.
  const interval = setInterval(() => {
    if (document.visibilityState === 'hidden') return;
    void hydrateActiveSessions();
  }, REHYDRATE_INTERVAL_MS);
  return () => {
    window.removeEventListener('focus', onReturn);
    document.removeEventListener('visibilitychange', onReturn);
    clearInterval(interval);
  };
}

/**
 * Fold a hold report into the project's busy state. The report carries the
 * project when the backend can resolve one; otherwise the registry answers for
 * sessions this client registered itself (pipeline sessions link no artifact).
 * A report for a session not tracked as running is dropped by the store — the
 * next hydration's snapshot carries the hold once the session is registered.
 */
function handleBackgroundHold(payload: SessionBackgroundHoldPayload): void {
  const projectId = payload.projectId ?? sessionRegistry.getProjectId(payload.sessionId);
  if (!projectId) return;
  projectStateStore.setSessionBackgroundHold(projectId, payload.sessionId, payload.holding);
}

function handleReconcileChanged(event: SessionReconcileEvent): void {
  if (reconcileFetchesInFlight > 0) reconcileWhileFetching.add(event.sessionId);
  disconnectedSessionsStore.applyReconcileEvent(event);
}

/**
 * Adopt the backend's current reconcile states. Exported for tests; the
 * listener runs it each time it is established.
 */
export async function hydrateReconcileStates(): Promise<void> {
  reconcileFetchesInFlight++;
  try {
    let states: SessionReconcileEvent[];
    try {
      states = await commands.getSessionReconcileStates();
    } catch (e) {
      console.error('Failed to fetch session reconcile states:', e);
      return;
    }
    disconnectedSessionsStore.applyReconcileSnapshot(states, (sessionId) =>
      reconcileWhileFetching.has(sessionId)
    );
  } finally {
    reconcileFetchesInFlight--;
    if (reconcileFetchesInFlight === 0) reconcileWhileFetching.clear();
  }
}

async function handleSessionStatusChanged(payload: SessionStatusPayload): Promise<void> {
  const {
    sessionId,
    status,
    errorMessage,
    branchId: eventBranchId,
    projectId: eventProjectId,
    sessionType,
  } = payload;

  if (hydrationFetchesInFlight > 0) {
    statusWhileFetching.set(sessionId, Date.now());
  }
  // Read before the clear below: whether this event ends a session this
  // client knew as disconnected.
  const wasDisconnected = disconnectedSessionsStore.isDisconnected(sessionId);
  if (status === 'disconnected') {
    disconnectedSessionsStore.markDisconnected(
      sessionId,
      eventProjectId ?? null,
      eventBranchId ?? null
    );
  } else {
    disconnectedSessionsStore.clear(sessionId);
  }

  if (status === 'running') pendingSessionStarted(sessionId);

  if (status === 'running' && eventProjectId) {
    sessionRegistry.register(
      sessionId,
      eventProjectId,
      (sessionType as SessionType) ?? 'other',
      eventBranchId
    );
    projectStateStore.addRunningSession(eventProjectId, sessionId);
    // A push or pull that was queued behind other branch work starts running
    // when the branch queue drains it; this event is the only signal of that.
    if (sessionType === 'push' && eventBranchId) {
      pushStateStore.markQueuedPushStarted(eventBranchId, sessionId);
      // Nothing announces a push when it is queued, so a client that didn't
      // launch it (another client, or "Rebase and force push" requested
      // elsewhere) first hears of it here.
      if (!pushStateStore.isPushInFlight(eventBranchId)) {
        void adoptUntrackedPush({ sessionId, branchId: eventBranchId });
      }
    }
    if (sessionType === 'pull' && eventBranchId) {
      pullStateStore.markQueuedPullStarted(eventBranchId, sessionId);
    }
    return;
  }

  if (status === 'disconnected') {
    // A Blox session whose local proxy connection was lost mid-turn: the
    // remote turn may still be running, but nothing here is connected to it.
    // Not terminal, so no completion handling (handleSessionEnd, PR/push/pull
    // outcomes, unread marking) — only drop the live busy state, and keep a
    // snapshot fetched before this event from re-registering it as running.
    if (hydrationFetchesInFlight > 0) {
      terminalWhileFetching.set(sessionId, Date.now());
    }
    if (eventBranchId) {
      invalidateBranchTimeline(eventBranchId);
    }
    sessionRegistry.cleanupSession(sessionId);
    return;
  }

  // `paused` is terminal for busy-state purposes: a session parked by a
  // provider rate limit is no longer running, and the snapshot in
  // `get_active_sessions` won't report it either.
  if (
    status === 'completed' ||
    status === 'paused' ||
    status === 'error' ||
    status === 'cancelled'
  ) {
    if (hydrationFetchesInFlight > 0) {
      terminalWhileFetching.set(sessionId, Date.now());
    }
    const adoption = pushAdoptions.get(sessionId);
    if (adoption) adoption.ended = true;
    // The session's placeholder ends with it, on whichever card has one. Its
    // row, if it left one, is in the timeline the invalidation below has the
    // card load.
    endPendingSession(sessionId);
    // Invalidate cached timeline for the branch affected by this session
    if (eventBranchId) {
      invalidateBranchTimeline(eventBranchId);
    }
    if (payload.dependencySkipped && sessionType === 'push' && eventBranchId) {
      // A skipped push never ran, so it was never registered: handleSessionEnd
      // would only warn about an unknown session and clean up nothing.
      handleSkippedPush(
        sessionId,
        eventBranchId,
        errorMessage ?? 'The session it was waiting on did not succeed.'
      );
      return;
    }
    handleSessionEnd(
      sessionId,
      status,
      errorMessage,
      settledByReconcile(payload, wasDisconnected)
        ? {
            projectId: eventProjectId,
            branchId: eventBranchId,
            sessionType: sessionType as SessionType | undefined,
          }
        : {}
    );
  }
}

/**
 * Whether a terminal event is reconcile settling a session that went
 * `disconnected`. That session was cleaned out of the registry when it
 * disconnected, so its completion handling has to come from the event — but
 * only for these: every other terminal event keeps to what this client saw
 * running, so a session it never registered (cancelled while queued, or
 * skipped for its dependency) still marks nothing unread. This client knew
 * the session as disconnected, or the event carries the session type, which
 * among terminal events only reconcile's settles and the dependency skip do.
 */
function settledByReconcile(payload: SessionStatusPayload, wasDisconnected: boolean): boolean {
  return wasDisconnected || (!!payload.sessionType && !payload.dependencySkipped);
}

// ---------------------------------------------------------------------------
// Snapshot hydration
// ---------------------------------------------------------------------------

/**
 * Hydrate the busy-state stores from the backend's `get_active_sessions`
 * snapshot.
 *
 * The snapshot is authoritative for *which* sessions are active: local
 * entries the backend no longer reports are swept, which is what heals a
 * stuck spinner after a missed terminal event. Per-session metadata prefers
 * what the client already knows: launch sites register pipeline (pr/push)
 * sessions with their real branch/project, which the snapshot cannot resolve
 * (they link no artifact). Snapshot entries the client has never seen are
 * applied with the same gating as the live `running` event: running, with a
 * resolved project. Queued sessions register when their own running event
 * arrives. Unread state is per-device UX state and is left untouched.
 *
 * Swept sessions that a workflow store is still rendering as in-progress are
 * reconciled against their persisted status once the snapshot window closes
 * (see `reconcileSweptWorkflowSession`). Active pushes on a branch whose push
 * chip is idle are adopted the same way (see `adoptUntrackedPush`).
 */
export async function hydrateActiveSessions(): Promise<void> {
  // Anything that happens while the fetch is in flight is newer than the
  // snapshot, in both directions: entries registered mid-fetch (optimistic
  // launch-site registrations) must not be swept, and sessions whose terminal
  // delta was processed mid-fetch must not be re-registered from the
  // snapshot's stale "running" claim. No further grace period is needed for
  // launch-site registrations: they land after the start IPC returns, by which
  // point the row exists and any snapshot fetched afterwards includes it.
  const fetchStartedAt = Date.now();
  lastHydrationStartedAt = fetchStartedAt;
  // Whatever else is pushed to this page checks itself at the same moments
  // (the session stream's health check).
  signalRehydrate();
  const sweptWorkflows: SweptWorkflowSession[] = [];
  const untrackedPushes = new Map<string, UntrackedPush>();
  hydrationFetchesInFlight++;
  try {
    let active: ActiveSessionInfo[];
    let disconnected: ActiveSessionInfo[];
    try {
      const snapshot = await commands.getActiveSessions();
      // `disconnected` rows are in the snapshot because they still hold
      // their branch, but nothing here is connected to them: like their
      // status event, they carry no live busy state, so a registered one is
      // swept and none is registered or adopted. They feed the disconnected
      // store instead.
      active = snapshot.filter((session) => session.status !== 'disconnected');
      disconnected = snapshot.filter((session) => session.status === 'disconnected');
    } catch (e) {
      console.error('Failed to fetch active-sessions snapshot:', e);
      return;
    }

    disconnectedSessionsStore.applySnapshot(
      disconnected.map(({ sessionId, projectId, branchId }) => ({
        sessionId,
        projectId,
        branchId,
      })),
      (sessionId) => (statusWhileFetching.get(sessionId) ?? 0) >= fetchStartedAt
    );

    const activeIds = new Set(active.map((session) => session.sessionId));
    for (const sessionId of sessionRegistry.getAllSessionIds()) {
      const registeredAt = sessionRegistry.getMetadata(sessionId)?.timestamp ?? 0;
      if (!activeIds.has(sessionId) && registeredAt < fetchStartedAt) {
        // Collect before cleanupSession, which destroys the registry metadata
        // the store lookups resolve the branch through. Both lookups only
        // answer for their own session id in its in-progress state, so
        // settled chips are never collected.
        const prBranchId = prStateStore.getBranchIdForSession(sessionId);
        if (prBranchId) sweptWorkflows.push({ sessionId, kind: 'pr', branchId: prBranchId });
        const pushBranchId = pushStateStore.getBranchIdForSession(sessionId);
        if (pushBranchId) sweptWorkflows.push({ sessionId, kind: 'push', branchId: pushBranchId });
        sessionRegistry.cleanupSession(sessionId);
      }
    }

    for (const session of active) {
      if ((terminalWhileFetching.get(session.sessionId) ?? 0) >= fetchStartedAt) continue;
      // One push per branch with an idle chip: the running one if any, else
      // the first queued (the snapshot is in creation order, which is the
      // order the branch queue drains in).
      if (
        session.sessionType === 'push' &&
        session.branchId &&
        !pushStateStore.isPushInFlight(session.branchId) &&
        (!untrackedPushes.has(session.branchId) || session.status === 'running')
      ) {
        untrackedPushes.set(session.branchId, {
          sessionId: session.sessionId,
          branchId: session.branchId,
        });
      }
      if (session.status !== 'running') continue;
      if (!session.projectId) continue;
      if (!sessionRegistry.getMetadata(session.sessionId)) {
        sessionRegistry.register(
          session.sessionId,
          session.projectId,
          (session.sessionType as SessionType) ?? 'other',
          session.branchId ?? undefined
        );
        projectStateStore.addRunningSession(session.projectId, session.sessionId);
      }
      // Whether new to this client or already registered: the hold event is
      // only emitted on change, so a hold entered (or withdrawn) while this
      // client wasn't listening is only ever learned from the snapshot.
      projectStateStore.setSessionBackgroundHold(
        session.projectId,
        session.sessionId,
        session.holding
      );
    }
  } finally {
    hydrationFetchesInFlight--;
    if (hydrationFetchesInFlight === 0) {
      terminalWhileFetching.clear();
      statusWhileFetching.clear();
    }
  }

  // Deliberately outside the in-flight window: the counter and the
  // `terminalWhileFetching` guard cover the snapshot fetch/apply only, and
  // these lookups must not extend it. Awaited so callers (and tests) can
  // observe the reconciliation.
  await Promise.all([
    ...sweptWorkflows.map(reconcileSweptWorkflowSession),
    ...Array.from(untrackedPushes.values(), adoptUntrackedPush),
  ]);
}

interface UntrackedPush {
  sessionId: string;
  branchId: string;
}

// Pushes `adoptUntrackedPush` is looking up. `ended` records a terminal event
// that arrived during the lookup, whose answer may then be stale.
const pushAdoptions = new Map<string, { ended: boolean }>();

/**
 * Show an active push this client never launched on its branch's push chip.
 *
 * Push sessions create no timeline artifact, so the chip is the only place a
 * push shows up, and only launch sites write it. Without this, a client that
 * reloads, reconnects, or watches from elsewhere shows no "Push queued",
 * Cancel, or "Pushing…" for a push it didn't start. That matters most for
 * the force push "Rebase and force push" queues: it runs later and on its
 * own, and meanwhile the PR button offers a second, plain push.
 *
 * The snapshot and the running event both lack the push flags (force and
 * no-verify), so this looks the session up (one `getSession` per untracked
 * push, normally zero). As in
 * `reconcileSweptWorkflowSession`, a thrown lookup paints nothing. A session
 * that has since finished is left to its terminal events, as is one whose
 * terminal event arrived during the lookup. Once adopted, the chip behaves
 * as if this client had launched the push.
 */
async function adoptUntrackedPush({ sessionId, branchId }: UntrackedPush): Promise<void> {
  if (pushAdoptions.has(sessionId)) return;
  const adoption = { ended: false };
  pushAdoptions.set(sessionId, adoption);
  let session: Session | null;
  try {
    session = await commands.getSession(sessionId);
  } catch (e) {
    console.error('Failed to look up untracked push session:', sessionId, e);
    return;
  } finally {
    pushAdoptions.delete(sessionId);
  }

  if (adoption.ended || !session || session.pipeline?.kind !== 'push') return;
  if (session.status !== 'queued' && session.status !== 'running') return;
  // Only running sessions are registered, so a registered one started during
  // the lookup even if the backend answered `queued`.
  const started = session.status === 'running' || sessionRegistry.getMetadata(sessionId) !== null;
  pushStateStore.trackPushIfIdle(
    branchId,
    sessionId,
    started ? 'pushing' : 'queued',
    session.pipeline.pushForce ?? false,
    session.pipeline.pushNoVerify ?? false
  );
}

interface SweptWorkflowSession {
  sessionId: string;
  kind: 'pr' | 'push';
  branchId: string;
}

/**
 * Heal a pr/push workflow chip whose session the sweep just proved dead.
 *
 * A client offline through a pipeline session's entire completion misses both
 * the `pr-created` / `push-completed` domain event and the terminal
 * `session-status-changed` event, so its chip is still rendering
 * "Creating PR…" / "Pushing…" for a session that finished long ago. The
 * delta-path reconcilers can't be reused here: they read the ordered event
 * stream, so `handlePrCompletion` would render "no PR URL was found" for a PR
 * that actually succeeded.
 *
 * Instead, look up the session's persisted status (one `getSession` per
 * genuinely stuck chip — normally zero) and, on `completed`, drop the stale
 * workflow state rather than re-deriving an outcome: the backend persisted
 * the real one at the terminal transition, so the branch row drives the chip
 * (PR number → created, none → idle) and the push chip returns to its
 * git-state-derived affordance. `error` / `cancelled` are unambiguous and
 * render the same copy as the delta path. Only a null row — the session is
 * genuinely gone — errors out as "Lost track of …"; a *thrown* lookup is a
 * transport failure and skips reconciliation entirely (see the catch below).
 *
 * Race safety comes from re-checking the tracked session id after the await:
 * a terminal delta clears it, and a relaunch replaces it — either way this
 * reconciliation is stale and skips. Overlapping hydrations can't
 * double-reconcile, since the first sweep removes the registry entry the
 * second's collection step resolves the branch through.
 */
async function reconcileSweptWorkflowSession({
  sessionId,
  kind,
  branchId,
}: SweptWorkflowSession): Promise<void> {
  let status: SessionStatus | null;
  try {
    status = (await commands.getSession(sessionId))?.status ?? null;
  } catch (e) {
    // A thrown lookup is a transport failure, not evidence about the session
    // — and this runs right after a WebSocket reconnect, when a hiccup is
    // most likely. The registry entry is already swept, so no later hydration
    // retries this branch; painting the sticky "Lost track of…" error here
    // would turn one failed round-trip into a permanent false failure. Leave
    // the chip in progress for the mounted card poller to heal instead, and
    // reserve the hard error for a lookup that proves the row is gone.
    console.error('Failed to look up swept workflow session:', sessionId, e);
    return;
  }

  const store = kind === 'pr' ? prStateStore : pushStateStore;
  if (store.getSessionId(branchId) !== sessionId) return;

  // The backend resumed it between the snapshot and this lookup — leave the
  // chip alone; its running event re-registers the session.
  if (status === 'running' || status === 'queued') return;
  // Not terminal: the remote turn may still be running, so the chip stays in
  // progress until the session ends or is stopped.
  if (status === 'disconnected') return;

  if (kind === 'pr') {
    if (status === 'completed') {
      prStateStore.clearPrState(branchId);
    } else if (status) {
      handlePrCompletion(branchId, status);
      prStateStore.clearSessionTracking(branchId);
    } else {
      prStateStore.setPrError(branchId, 'Lost track of PR creation session.');
      prStateStore.clearSessionTracking(branchId);
    }
  } else {
    if (status === 'completed') {
      // No `done` flash: this completion may be arbitrarily old, and the
      // outcome was already classified and persisted server-side.
      pushStateStore.clearPushState(branchId);
    } else if (status) {
      pushStateStore.setPushError(
        branchId,
        `Push session ${status === 'error' ? 'failed' : 'was cancelled'}.`
      );
      pushStateStore.clearSessionTracking(branchId);
    } else {
      pushStateStore.setPushError(branchId, 'Lost track of push session.');
      pushStateStore.clearSessionTracking(branchId);
    }
  }
}

// ---------------------------------------------------------------------------
// Completion sub-handlers (idempotent renderers — the backend owns the writes)
// ---------------------------------------------------------------------------

/**
 * Render a PR produced by a completed PR session. The backend already
 * persisted the PR number and kicked off a status refresh; the fresh status
 * arrives via the existing `pr-status-changed` event.
 */
function handlePrCreated(payload: PrCreatedPayload): void {
  prStateStore.setPrCreated(payload.branchId, payload.prUrl);
}

/** Render the backend-classified outcome of a completed push session. */
function handlePushCompleted(payload: PushCompletedPayload): void {
  if (payload.outcome === 'rejectedNonFastForward') {
    pushStateStore.setPushError(payload.branchId, '', true);
  } else {
    pushStateStore.setPushDone(payload.branchId);
    setTimeout(() => {
      pushStateStore.clearPushState(payload.branchId);
    }, 1_500);
  }
}

/** What a terminal status event says about its session. */
interface SessionEndContext {
  projectId?: string | null;
  branchId?: string | null;
  sessionType?: SessionType | null;
}

/**
 * Completion handling for a terminal status: unread marking and PR/push/pull
 * outcomes. The registry knows the sessions this client saw running; one that
 * went `disconnected` was cleaned out of it then, so when reconcile settles it
 * later the caller passes the event's own fields to stand in (see
 * `settledByReconcile`), and an empty context otherwise.
 */
function handleSessionEnd(
  sessionId: string,
  status: SessionStatus,
  errorMessage?: string | null,
  event: SessionEndContext = {}
) {
  const sessionProjectId = sessionRegistry.getProjectId(sessionId) ?? event.projectId ?? null;
  const sessionType = sessionRegistry.getType(sessionId) ?? event.sessionType ?? null;
  const branchId = sessionRegistry.getBranchId(sessionId) ?? event.branchId ?? null;
  const currentProjectId = navigation.selectedProjectId;

  if (!sessionProjectId && !sessionType && !branchId) {
    console.warn('Received completion event for unknown session ID', { sessionId, status });
  }

  // Mark project as unread if the user is currently viewing a different project.
  if (sessionProjectId && currentProjectId !== sessionProjectId) {
    projectStateStore.markAsUnread(sessionProjectId);
  }

  if (sessionType === 'pr' && branchId) {
    handlePrCompletion(branchId, status, errorMessage);
    prStateStore.clearSessionTracking(branchId);
  }

  if (sessionType === 'push' && branchId) {
    handlePushCompletion(branchId, status);
    pushStateStore.clearSessionTracking(branchId);
  }

  if (sessionType === 'pull' && branchId) {
    handlePullCompletion(branchId, status, errorMessage);
  }

  // Remove running state from projectStateStore and unregister from the registry.
  sessionRegistry.cleanupSession(sessionId);
}

/**
 * Report a queued push the backend skipped without running.
 *
 * "Rebase and force push" queues its push gated on the rebase; when the rebase
 * fails, is cancelled, or ends without finishing, the branch drain cancels the
 * push with the reason as its `errorMessage` (see `pipeline_dependency.rs`).
 * Only that skip emits a terminal event typed `push`, and the row never ran,
 * so it was never in the session registry and `handleSessionEnd` is bypassed
 * for it. Every client renders the same toast; the push chip is only cleared
 * where it tracks this session.
 */
function handleSkippedPush(sessionId: string, branchId: string, reason: string) {
  if (pushStateStore.getSessionId(branchId) === sessionId) {
    pushStateStore.clearPushState(branchId);
  }
  const toastId = toast.error('Force push skipped', {
    description: reason,
    duration: SKIPPED_PUSH_TOAST_MS,
  });
  // The toaster stops a toast's clock for as long as the pointer is over the
  // toast list. These land bottom right, one per skipped push, over the row
  // buttons of the card whose rebase just failed, which is where the pointer
  // goes next: to that row's Resume. There they never expired, and took the
  // click. Nothing on the toast needs acting on, so it goes when its time is
  // up wherever the pointer is.
  setTimeout(() => toast.dismiss(toastId), SKIPPED_PUSH_TOAST_MS);
}

/**
 * Release the pull row and report a failed pull.
 *
 * A queued pull is drained headless, so the status event is the only place its
 * failure surfaces: the backend ends an unpullable session in `error` with the
 * failing step's output (see `session_runner::aborted_pipeline_error`), and the
 * usual fix — rebase onto origin, or reset to origin — is the user's call. On
 * success the row simply disappears, since the branch is no longer behind.
 */
function handlePullCompletion(
  branchId: string,
  status: SessionStatus,
  errorMessage?: string | null
) {
  pullStateStore.clearPullState(branchId);
  if (status !== 'error') return;
  toast.error('Pull failed', {
    description: errorMessage ?? 'The queued pull could not fast-forward this branch.',
    duration: Infinity,
  });
}

/**
 * Reconcile PR workflow state with the terminal status event.
 *
 * The backend emits `pr-created` before the terminal event, so on a
 * successful completion the branch is already marked created by the time
 * this runs; a completed session whose branch is still not created means no
 * PR URL was found in the output.
 *
 * A session that ended in `error` with a message says why in the PR error
 * dialog: the pipeline stops itself, before any agent, when the checkout has
 * no local branch to push (see `prs/create_pr.rs`), and that reason is the
 * only thing that tells the user what to do.
 */
function handlePrCompletion(branchId: string, status: SessionStatus, errorMessage?: string | null) {
  if (status === 'completed') {
    if (prStateStore.getPrState(branchId)?.state !== 'created') {
      prStateStore.setPrError(
        branchId,
        'PR session completed but no PR URL was found in the output.'
      );
    }
  } else if (status === 'error' && errorMessage) {
    prStateStore.setPrError(branchId, errorMessage);
  } else {
    prStateStore.setPrError(
      branchId,
      `PR creation session ${interruptedSessionStatusLabel(status)}.`
    );
  }
}

/**
 * Reconcile push workflow state with the terminal status event.
 *
 * `push-completed` arrives before the terminal event and renders the
 * classified outcome; a branch still marked `pushing` here means that event
 * was missed, so fall back to the success rendering (the backend's default
 * classification when no rejection markers are present).
 */
function handlePushCompletion(branchId: string, status: SessionStatus) {
  if (status === 'completed') {
    if (pushStateStore.getPushState(branchId)?.state === 'pushing') {
      pushStateStore.setPushDone(branchId);
      setTimeout(() => {
        pushStateStore.clearPushState(branchId);
      }, 1_500);
    }
  } else {
    pushStateStore.setPushError(branchId, `Push session ${interruptedSessionStatusLabel(status)}.`);
  }
}

function interruptedSessionStatusLabel(status: SessionStatus): string {
  if (status === 'paused') return 'paused because of an API limit';
  if (status === 'error') return 'failed';
  return 'was cancelled';
}
