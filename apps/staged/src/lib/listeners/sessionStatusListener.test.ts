// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi, type Mock } from 'vitest';

/**
 * Busy-state hydration tests: the stores are hydrated from the
 * `get_active_sessions` snapshot (startup / reconnect / cache-stale), with
 * `session-status-changed` deltas applied on top.
 *
 * The rune-based stores can't be imported under plain vitest, so the registry
 * is replaced with a functional in-memory fake that mirrors the real
 * register/cleanup semantics. The disconnected-sessions store is the real one,
 * loaded with `$state` stubbed as identity.
 */

interface FakeMetadata {
  sessionId: string;
  projectId: string;
  branchId?: string;
  type: string;
  timestamp: number;
}

function createFakeRegistry(projectStateStore: {
  removeRunningSession: (projectId: string, sessionId: string) => void;
}) {
  const sessions = new Map<string, FakeMetadata>();
  return {
    sessions,
    register: vi.fn((sessionId: string, projectId: string, type: string, branchId?: string) => {
      sessions.set(sessionId, { sessionId, projectId, branchId, type, timestamp: Date.now() });
    }),
    getMetadata: (sessionId: string) => sessions.get(sessionId) ?? null,
    getAllSessionIds: () => Array.from(sessions.keys()),
    getProjectId: (sessionId: string) => sessions.get(sessionId)?.projectId ?? null,
    getBranchId: (sessionId: string) => sessions.get(sessionId)?.branchId ?? null,
    getType: (sessionId: string) => sessions.get(sessionId)?.type ?? null,
    unregister: vi.fn((sessionId: string) => {
      sessions.delete(sessionId);
    }),
    cleanupSession: vi.fn((sessionId: string) => {
      const projectId = sessions.get(sessionId)?.projectId;
      if (projectId) projectStateStore.removeRunningSession(projectId, sessionId);
      sessions.delete(sessionId);
    }),
    clear: () => sessions.clear(),
  };
}

/**
 * Workflow-store fake. The setters stay plain spies (tests assert on the
 * calls), but the two lookups the sweep depends on are backed by a real state
 * map so their validating semantics are exercised faithfully: a branch
 * resolves only for its own session id while still in the in-progress state.
 */
function createFakeWorkflowStore(
  registry: ReturnType<typeof createFakeRegistry>,
  inProgressState: 'creating' | 'pushing'
) {
  const states = new Map<string, { state: string; sessionId: string | null }>();
  return {
    states,
    getBranchIdForSession: vi.fn((sessionId: string) => {
      const branchId = registry.getBranchId(sessionId);
      if (!branchId) return null;
      const entry = states.get(branchId);
      return entry?.sessionId === sessionId && entry.state === inProgressState ? branchId : null;
    }),
    getSessionId: vi.fn((branchId: string) => states.get(branchId)?.sessionId ?? null),
  };
}

describe('sessionStatusListener busy-state hydration', () => {
  let getActiveSessions: ReturnType<typeof vi.fn>;
  let getSessionReconcileStates: ReturnType<typeof vi.fn>;
  let getSessionWakeups: ReturnType<typeof vi.fn>;
  let getSession: ReturnType<typeof vi.fn>;
  let invalidateBranchTimeline: ReturnType<typeof vi.fn>;
  let getFreshSessionMessages: ReturnType<typeof vi.fn>;
  let updateBranchPr: ReturnType<typeof vi.fn>;
  let refreshPrStatus: ReturnType<typeof vi.fn>;
  let clearBranchPrStatus: ReturnType<typeof vi.fn>;
  let toastError: ReturnType<typeof vi.fn>;
  let toastDismiss: ReturnType<typeof vi.fn>;
  let listenToEvent: ReturnType<typeof vi.fn>;
  let unlistenEvents: ReturnType<typeof vi.fn>;
  let eventCallbacks: Map<string, (payload: unknown) => void>;
  let projectStateStore: {
    addRunningSession: ReturnType<typeof vi.fn>;
    removeRunningSession: Mock<(projectId: string, sessionId: string) => void>;
    markAsUnread: ReturnType<typeof vi.fn>;
    setSessionBackgroundHold: ReturnType<typeof vi.fn>;
  };
  let prStateStore: ReturnType<typeof createFakeWorkflowStore> & {
    clearSessionTracking: ReturnType<typeof vi.fn>;
    setPrCreated: ReturnType<typeof vi.fn>;
    setPrError: ReturnType<typeof vi.fn>;
    clearPrState: ReturnType<typeof vi.fn>;
    getPrState: ReturnType<typeof vi.fn>;
  };
  let pushStateStore: ReturnType<typeof createFakeWorkflowStore> & {
    clearSessionTracking: ReturnType<typeof vi.fn>;
    markQueuedPushStarted: ReturnType<typeof vi.fn>;
    setPushDone: ReturnType<typeof vi.fn>;
    setPushError: ReturnType<typeof vi.fn>;
    clearPushState: ReturnType<typeof vi.fn>;
    getPushState: ReturnType<typeof vi.fn>;
    isPushInFlight: ReturnType<typeof vi.fn>;
    trackPushIfIdle: ReturnType<typeof vi.fn>;
  };
  let sessionRegistry: ReturnType<typeof createFakeRegistry>;

  beforeEach(() => {
    vi.resetModules();
    vi.useFakeTimers({ now: 1_000 });

    vi.stubGlobal('$state', (value: unknown) => value);
    getActiveSessions = vi.fn().mockResolvedValue([]);
    getSessionReconcileStates = vi.fn().mockResolvedValue([]);
    // The armed wake-ups among the sessions asked about: none.
    getSessionWakeups = vi.fn().mockResolvedValue({});
    getSession = vi.fn().mockResolvedValue(null);
    invalidateBranchTimeline = vi.fn();
    getFreshSessionMessages = vi.fn().mockResolvedValue([]);
    updateBranchPr = vi.fn().mockResolvedValue(undefined);
    refreshPrStatus = vi.fn().mockResolvedValue(undefined);
    clearBranchPrStatus = vi.fn().mockResolvedValue(undefined);
    // Each toast gets an id, as sonner gives one.
    toastError = vi.fn(() => `toast-${toastError.mock.calls.length}`);
    toastDismiss = vi.fn();
    unlistenEvents = vi.fn();
    eventCallbacks = new Map();
    listenToEvent = vi.fn(
      (
        event: string,
        callback: (payload: unknown) => void,
        _options?: { onEstablished?: () => void }
      ) => {
        eventCallbacks.set(event, callback);
        return unlistenEvents;
      }
    );
    projectStateStore = {
      addRunningSession: vi.fn(),
      removeRunningSession: vi.fn<(projectId: string, sessionId: string) => void>(),
      markAsUnread: vi.fn(),
      setSessionBackgroundHold: vi.fn(),
    };
    sessionRegistry = createFakeRegistry(projectStateStore);
    prStateStore = {
      ...createFakeWorkflowStore(sessionRegistry, 'creating'),
      clearSessionTracking: vi.fn(),
      setPrCreated: vi.fn(),
      setPrError: vi.fn(),
      clearPrState: vi.fn(),
      getPrState: vi.fn().mockReturnValue(undefined),
    };
    const pushWorkflowStore = createFakeWorkflowStore(sessionRegistry, 'pushing');
    pushStateStore = {
      ...pushWorkflowStore,
      clearSessionTracking: vi.fn(),
      markQueuedPushStarted: vi.fn(),
      setPushDone: vi.fn(),
      setPushError: vi.fn(),
      clearPushState: vi.fn(),
      getPushState: vi.fn().mockReturnValue(undefined),
      isPushInFlight: vi.fn((branchId: string) => {
        const state = pushWorkflowStore.states.get(branchId)?.state;
        return state === 'queued' || state === 'pushing';
      }),
      trackPushIfIdle: vi.fn(),
    };

    vi.doMock('../transport', () => ({ isTauri: true, listenToEvent }));
    vi.doMock('../commands', () => ({
      getActiveSessions,
      getSessionReconcileStates,
      getSessionWakeups,
      invalidateBranchTimeline,
      getSession,
      getFreshSessionMessages,
      updateBranchPr,
      refreshPrStatus,
      clearBranchPrStatus,
    }));
    vi.doMock('../features/layout/navigation.svelte', () => ({
      navigation: { selectedProjectId: null },
    }));
    vi.doMock('../stores/projectState.svelte', () => ({ projectStateStore }));
    vi.doMock('../stores/prState.svelte', () => ({ prStateStore }));
    vi.doMock('../stores/pushState.svelte', () => ({ pushStateStore }));
    vi.doMock('../stores/pullState.svelte', () => ({
      pullStateStore: {
        markQueuedPullStarted: vi.fn(),
        clearPullState: vi.fn(),
      },
    }));
    vi.doMock('svelte-sonner', () => ({ toast: { error: toastError, dismiss: toastDismiss } }));
    vi.doMock('../stores/sessionRegistry.svelte', () => ({ sessionRegistry }));
  });

  afterEach(() => {
    vi.doUnmock('../transport');
    vi.doUnmock('../commands');
    vi.doUnmock('../features/layout/navigation.svelte');
    vi.doUnmock('../stores/projectState.svelte');
    vi.doUnmock('../stores/prState.svelte');
    vi.doUnmock('../stores/pushState.svelte');
    vi.doUnmock('../stores/pullState.svelte');
    vi.doUnmock('svelte-sonner');
    vi.doUnmock('../stores/sessionRegistry.svelte');
    vi.unstubAllGlobals();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('registers unseen running sessions and applies event-path gating to the snapshot', async () => {
    getActiveSessions.mockResolvedValue([
      {
        sessionId: 'running-1',
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'commit',
        status: 'running',
      },
      {
        sessionId: 'queued-1',
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'commit',
        status: 'queued',
      },
      {
        sessionId: 'unresolved-1',
        projectId: null,
        branchId: null,
        sessionType: 'pr',
        status: 'running',
      },
      {
        sessionId: 'untyped-1',
        projectId: 'project-2',
        branchId: null,
        sessionType: null,
        status: 'running',
      },
    ]);

    const { hydrateActiveSessions } = await import('./sessionStatusListener');
    await hydrateActiveSessions();

    expect(sessionRegistry.register.mock.calls).toEqual([
      ['running-1', 'project-1', 'commit', 'branch-1'],
      ['untyped-1', 'project-2', 'other', undefined],
    ]);
    expect(projectStateStore.addRunningSession.mock.calls).toEqual([
      ['project-1', 'running-1'],
      ['project-2', 'untyped-1'],
    ]);
  });

  it('keeps existing local metadata for sessions the snapshot also reports', async () => {
    // A pipeline (pr) session registered at launch with its real branch and
    // project — the snapshot reports it running but with the same id; local
    // knowledge must win.
    sessionRegistry.sessions.set('pr-1', {
      sessionId: 'pr-1',
      projectId: 'project-1',
      branchId: 'branch-1',
      type: 'pr',
      timestamp: 500,
    });
    getActiveSessions.mockResolvedValue([
      {
        sessionId: 'pr-1',
        projectId: 'project-1',
        branchId: null,
        sessionType: 'other',
        status: 'running',
      },
    ]);

    const { hydrateActiveSessions } = await import('./sessionStatusListener');
    await hydrateActiveSessions();

    expect(sessionRegistry.register).not.toHaveBeenCalled();
    expect(sessionRegistry.cleanupSession).not.toHaveBeenCalled();
    expect(projectStateStore.addRunningSession).not.toHaveBeenCalled();
    expect(sessionRegistry.getMetadata('pr-1')).toMatchObject({ branchId: 'branch-1', type: 'pr' });
  });

  it('sweeps local entries the backend no longer reports as active', async () => {
    // A running entry whose terminal event this client missed — this is the
    // stuck-spinner case the snapshot heals.
    sessionRegistry.sessions.set('gone-1', {
      sessionId: 'gone-1',
      projectId: 'project-1',
      type: 'commit',
      timestamp: 500,
    });
    getActiveSessions.mockResolvedValue([]);

    const { hydrateActiveSessions } = await import('./sessionStatusListener');
    await hydrateActiveSessions();

    expect(sessionRegistry.cleanupSession).toHaveBeenCalledWith('gone-1');
    expect(projectStateStore.removeRunningSession).toHaveBeenCalledWith('project-1', 'gone-1');
    expect(sessionRegistry.getMetadata('gone-1')).toBeNull();
  });

  it('sweeps a registered session the snapshot reports as disconnected', async () => {
    // Its `disconnected` event was missed: the row still holds its branch, so
    // the snapshot carries it, but no live busy state may remain.
    sessionRegistry.sessions.set('blox-1', {
      sessionId: 'blox-1',
      projectId: 'project-1',
      type: 'commit',
      timestamp: 500,
    });
    getActiveSessions.mockResolvedValue([
      {
        sessionId: 'blox-1',
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'commit',
        status: 'disconnected',
        holding: false,
      },
    ]);

    const { hydrateActiveSessions } = await import('./sessionStatusListener');
    await hydrateActiveSessions();

    expect(sessionRegistry.cleanupSession).toHaveBeenCalledWith('blox-1');
    expect(sessionRegistry.register).not.toHaveBeenCalled();
    expect(projectStateStore.setSessionBackgroundHold).not.toHaveBeenCalled();
  });

  it('does not sweep entries registered while the snapshot fetch was in flight', async () => {
    sessionRegistry.sessions.set('stale-1', {
      sessionId: 'stale-1',
      projectId: 'project-1',
      type: 'commit',
      timestamp: 500,
    });
    vi.setSystemTime(2_000);
    getActiveSessions.mockImplementation(async () => {
      // An optimistic launch-site registration racing the fetch: the session
      // is newer than the snapshot, so the sweep must keep it.
      sessionRegistry.register('launched-mid-fetch', 'project-2', 'commit', 'branch-2');
      return [];
    });

    const { hydrateActiveSessions } = await import('./sessionStatusListener');
    await hydrateActiveSessions();

    expect(sessionRegistry.cleanupSession).toHaveBeenCalledWith('stale-1');
    expect(sessionRegistry.cleanupSession).not.toHaveBeenCalledWith('launched-mid-fetch');
    expect(sessionRegistry.getMetadata('launched-mid-fetch')).not.toBeNull();
  });

  it('does not re-register sessions whose terminal delta arrived while the fetch was in flight', async () => {
    const { listenForSessionStatus, hydrateActiveSessions } =
      await import('./sessionStatusListener');
    listenForSessionStatus();
    await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

    // A session running and registered via the delta path...
    eventCallbacks.get('session-status-changed')?.({
      sessionId: 'racy-1',
      status: 'running',
      projectId: 'project-1',
      branchId: 'branch-1',
      sessionType: 'commit',
    });
    expect(sessionRegistry.getMetadata('racy-1')).not.toBeNull();

    vi.setSystemTime(2_000);
    getActiveSessions.mockImplementation(async () => {
      // ...whose terminal delta lands while a snapshot that still reports it
      // running is in flight. The register loop must not resurrect it from
      // the stale snapshot — that would recreate the stuck spinner.
      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'racy-1',
        status: 'completed',
        branchId: 'branch-1',
      });
      return [
        {
          sessionId: 'racy-1',
          projectId: 'project-1',
          branchId: 'branch-1',
          sessionType: 'commit',
          status: 'running',
          holding: true,
        },
      ];
    });

    sessionRegistry.register.mockClear();
    projectStateStore.addRunningSession.mockClear();
    await hydrateActiveSessions();

    expect(sessionRegistry.register).not.toHaveBeenCalled();
    expect(projectStateStore.addRunningSession).not.toHaveBeenCalled();
    expect(projectStateStore.setSessionBackgroundHold).not.toHaveBeenCalled();
    expect(sessionRegistry.getMetadata('racy-1')).toBeNull();
  });

  it('drops a disconnected session without running completion handling, and keeps a stale snapshot from resurrecting it', async () => {
    const { listenForSessionStatus, hydrateActiveSessions } =
      await import('./sessionStatusListener');
    listenForSessionStatus();
    await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

    eventCallbacks.get('session-status-changed')?.({
      sessionId: 'blox-1',
      status: 'running',
      projectId: 'project-1',
      branchId: 'branch-1',
      sessionType: 'pr',
    });
    expect(sessionRegistry.getMetadata('blox-1')).not.toBeNull();

    vi.setSystemTime(2_000);
    getActiveSessions.mockImplementation(async () => {
      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'blox-1',
        status: 'disconnected',
        branchId: 'branch-1',
      });
      return [
        {
          sessionId: 'blox-1',
          projectId: 'project-1',
          branchId: 'branch-1',
          sessionType: 'pr',
          status: 'running',
          holding: false,
        },
      ];
    });

    sessionRegistry.register.mockClear();
    projectStateStore.addRunningSession.mockClear();
    invalidateBranchTimeline.mockClear();
    await hydrateActiveSessions();

    // The spinner is cleared and the timeline refetched...
    expect(invalidateBranchTimeline).toHaveBeenCalledWith('branch-1');
    expect(sessionRegistry.cleanupSession).toHaveBeenCalledWith('blox-1');
    expect(projectStateStore.removeRunningSession).toHaveBeenCalledWith('project-1', 'blox-1');
    // ...but it is not a completion: the PR chip, unread state and outcome
    // handling are all left alone, and the stale snapshot does not re-register it.
    expect(prStateStore.setPrError).not.toHaveBeenCalled();
    expect(prStateStore.clearSessionTracking).not.toHaveBeenCalled();
    expect(projectStateStore.markAsUnread).not.toHaveBeenCalled();
    expect(sessionRegistry.register).not.toHaveBeenCalled();
    expect(projectStateStore.addRunningSession).not.toHaveBeenCalled();
    expect(sessionRegistry.getMetadata('blox-1')).toBeNull();
  });

  describe('a disconnected session reconcile settles later', () => {
    async function disconnect(sessionId: string, sessionType: string) {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      const emit = eventCallbacks.get('session-status-changed')!;
      emit({
        sessionId,
        status: 'running',
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType,
      });
      emit({ sessionId, status: 'disconnected', projectId: 'project-1', branchId: 'branch-1' });
      // The disconnect cleaned it out of the registry.
      expect(sessionRegistry.getMetadata(sessionId)).toBeNull();
      return emit;
    }

    it('still marks the project unread and settles the PR chip from the event', async () => {
      const emit = await disconnect('blox-pr', 'pr');

      emit({
        sessionId: 'blox-pr',
        status: 'completed',
        completionReason: null,
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'pr',
      });

      expect(projectStateStore.markAsUnread).toHaveBeenCalledWith('project-1');
      expect(prStateStore.setPrError).toHaveBeenCalledWith(
        'branch-1',
        'PR session completed but no PR URL was found in the output.'
      );
      expect(prStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
    });

    it('settles a cancelled push as a cancellation, not a skipped force push', async () => {
      const emit = await disconnect('blox-push', 'push');

      // No completion reason either: only the explicit flag marks a skip.
      emit({
        sessionId: 'blox-push',
        status: 'cancelled',
        errorMessage: "Staged couldn't tell whether this turn finished on the workstation",
        completionReason: null,
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'push',
      });

      expect(toastError).not.toHaveBeenCalled();
      expect(pushStateStore.setPushError).toHaveBeenCalledWith(
        'branch-1',
        'Push session was cancelled.'
      );
      expect(pushStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
      expect(projectStateStore.markAsUnread).toHaveBeenCalledWith('project-1');
    });

    it('settles from the event for a client that only knew the session as disconnected', async () => {
      const emit = await disconnect('blox-pr', 'pr');

      // A settle without the session type (any terminal emit for the row)
      // still counts: this client saw it disconnect.
      emit({
        sessionId: 'blox-pr',
        status: 'error',
        errorMessage: 'boom',
        projectId: 'project-1',
        branchId: 'branch-1',
      });

      expect(projectStateStore.markAsUnread).toHaveBeenCalledWith('project-1');
    });

    it('settles from the event on a client that never saw the session', async () => {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

      eventCallbacks.get('session-status-changed')!({
        sessionId: 'blox-pr',
        status: 'completed',
        completionReason: null,
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'pr',
      });

      expect(projectStateStore.markAsUnread).toHaveBeenCalledWith('project-1');
      expect(prStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
    });

    it('keeps other terminal events for unregistered sessions out of unread', async () => {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      const consoleWarn = vi.spyOn(console, 'warn').mockImplementation(() => {});

      // A queued session cancelled before it ran: the event names its project
      // and branch, but this client never registered it.
      eventCallbacks.get('session-status-changed')!({
        sessionId: 'queued-1',
        status: 'cancelled',
        completionReason: 'interrupted',
        projectId: 'project-1',
        branchId: 'branch-1',
      });

      expect(projectStateStore.markAsUnread).not.toHaveBeenCalled();
      expect(consoleWarn).toHaveBeenCalled();
    });
  });

  describe('disconnected sessions', () => {
    const disconnectedRow = (sessionId: string, projectId: string) => ({
      sessionId,
      projectId,
      branchId: `branch-of-${sessionId}`,
      sessionType: 'commit',
      status: 'disconnected',
      holding: false,
    });

    const reconcileEvent = (
      sessionId: string,
      phase: 'checking' | 'stopping' | 'waiting' | 'idle',
      overrides: Record<string, unknown> = {}
    ) => ({
      sessionId,
      branchId: 'branch-1',
      projectId: 'project-1',
      phase,
      reason: null,
      attempts: 1,
      nextAttemptAt: null,
      ...overrides,
    });

    async function load() {
      const listener = await import('./sessionStatusListener');
      const { disconnectedSessionsStore } = await import('../stores/disconnectedSessions.svelte');
      return { ...listener, store: disconnectedSessionsStore };
    }

    it('tracks a disconnected status event per project and drops it on the next status', async () => {
      const { listenForSessionStatus, store } = await load();
      listenForSessionStatus();
      const emit = eventCallbacks.get('session-status-changed')!;

      emit({
        sessionId: 'blox-1',
        status: 'disconnected',
        projectId: 'project-1',
        branchId: 'branch-1',
      });
      expect(store.isDisconnected('blox-1')).toBe(true);
      expect(store.hasDisconnectedSessions('project-1')).toBe(true);
      expect(store.hasDisconnectedSessions('project-2')).toBe(false);

      // A live reattach: back to running, so no longer disconnected.
      emit({
        sessionId: 'blox-1',
        status: 'running',
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'commit',
      });
      expect(store.isDisconnected('blox-1')).toBe(false);
      expect(store.hasDisconnectedSessions('project-1')).toBe(false);
    });

    it('adopts the snapshot’s disconnected rows as the whole set', async () => {
      const { hydrateActiveSessions, store } = await load();
      store.markDisconnected('settled-1', 'project-1', 'branch-x');
      getActiveSessions.mockResolvedValue([disconnectedRow('blox-1', 'project-2')]);

      await hydrateActiveSessions();

      expect(store.sessionsForProject('project-2')).toEqual(['blox-1']);
      // Its terminal event was missed; the snapshot no longer carries it.
      expect(store.isDisconnected('settled-1')).toBe(false);
      // Still never live busy state.
      expect(sessionRegistry.register).not.toHaveBeenCalled();
    });

    it('lets a status event that lands mid-fetch beat the snapshot', async () => {
      const { listenForSessionStatus, hydrateActiveSessions, store } = await load();
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      const emit = eventCallbacks.get('session-status-changed')!;
      emit({ sessionId: 'blox-1', status: 'disconnected', projectId: 'project-1' });

      vi.setSystemTime(2_000);
      getActiveSessions.mockImplementation(async () => {
        // blox-1 settles, and blox-2 disconnects, while a snapshot taken
        // before either is in flight.
        emit({ sessionId: 'blox-1', status: 'completed' });
        emit({ sessionId: 'blox-2', status: 'disconnected', projectId: 'project-1' });
        return [disconnectedRow('blox-1', 'project-1')];
      });
      await hydrateActiveSessions();

      expect(store.isDisconnected('blox-1')).toBe(false);
      expect(store.isDisconnected('blox-2')).toBe(true);
    });

    it('follows reconcile events, dropping a session’s state on idle', async () => {
      const { listenForSessionStatus, store } = await load();
      listenForSessionStatus();
      const emit = eventCallbacks.get('session-reconcile-changed')!;

      emit(reconcileEvent('blox-1', 'checking'));
      expect(store.getReconcileState('blox-1')?.phase).toBe('checking');

      const waiting = reconcileEvent('blox-1', 'waiting', {
        reason: { kind: 'suspended', message: 'workspace is suspended' },
        nextAttemptAt: 61_000,
      });
      emit(waiting);
      expect(store.getReconcileState('blox-1')).toEqual(waiting);

      emit(reconcileEvent('blox-1', 'idle'));
      expect(store.getReconcileState('blox-1')).toBeNull();
    });

    it('hydrates reconcile states each time the listener is established', async () => {
      const { listenForSessionStatus, store } = await load();
      getSessionReconcileStates.mockResolvedValue([reconcileEvent('blox-1', 'waiting')]);
      listenForSessionStatus();

      const call = listenToEvent.mock.calls.find(
        ([event]) => event === 'session-reconcile-changed'
      );
      call?.[2]?.onEstablished?.();
      await vi.waitFor(() => expect(store.getReconcileState('blox-1')?.phase).toBe('waiting'));
    });

    it('keeps a reconcile event that lands mid-fetch over the snapshot', async () => {
      const { listenForSessionStatus, hydrateReconcileStates, store } = await load();
      listenForSessionStatus();
      const emit = eventCallbacks.get('session-reconcile-changed')!;
      emit(reconcileEvent('stale-1', 'waiting'));

      getSessionReconcileStates.mockImplementation(async () => {
        emit(reconcileEvent('blox-1', 'checking'));
        return [reconcileEvent('blox-1', 'waiting')];
      });
      await hydrateReconcileStates();

      expect(store.getReconcileState('blox-1')?.phase).toBe('checking');
      // Not in the snapshot and no event mid-fetch: settled since.
      expect(store.getReconcileState('stale-1')).toBeNull();
    });

    it('leaves reconcile state untouched when the snapshot fetch fails', async () => {
      const { listenForSessionStatus, hydrateReconcileStates, store } = await load();
      listenForSessionStatus();
      eventCallbacks.get('session-reconcile-changed')!(reconcileEvent('blox-1', 'waiting'));
      vi.spyOn(console, 'error').mockImplementation(() => {});
      getSessionReconcileStates.mockRejectedValue(new Error('offline'));

      await hydrateReconcileStates();

      expect(store.getReconcileState('blox-1')?.phase).toBe('waiting');
    });
  });

  it('lets a later hydration register a session terminated during an earlier fetch', async () => {
    const { listenForSessionStatus, hydrateActiveSessions } =
      await import('./sessionStatusListener');
    listenForSessionStatus();
    await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

    vi.setSystemTime(2_000);
    getActiveSessions.mockImplementation(async () => {
      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'racy-1',
        status: 'completed',
        branchId: 'branch-1',
      });
      return [];
    });
    await hydrateActiveSessions();

    // The session was resumed backend-side after the terminal event: a fresh
    // snapshot legitimately reports it running again, and the guard from the
    // settled hydration must not suppress it.
    vi.setSystemTime(3_000);
    getActiveSessions.mockResolvedValue([
      {
        sessionId: 'racy-1',
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'commit',
        status: 'running',
      },
    ]);
    await hydrateActiveSessions();

    expect(sessionRegistry.register).toHaveBeenCalledWith(
      'racy-1',
      'project-1',
      'commit',
      'branch-1'
    );
    expect(sessionRegistry.getMetadata('racy-1')).not.toBeNull();
  });

  it('leaves state untouched when the snapshot fetch fails', async () => {
    sessionRegistry.sessions.set('running-1', {
      sessionId: 'running-1',
      projectId: 'project-1',
      type: 'commit',
      timestamp: 500,
    });
    getActiveSessions.mockRejectedValue(new Error('store not ready'));
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});

    const { hydrateActiveSessions } = await import('./sessionStatusListener');
    await hydrateActiveSessions();

    expect(sessionRegistry.cleanupSession).not.toHaveBeenCalled();
    expect(sessionRegistry.getMetadata('running-1')).not.toBeNull();
    expect(consoleError).toHaveBeenCalled();
  });

  it('hydrates on start, re-hydrates on cache-stale, and detaches on unlisten', async () => {
    const { listenForSessionStatus } = await import('./sessionStatusListener');

    const unlisten = listenForSessionStatus();
    expect(listenToEvent).toHaveBeenCalledWith('session-status-changed', expect.any(Function));
    expect(listenToEvent).toHaveBeenCalledWith('pr-created', expect.any(Function));
    expect(listenToEvent).toHaveBeenCalledWith('push-completed', expect.any(Function));
    await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

    window.dispatchEvent(new CustomEvent('cache-stale'));
    await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(2));

    unlisten();
    // status, pr-created, push-completed, background-hold, reconcile, wake-up.
    expect(unlistenEvents).toHaveBeenCalledTimes(6);
    window.dispatchEvent(new CustomEvent('cache-stale'));
    expect(getActiveSessions).toHaveBeenCalledTimes(2);
  });

  // -------------------------------------------------------------------------
  // Tauri re-hydration: a desktop window has no reconnect and no `cache-stale`
  // resume signal, so it re-hydrates on return to the window and on a slow
  // interval, or a missed terminal event would spin for the life of the window.
  // -------------------------------------------------------------------------

  describe('tauri re-hydration triggers', () => {
    it('re-hydrates on focus, rate-limited, and on the interval; detaches on unlisten', async () => {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      const unlisten = listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

      // Focus right after the startup hydration is within the minimum gap.
      window.dispatchEvent(new Event('focus'));
      expect(getActiveSessions).toHaveBeenCalledTimes(1);

      vi.advanceTimersByTime(5_000);
      window.dispatchEvent(new Event('focus'));
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(2));

      vi.advanceTimersByTime(60_000);
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(3));

      unlisten();
      vi.advanceTimersByTime(60_000);
      window.dispatchEvent(new Event('focus'));
      document.dispatchEvent(new Event('visibilitychange'));
      expect(getActiveSessions).toHaveBeenCalledTimes(3);
    });

    it('re-hydrates when the document becomes visible, not when it hides', async () => {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      vi.advanceTimersByTime(5_000);

      Object.defineProperty(document, 'visibilityState', { value: 'hidden', configurable: true });
      document.dispatchEvent(new Event('visibilitychange'));
      expect(getActiveSessions).toHaveBeenCalledTimes(1);

      Object.defineProperty(document, 'visibilityState', { value: 'visible', configurable: true });
      document.dispatchEvent(new Event('visibilitychange'));
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(2));
    });

    it('announces every hydration, for whatever else checks itself at those moments', async () => {
      const { onRehydrate } = await import('./rehydrateSignal');
      const announced = vi.fn();
      const stop = onRehydrate(announced);
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      // Startup.
      expect(announced).toHaveBeenCalledTimes(1);

      // A return to the window, past the minimum gap.
      vi.advanceTimersByTime(5_000);
      window.dispatchEvent(new Event('focus'));
      expect(announced).toHaveBeenCalledTimes(2);

      // The interval.
      vi.advanceTimersByTime(60_000);
      expect(announced).toHaveBeenCalledTimes(3);

      stop();
      vi.advanceTimersByTime(60_000);
      expect(announced).toHaveBeenCalledTimes(3);
    });

    it('installs no triggers outside Tauri mode', async () => {
      vi.doMock('../transport', () => ({ isTauri: false, listenToEvent }));
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

      vi.advanceTimersByTime(65_000);
      window.dispatchEvent(new Event('focus'));
      expect(getActiveSessions).toHaveBeenCalledTimes(1);
    });
  });

  // -------------------------------------------------------------------------
  // Wake-ups: reported beside the status of a session that waits on repo
  // sessions. The event carries the wake-up as it is now; the store keeps it.
  // -------------------------------------------------------------------------

  describe('session wake-ups', () => {
    const armed = {
      armed: true,
      mode: 'all',
      targetSessionIds: ['child-1', 'child-2'],
      checkInAt: 9_000,
      armedAt: 1_000,
    };
    const none = { armed: false, mode: null, targetSessionIds: [], checkInAt: null, armedAt: null };

    async function load() {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      const { sessionWakeupsStore } = await import('../stores/sessionWakeups.svelte');
      return { listenForSessionStatus, store: sessionWakeupsStore };
    }

    it('keeps the wake-up an event reports and drops it when one says it is gone', async () => {
      const { listenForSessionStatus, store } = await load();
      listenForSessionStatus();
      const emit = eventCallbacks.get('session-wakeup-changed')!;

      emit({ sessionId: 'project-session-1', projectId: 'project-1', ...armed });
      expect(store.get('project-session-1')).toEqual(armed);

      // Delivered, stopped by the user, or its session removed.
      emit({ sessionId: 'project-session-1', projectId: 'project-1', ...none });
      expect(store.get('project-session-1')).toBeNull();
      // The events were enough: nothing was asked for.
      await Promise.resolve();
      expect(getSessionWakeups).not.toHaveBeenCalled();
    });

    it('asks again about the sessions it knows each time the listener is established', async () => {
      const { listenForSessionStatus, store } = await load();
      listenForSessionStatus();
      eventCallbacks.get('session-wakeup-changed')!({
        sessionId: 'project-session-1',
        projectId: 'project-1',
        ...armed,
      });

      // The stream dropped, and the wake-up was delivered while it was down.
      const call = listenToEvent.mock.calls.find(([event]) => event === 'session-wakeup-changed');
      call?.[2]?.onEstablished?.();
      await vi.waitFor(() => expect(store.get('project-session-1')).toBeNull());
      expect(getSessionWakeups.mock.calls).toEqual([[['project-session-1']]]);
    });

    // A desktop window establishes its listener once, before any wake-up is
    // known, and hears this Staged process only. A wake-up another instance
    // on the same database delivered would read as waiting until restart.
    it('asks again about the armed wake-ups on every rehydration', async () => {
      const { listenForSessionStatus, store } = await load();
      const { hydrateActiveSessions } = await import('./sessionStatusListener');
      const stop = listenForSessionStatus();
      const emit = eventCallbacks.get('session-wakeup-changed')!;
      emit({ sessionId: 'waiting', projectId: 'project-1', ...armed });
      emit({ sessionId: 'not-waiting', projectId: 'project-1', ...none });
      await Promise.resolve();
      expect(getSessionWakeups).not.toHaveBeenCalled();

      // Delivered by another instance: no event reaches this one.
      await hydrateActiveSessions();
      await vi.waitFor(() => expect(store.get('waiting')).toBeNull());
      // Only the session that was waiting is asked about.
      expect(getSessionWakeups.mock.calls).toEqual([[['waiting']]]);

      // Nothing armed, nothing asked; and nothing after the listener is gone.
      await hydrateActiveSessions();
      emit({ sessionId: 'waiting', projectId: 'project-1', ...armed });
      stop();
      await hydrateActiveSessions();
      expect(getSessionWakeups).toHaveBeenCalledTimes(1);
    });
  });

  // -------------------------------------------------------------------------
  // Background hold: a sub-state of a running session, folded into the
  // project's busy state from the hold event and from the `holding` flag the
  // `get_active_sessions` snapshot carries for each running row.
  // -------------------------------------------------------------------------

  describe('background hold', () => {
    it('records a hold report against the project it names', async () => {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

      eventCallbacks.get('session-background-hold')?.({
        sessionId: 'held-1',
        projectId: 'project-1',
        holding: true,
        liveTasks: 2,
      });
      expect(projectStateStore.setSessionBackgroundHold).toHaveBeenCalledWith(
        'project-1',
        'held-1',
        true
      );
    });

    it('resolves the project through the registry when the report names none', async () => {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      sessionRegistry.register('held-1', 'project-1', 'pr', 'branch-1');

      eventCallbacks.get('session-background-hold')?.({
        sessionId: 'held-1',
        holding: false,
        liveTasks: 0,
      });
      expect(projectStateStore.setSessionBackgroundHold).toHaveBeenCalledWith(
        'project-1',
        'held-1',
        false
      );

      eventCallbacks.get('session-background-hold')?.({
        sessionId: 'unknown',
        holding: true,
        liveTasks: 1,
      });
      expect(projectStateStore.setSessionBackgroundHold).toHaveBeenCalledTimes(1);
    });

    it('applies the hold the snapshot reports for every running session it keeps', async () => {
      sessionRegistry.register('known', 'project-1', 'commit');
      getActiveSessions.mockResolvedValue([
        {
          sessionId: 'known',
          status: 'running',
          projectId: 'project-1',
          sessionType: 'commit',
          holding: false,
        },
        {
          sessionId: 'fresh',
          status: 'running',
          projectId: 'project-2',
          sessionType: 'note',
          holding: true,
        },
        {
          sessionId: 'queued',
          status: 'queued',
          projectId: 'project-2',
          sessionType: 'note',
          holding: false,
        },
        {
          sessionId: 'orphan',
          status: 'running',
          projectId: null,
          sessionType: 'other',
          holding: true,
        },
      ]);

      const { hydrateActiveSessions } = await import('./sessionStatusListener');
      await hydrateActiveSessions();

      expect(projectStateStore.setSessionBackgroundHold.mock.calls).toEqual([
        ['project-1', 'known', false],
        ['project-2', 'fresh', true],
      ]);
      // A session new to this client is registered before its hold is set, so
      // the store (which drops holds for untracked sessions) keeps it.
      const addOrder = projectStateStore.addRunningSession.mock.invocationCallOrder[0];
      const holdOrder = projectStateStore.setSessionBackgroundHold.mock.invocationCallOrder[1];
      expect(addOrder).toBeLessThan(holdOrder);
    });
  });

  it('still applies session-status-changed deltas on top of the snapshot', async () => {
    const { listenForSessionStatus } = await import('./sessionStatusListener');
    listenForSessionStatus();
    await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));

    eventCallbacks.get('session-status-changed')?.({
      sessionId: 'delta-1',
      status: 'running',
      projectId: 'project-1',
      branchId: 'branch-1',
      sessionType: 'commit',
    });
    expect(sessionRegistry.register).toHaveBeenCalledWith(
      'delta-1',
      'project-1',
      'commit',
      'branch-1'
    );
    expect(projectStateStore.addRunningSession).toHaveBeenCalledWith('project-1', 'delta-1');

    eventCallbacks.get('session-status-changed')?.({
      sessionId: 'delta-1',
      status: 'completed',
      branchId: 'branch-1',
    });
    await vi.waitFor(() => expect(sessionRegistry.cleanupSession).toHaveBeenCalledWith('delta-1'));
    expect(invalidateBranchTimeline).toHaveBeenCalledWith('branch-1');
  });

  // -------------------------------------------------------------------------
  // Swept workflow chips: a client offline through a pipeline session's whole
  // completion missed both the domain event and the terminal event, so the
  // sweep reconciles its chip against the session's persisted status.
  // -------------------------------------------------------------------------

  describe('swept workflow reconciliation', () => {
    /** A pipeline session the snapshot will no longer report, chip still in progress. */
    function trackWorkflowSession(kind: 'pr' | 'push', sessionId: string, branchId = 'branch-1') {
      sessionRegistry.sessions.set(sessionId, {
        sessionId,
        projectId: 'project-1',
        branchId,
        type: kind,
        timestamp: 500,
      });
      const store = kind === 'pr' ? prStateStore : pushStateStore;
      store.states.set(branchId, { state: kind === 'pr' ? 'creating' : 'pushing', sessionId });
    }

    async function hydrate() {
      const { hydrateActiveSessions } = await import('./sessionStatusListener');
      await hydrateActiveSessions();
    }

    it('clears a swept pr chip whose session completed, letting the branch row drive it', async () => {
      trackWorkflowSession('pr', 'pr-1');
      getSession.mockResolvedValue({ id: 'pr-1', status: 'completed' });

      await hydrate();

      expect(getSession).toHaveBeenCalledWith('pr-1');
      // Not `setPrError`: the client missed `pr-created`, but the backend
      // persisted the PR number — a false "no PR URL found" would stick.
      expect(prStateStore.clearPrState).toHaveBeenCalledWith('branch-1');
      expect(prStateStore.setPrError).not.toHaveBeenCalled();
      expect(sessionRegistry.cleanupSession).toHaveBeenCalledWith('pr-1');
    });

    it('renders the delta-path error copy for a swept pr session that failed', async () => {
      trackWorkflowSession('pr', 'pr-1');
      getSession.mockResolvedValue({ id: 'pr-1', status: 'error' });

      await hydrate();

      expect(prStateStore.setPrError).toHaveBeenCalledWith(
        'branch-1',
        'PR creation session failed.'
      );
      expect(prStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
      expect(prStateStore.clearPrState).not.toHaveBeenCalled();
    });

    it('clears a swept push chip whose session completed without a done flash', async () => {
      trackWorkflowSession('push', 'push-1');
      getSession.mockResolvedValue({ id: 'push-1', status: 'completed' });

      await hydrate();

      expect(pushStateStore.clearPushState).toHaveBeenCalledWith('branch-1');
      expect(pushStateStore.setPushDone).not.toHaveBeenCalled();
      expect(pushStateStore.setPushError).not.toHaveBeenCalled();
    });

    it('renders the cancellation for a swept push session', async () => {
      trackWorkflowSession('push', 'push-1');
      getSession.mockResolvedValue({ id: 'push-1', status: 'cancelled' });

      await hydrate();

      expect(pushStateStore.setPushError).toHaveBeenCalledWith(
        'branch-1',
        'Push session was cancelled.'
      );
      expect(pushStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
      expect(pushStateStore.clearPushState).not.toHaveBeenCalled();
    });

    it('errors out a swept pr chip when the session has vanished', async () => {
      trackWorkflowSession('pr', 'pr-1');
      getSession.mockResolvedValue(null);

      await hydrate();

      expect(prStateStore.setPrError).toHaveBeenCalledWith(
        'branch-1',
        'Lost track of PR creation session.'
      );
      expect(prStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
    });

    it('leaves a swept chip in progress when the session lookup throws', async () => {
      trackWorkflowSession('pr', 'pr-1');
      getSession.mockRejectedValue(new Error('socket not ready'));
      const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});

      await hydrate();

      // A throw is a transport failure, not proof the session is gone — most
      // likely right after the WebSocket reconnect that triggered hydration.
      // The sticky "Lost track of…" error would outlive a PR that actually
      // succeeded, so keep the chip tracking for the card poller to heal.
      expect(prStateStore.setPrError).not.toHaveBeenCalled();
      expect(prStateStore.clearPrState).not.toHaveBeenCalled();
      expect(prStateStore.clearSessionTracking).not.toHaveBeenCalled();
      expect(consoleError).toHaveBeenCalled();
    });

    it('errors out a swept push chip when the session has vanished', async () => {
      trackWorkflowSession('push', 'push-1');
      getSession.mockResolvedValue(null);

      await hydrate();

      expect(pushStateStore.setPushError).toHaveBeenCalledWith(
        'branch-1',
        'Lost track of push session.'
      );
      expect(pushStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
    });

    it('leaves the chip alone when the backend resumed the session', async () => {
      trackWorkflowSession('pr', 'pr-1');
      getSession.mockResolvedValue({ id: 'pr-1', status: 'running' });

      await hydrate();

      expect(prStateStore.clearPrState).not.toHaveBeenCalled();
      expect(prStateStore.setPrError).not.toHaveBeenCalled();
      expect(prStateStore.clearSessionTracking).not.toHaveBeenCalled();
    });

    it('leaves the chip in progress when the session is disconnected', async () => {
      trackWorkflowSession('pr', 'pr-1');
      getSession.mockResolvedValue({ id: 'pr-1', status: 'disconnected' });

      await hydrate();

      expect(prStateStore.clearPrState).not.toHaveBeenCalled();
      expect(prStateStore.setPrError).not.toHaveBeenCalled();
      expect(prStateStore.clearSessionTracking).not.toHaveBeenCalled();
    });

    it('skips a chip already tracking a different session', async () => {
      trackWorkflowSession('pr', 'pr-1');
      // The user relaunched before hydration ran: the chip belongs to pr-2 now.
      prStateStore.states.set('branch-1', { state: 'creating', sessionId: 'pr-2' });

      await hydrate();

      expect(getSession).not.toHaveBeenCalled();
      expect(prStateStore.clearPrState).not.toHaveBeenCalled();
      expect(prStateStore.setPrError).not.toHaveBeenCalled();
    });

    it('skips a chip relaunched while the session lookup was in flight', async () => {
      trackWorkflowSession('pr', 'pr-1');
      getSession.mockImplementation(async () => {
        prStateStore.states.set('branch-1', { state: 'creating', sessionId: 'pr-2' });
        return { id: 'pr-1', status: 'completed' };
      });

      await hydrate();

      expect(prStateStore.clearPrState).not.toHaveBeenCalled();
      expect(prStateStore.setPrError).not.toHaveBeenCalled();
    });

    it('ignores swept sessions no workflow chip is tracking', async () => {
      sessionRegistry.sessions.set('commit-1', {
        sessionId: 'commit-1',
        projectId: 'project-1',
        branchId: 'branch-1',
        type: 'other',
        timestamp: 500,
      });

      await hydrate();

      expect(getSession).not.toHaveBeenCalled();
      expect(prStateStore.setPrError).not.toHaveBeenCalled();
      expect(pushStateStore.setPushError).not.toHaveBeenCalled();
      expect(sessionRegistry.cleanupSession).toHaveBeenCalledWith('commit-1');
    });
  });

  // -------------------------------------------------------------------------
  // Untracked pushes: push sessions have no timeline row, so a client that
  // didn't launch one (reload, reconnect, another client) adopts it onto the
  // push chip from the snapshot or its running event.
  // -------------------------------------------------------------------------

  describe('untracked push adoption', () => {
    function activePush(sessionId: string, status: 'queued' | 'running', branchId = 'branch-1') {
      return { sessionId, projectId: 'project-1', branchId, sessionType: 'push', status };
    }

    function pushSession(id: string, status: string, pushForce: boolean, pushNoVerify?: boolean) {
      return {
        id,
        status,
        pipeline: { kind: 'push', pushForce, pushNoVerify, steps: [], currentStep: 0 },
      };
    }

    async function hydrate() {
      const { hydrateActiveSessions } = await import('./sessionStatusListener');
      await hydrateActiveSessions();
    }

    it('seeds a queued force push from the snapshot', async () => {
      getActiveSessions.mockResolvedValue([activePush('gated-push', 'queued')]);
      getSession.mockResolvedValue(pushSession('gated-push', 'queued', true));

      await hydrate();

      expect(getSession).toHaveBeenCalledWith('gated-push');
      expect(pushStateStore.trackPushIfIdle).toHaveBeenCalledWith(
        'branch-1',
        'gated-push',
        'queued',
        true,
        false
      );
    });

    it('adopts a no-verify push with its flag, so Retry skips the hook too', async () => {
      getActiveSessions.mockResolvedValue([
        activePush('no-verify-push', 'queued'),
        activePush('no-verify-force', 'running', 'branch-2'),
      ]);
      getSession.mockImplementation(async (id: string) =>
        id === 'no-verify-push'
          ? pushSession(id, 'queued', false, true)
          : pushSession(id, 'running', true, true)
      );

      await hydrate();

      expect(pushStateStore.trackPushIfIdle).toHaveBeenCalledWith(
        'branch-1',
        'no-verify-push',
        'queued',
        false,
        true
      );
      expect(pushStateStore.trackPushIfIdle).toHaveBeenCalledWith(
        'branch-2',
        'no-verify-force',
        'pushing',
        true,
        true
      );
    });

    it('seeds a running plain push as pushing and still registers it', async () => {
      getActiveSessions.mockResolvedValue([activePush('push-1', 'running')]);
      getSession.mockResolvedValue(pushSession('push-1', 'running', false));

      await hydrate();

      expect(pushStateStore.trackPushIfIdle).toHaveBeenCalledWith(
        'branch-1',
        'push-1',
        'pushing',
        false,
        false
      );
      expect(sessionRegistry.register).toHaveBeenCalledWith(
        'push-1',
        'project-1',
        'push',
        'branch-1'
      );
    });

    it('adopts the running push over one queued behind it on the same branch', async () => {
      getActiveSessions.mockResolvedValue([
        activePush('queued-push', 'queued'),
        activePush('running-push', 'running'),
      ]);
      getSession.mockResolvedValue(pushSession('running-push', 'running', false));

      await hydrate();

      expect(getSession).toHaveBeenCalledTimes(1);
      expect(getSession).toHaveBeenCalledWith('running-push');
    });

    it('adopts the queued push behind a disconnected one on the same branch', async () => {
      getActiveSessions.mockResolvedValue([
        { ...activePush('blox-push', 'queued'), status: 'disconnected' },
        activePush('queued-push', 'queued'),
      ]);
      getSession.mockResolvedValue(pushSession('queued-push', 'queued', false));

      await hydrate();

      expect(getSession).toHaveBeenCalledTimes(1);
      expect(getSession).toHaveBeenCalledWith('queued-push');
    });

    it('skips a branch whose chip already follows a push', async () => {
      pushStateStore.states.set('branch-1', { state: 'queued', sessionId: 'launched-push' });
      getActiveSessions.mockResolvedValue([activePush('other-push', 'queued')]);

      await hydrate();

      expect(getSession).not.toHaveBeenCalled();
      expect(pushStateStore.trackPushIfIdle).not.toHaveBeenCalled();
    });

    it('leaves a push that finished before the lookup to its terminal events', async () => {
      getActiveSessions.mockResolvedValue([activePush('push-1', 'queued')]);
      getSession.mockResolvedValue(pushSession('push-1', 'cancelled', true));

      await hydrate();

      expect(pushStateStore.trackPushIfIdle).not.toHaveBeenCalled();
    });

    it('leaves the chip idle when the session lookup throws', async () => {
      getActiveSessions.mockResolvedValue([activePush('push-1', 'queued')]);
      getSession.mockRejectedValue(new Error('socket not ready'));
      const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});

      await hydrate();

      expect(pushStateStore.trackPushIfIdle).not.toHaveBeenCalled();
      expect(consoleError).toHaveBeenCalled();
    });

    it('skips a push whose terminal event arrived during the lookup', async () => {
      const { listenForSessionStatus, hydrateActiveSessions } =
        await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      getActiveSessions.mockResolvedValue([activePush('gated-push', 'queued')]);
      getSession.mockImplementation(async () => {
        eventCallbacks.get('session-status-changed')?.({
          sessionId: 'gated-push',
          status: 'cancelled',
          branchId: 'branch-1',
          sessionType: 'push',
          errorMessage: 'The rebase was cancelled.',
        });
        return pushSession('gated-push', 'queued', true);
      });

      await hydrateActiveSessions();

      expect(pushStateStore.trackPushIfIdle).not.toHaveBeenCalled();
    });

    it('adopts as pushing a queued push whose running event arrived during the lookup', async () => {
      const { listenForSessionStatus, hydrateActiveSessions } =
        await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      getActiveSessions.mockResolvedValue([activePush('gated-push', 'queued')]);
      getSession.mockImplementation(async () => {
        eventCallbacks.get('session-status-changed')?.({
          sessionId: 'gated-push',
          status: 'running',
          projectId: 'project-1',
          branchId: 'branch-1',
          sessionType: 'push',
        });
        return pushSession('gated-push', 'queued', true);
      });

      await hydrateActiveSessions();

      // The running event's own adoption dedupes onto the one in flight.
      expect(getSession).toHaveBeenCalledTimes(1);
      expect(pushStateStore.trackPushIfIdle).toHaveBeenCalledTimes(1);
      expect(pushStateStore.trackPushIfIdle).toHaveBeenCalledWith(
        'branch-1',
        'gated-push',
        'pushing',
        true,
        false
      );
    });

    it('adopts a push whose running event reaches a client with an idle chip', async () => {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      getSession.mockResolvedValue(pushSession('gated-push', 'running', true));

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'gated-push',
        status: 'running',
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'push',
      });

      await vi.waitFor(() =>
        expect(pushStateStore.trackPushIfIdle).toHaveBeenCalledWith(
          'branch-1',
          'gated-push',
          'pushing',
          true,
          false
        )
      );
    });

    it('does not look up a running push the chip already follows', async () => {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      pushStateStore.states.set('branch-1', { state: 'pushing', sessionId: 'push-1' });

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'push-1',
        status: 'running',
        projectId: 'project-1',
        branchId: 'branch-1',
        sessionType: 'push',
      });

      expect(getSession).not.toHaveBeenCalled();
    });
  });

  // -------------------------------------------------------------------------
  // Completion rendering: the backend parses/persists outcomes at the terminal
  // transition and emits `pr-created` / `push-completed` before the terminal
  // status event; these handlers only render and never write.
  // -------------------------------------------------------------------------

  describe('completion domain events', () => {
    async function listen() {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
    }

    function registerSession(sessionId: string, type: string, branchId = 'branch-1') {
      sessionRegistry.sessions.set(sessionId, {
        sessionId,
        projectId: 'project-1',
        branchId,
        type,
        timestamp: 500,
      });
    }

    it('renders pr-created by marking the branch created', async () => {
      await listen();

      eventCallbacks.get('pr-created')?.({
        branchId: 'branch-1',
        sessionId: 'pr-1',
        prUrl: 'https://github.com/org/repo/pull/42',
        prNumber: 42,
      });

      expect(prStateStore.setPrCreated).toHaveBeenCalledWith(
        'branch-1',
        'https://github.com/org/repo/pull/42'
      );
    });

    it('renders push-completed success and clears it after the done flash', async () => {
      await listen();

      eventCallbacks.get('push-completed')?.({
        branchId: 'branch-1',
        sessionId: 'push-1',
        outcome: 'succeeded',
      });

      expect(pushStateStore.setPushDone).toHaveBeenCalledWith('branch-1');
      expect(pushStateStore.setPushError).not.toHaveBeenCalled();
      vi.advanceTimersByTime(1_500);
      expect(pushStateStore.clearPushState).toHaveBeenCalledWith('branch-1');
    });

    it('renders push-completed rejection as a non-fast-forward error', async () => {
      await listen();

      eventCallbacks.get('push-completed')?.({
        branchId: 'branch-1',
        sessionId: 'push-1',
        outcome: 'rejectedNonFastForward',
      });

      expect(pushStateStore.setPushError).toHaveBeenCalledWith('branch-1', '', true);
      expect(pushStateStore.setPushDone).not.toHaveBeenCalled();
    });

    it('leaves a created branch alone when the pr session completes', async () => {
      await listen();
      registerSession('pr-1', 'pr');
      prStateStore.getPrState.mockReturnValue({ state: 'created' });

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'pr-1',
        status: 'completed',
        branchId: 'branch-1',
      });

      expect(prStateStore.setPrError).not.toHaveBeenCalled();
      expect(prStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
    });

    it('reports a missing PR URL when completion arrives without pr-created', async () => {
      await listen();
      registerSession('pr-1', 'pr');

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'pr-1',
        status: 'completed',
        branchId: 'branch-1',
      });

      expect(prStateStore.setPrError).toHaveBeenCalledWith(
        'branch-1',
        'PR session completed but no PR URL was found in the output.'
      );
    });

    it('renders terminal pr failures and cancellations', async () => {
      await listen();
      registerSession('pr-1', 'pr');
      registerSession('pr-2', 'pr', 'branch-2');

      eventCallbacks.get('session-status-changed')?.({ sessionId: 'pr-1', status: 'error' });
      eventCallbacks.get('session-status-changed')?.({ sessionId: 'pr-2', status: 'cancelled' });

      expect(prStateStore.setPrError).toHaveBeenCalledWith(
        'branch-1',
        'PR creation session failed.'
      );
      expect(prStateStore.setPrError).toHaveBeenCalledWith(
        'branch-2',
        'PR creation session was cancelled.'
      );
    });

    // The pull request pipeline stops itself, before any agent, when the
    // checkout has no local branch to push. The backend ends the session in
    // `error` with the reason, which is what tells the user what to do.
    it('shows why a pr session failed when the backend says so', async () => {
      await listen();
      registerSession('pr-1', 'pr');
      const reason =
        "Check local branch failed:\n\nLocal branch 'feature' does not exist in this clone.";

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'pr-1',
        status: 'error',
        errorMessage: reason,
      });

      expect(prStateStore.setPrError).toHaveBeenCalledWith('branch-1', reason);
      expect(prStateStore.setPrError).toHaveBeenCalledTimes(1);
    });

    it('falls back to success rendering when the push-completed event was missed', async () => {
      await listen();
      registerSession('push-1', 'push');
      pushStateStore.getPushState.mockReturnValue({ state: 'pushing' });

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'push-1',
        status: 'completed',
        branchId: 'branch-1',
      });

      expect(pushStateStore.setPushDone).toHaveBeenCalledWith('branch-1');
      vi.advanceTimersByTime(1_500);
      expect(pushStateStore.clearPushState).toHaveBeenCalledWith('branch-1');
    });

    it('does not re-render a push completion already handled by push-completed', async () => {
      await listen();
      registerSession('push-1', 'push');
      pushStateStore.getPushState.mockReturnValue({ state: 'done' });

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'push-1',
        status: 'completed',
        branchId: 'branch-1',
      });

      expect(pushStateStore.setPushDone).not.toHaveBeenCalled();
      expect(pushStateStore.setPushError).not.toHaveBeenCalled();
      expect(pushStateStore.clearSessionTracking).toHaveBeenCalledWith('branch-1');
    });

    it('renders terminal push failures and cancellations', async () => {
      await listen();
      registerSession('push-1', 'push');
      registerSession('push-2', 'push', 'branch-2');

      eventCallbacks.get('session-status-changed')?.({ sessionId: 'push-1', status: 'error' });
      eventCallbacks.get('session-status-changed')?.({ sessionId: 'push-2', status: 'cancelled' });

      expect(pushStateStore.setPushError).toHaveBeenCalledWith('branch-1', 'Push session failed.');
      expect(pushStateStore.setPushError).toHaveBeenCalledWith(
        'branch-2',
        'Push session was cancelled.'
      );
    });

    it('never performs authoritative writes from completion handling', async () => {
      await listen();
      registerSession('pr-1', 'pr');
      registerSession('push-1', 'push', 'branch-2');
      pushStateStore.getPushState.mockReturnValue({ state: 'pushing' });

      eventCallbacks.get('pr-created')?.({
        branchId: 'branch-1',
        sessionId: 'pr-1',
        prUrl: 'https://github.com/org/repo/pull/42',
        prNumber: 42,
      });
      eventCallbacks.get('push-completed')?.({
        branchId: 'branch-2',
        sessionId: 'push-1',
        outcome: 'succeeded',
      });
      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'pr-1',
        status: 'completed',
        branchId: 'branch-1',
      });
      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'push-1',
        status: 'completed',
        branchId: 'branch-2',
      });

      expect(updateBranchPr).not.toHaveBeenCalled();
      expect(refreshPrStatus).not.toHaveBeenCalled();
      expect(clearBranchPrStatus).not.toHaveBeenCalled();
      expect(getFreshSessionMessages).not.toHaveBeenCalled();
    });
  });

  // A branch card puts up a placeholder row for a session it started, and
  // drops it when a loaded timeline has the session's row. A rebase or a
  // squash that is stopped leaves no row, so the session's end is what ends
  // the placeholder. The store is the real one (`$state` is stubbed as
  // identity above).
  describe('a placeholder row for a session that ended', () => {
    async function listenWithPlaceholders() {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
      return import('../features/branches/branchSessionLaunch.svelte');
    }
    const squashing = {
      key: 'pipeline-squash-1',
      type: 'pending-commit' as const,
      title: 'Squashing…',
      sessionId: 'squash-1',
    };

    it.each(['error', 'cancelled', 'completed', 'paused'] as const)(
      'is dropped when its session ends as %s, before the card is told to reload',
      async (status) => {
        const pending = await listenWithPlaceholders();
        pending.addPendingSession('branch-1', squashing);
        pending.addPendingSession('branch-1', { ...squashing, key: 'other', sessionId: 'other-1' });
        const leftAtReload: string[][] = [];
        invalidateBranchTimeline.mockImplementation((branchId: string) => {
          leftAtReload.push(pending.getPendingSessionItems(branchId).map((item) => item.key));
        });

        eventCallbacks.get('session-status-changed')?.({
          sessionId: 'squash-1',
          status,
          branchId: 'branch-1',
        });

        // Another session's placeholder stays.
        expect(leftAtReload).toEqual([['other']]);
        expect(pending.getPendingSessionItems('branch-1').map((item) => item.key)).toEqual([
          'other',
        ]);
      }
    );

    it('is dropped when the event names no branch', async () => {
      const pending = await listenWithPlaceholders();
      pending.addPendingSession('branch-1', squashing);

      eventCallbacks.get('session-status-changed')?.({ sessionId: 'squash-1', status: 'error' });

      expect(pending.getPendingSessionItems('branch-1')).toEqual([]);
    });

    it('stays while its session is queued, running or disconnected', async () => {
      const pending = await listenWithPlaceholders();
      pending.addPendingSession('branch-1', squashing);

      for (const status of ['queued', 'running', 'disconnected']) {
        eventCallbacks.get('session-status-changed')?.({
          sessionId: 'squash-1',
          status,
          branchId: 'branch-1',
          projectId: 'project-1',
        });
      }

      expect(pending.getPendingSessionItems('branch-1')).toEqual([squashing]);
    });

    // The start's answer can come after the session's terminal event.
    it('is not put up for a session that has already ended', async () => {
      const pending = await listenWithPlaceholders();
      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'squash-1',
        status: 'error',
        branchId: 'branch-1',
      });

      pending.addPendingSession('branch-1', squashing);
      expect(pending.getPendingSessionItems('branch-1')).toEqual([]);

      // Nor is a placeholder that is waiting for its session's id given it.
      pending.addPendingSession('branch-1', {
        key: 'session-start-1',
        type: 'pending-commit',
        title: 'New commit',
      });
      pending.updatePendingSession('branch-1', 'session-start-1', 'squash-1', 'running');
      expect(pending.getPendingSessionItems('branch-1')).toEqual([]);
    });

    it('is put up again for a session that runs again', async () => {
      const pending = await listenWithPlaceholders();
      for (const status of ['paused', 'running']) {
        eventCallbacks.get('session-status-changed')?.({
          sessionId: 'squash-1',
          status,
          branchId: 'branch-1',
        });
      }

      pending.addPendingSession('branch-1', squashing);
      expect(pending.getPendingSessionItems('branch-1')).toEqual([squashing]);
    });
  });

  describe('skipped dependent force push', () => {
    async function listen() {
      const { listenForSessionStatus } = await import('./sessionStatusListener');
      listenForSessionStatus();
      await vi.waitFor(() => expect(getActiveSessions).toHaveBeenCalledTimes(1));
    }

    const skipReason = 'Skipped because the rebase failed.';

    it('toasts the reason and clears the queued chip tracking that push', async () => {
      await listen();
      pushStateStore.states.set('branch-1', { state: 'queued', sessionId: 'push-1' });

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'push-1',
        status: 'cancelled',
        errorMessage: skipReason,
        branchId: 'branch-1',
        sessionType: 'push',
        dependencySkipped: true,
      });

      expect(toastError).toHaveBeenCalledWith('Force push skipped', {
        description: skipReason,
        duration: 8_000,
      });
      expect(pushStateStore.clearPushState).toHaveBeenCalledWith('branch-1');
    });

    it('still toasts on clients that are not tracking the push', async () => {
      await listen();
      pushStateStore.states.set('branch-1', { state: 'pushing', sessionId: 'push-9' });

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'push-1',
        status: 'cancelled',
        errorMessage: skipReason,
        branchId: 'branch-1',
        sessionType: 'push',
        dependencySkipped: true,
      });

      expect(toastError).toHaveBeenCalledWith('Force push skipped', {
        description: skipReason,
        duration: 8_000,
      });
      expect(pushStateStore.clearPushState).not.toHaveBeenCalled();
    });

    // The toaster stops a toast's clock while the pointer is over the toast
    // list, which is over the card's Resume button. Each skip's toast is
    // taken down when its time is up, whatever the pointer is doing.
    it('takes each toast down when its time is up, and not before', async () => {
      await listen();
      for (const sessionId of ['push-1', 'push-2']) {
        eventCallbacks.get('session-status-changed')?.({
          sessionId,
          status: 'cancelled',
          errorMessage: skipReason,
          branchId: `branch-of-${sessionId}`,
          sessionType: 'push',
          dependencySkipped: true,
        });
      }
      expect(toastError).toHaveBeenCalledTimes(2);

      vi.advanceTimersByTime(7_999);
      expect(toastDismiss).not.toHaveBeenCalled();

      vi.advanceTimersByTime(1);
      expect(toastDismiss.mock.calls).toEqual([['toast-1'], ['toast-2']]);
    });

    it('invalidates the timeline without treating the never-run row as an unknown session', async () => {
      await listen();
      const consoleWarn = vi.spyOn(console, 'warn').mockImplementation(() => {});

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'push-1',
        status: 'cancelled',
        errorMessage: skipReason,
        branchId: 'branch-1',
        sessionType: 'push',
        dependencySkipped: true,
      });

      // The skip is the row's whole lifecycle: it was never running, so it was
      // never registered, and the generic end-of-session path has nothing to
      // look up or clean up — only a spurious warning to log.
      expect(invalidateBranchTimeline).toHaveBeenCalledWith('branch-1');
      expect(consoleWarn).not.toHaveBeenCalled();
      expect(sessionRegistry.cleanupSession).not.toHaveBeenCalled();
      expect(pushStateStore.setPushError).not.toHaveBeenCalled();
    });

    it('leaves a skipped PR to its timeline: no chip error, no unread', async () => {
      await listen();

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'pr-1',
        status: 'cancelled',
        errorMessage: skipReason,
        projectId: 'project-other',
        branchId: 'branch-1',
        sessionType: 'pr',
        dependencySkipped: true,
      });

      expect(toastError).not.toHaveBeenCalled();
      expect(prStateStore.setPrError).not.toHaveBeenCalled();
      expect(prStateStore.clearSessionTracking).not.toHaveBeenCalled();
      expect(projectStateStore.markAsUnread).not.toHaveBeenCalled();
    });

    it('ignores ordinary cancellations, which carry no session type', async () => {
      await listen();
      pushStateStore.states.set('branch-1', { state: 'queued', sessionId: 'push-1' });

      eventCallbacks.get('session-status-changed')?.({
        sessionId: 'push-1',
        status: 'cancelled',
        completionReason: 'interrupted',
        branchId: 'branch-1',
      });

      expect(toastError).not.toHaveBeenCalled();
      expect(pushStateStore.clearPushState).not.toHaveBeenCalled();
    });
  });
});
