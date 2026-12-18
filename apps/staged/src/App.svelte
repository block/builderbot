<!--
  App.svelte — Root shell for Staged

  Initializes preferences (which loads the syntax theme and applies
  adaptive CSS variables), then renders the top bar and main content.
-->
<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { getWindowLabel, isTauri, listenToEvent, type UnlistenFn } from './lib/transport';
  import * as commands from './lib/api/commands';
  import TopBar from './lib/features/layout/TopBar.svelte';
  import ProjectHome from './lib/features/projects/ProjectHome.svelte';
  import ProjectsList from './lib/features/projects/ProjectsList.svelte';
  import ProjectsSidebar from './lib/features/projects/ProjectsSidebar.svelte';
  import ProjectDeleteDialog from './lib/features/projects/ProjectDeleteDialog.svelte';
  import ProjectTransferDialog from './lib/features/projects/ProjectTransferDialog.svelte';
  import NewTagDialog from './lib/features/tags/NewTagDialog.svelte';
  import ResumeOnLaunchDialog from './lib/features/sessions/ResumeOnLaunchDialog.svelte';
  import ControlAuthorizationDialog from './lib/features/settings/ControlAuthorizationDialog.svelte';
  import { resumeOnLaunch } from './lib/features/sessions/resumeOnLaunch.svelte';
  import ReposListView from './lib/features/projects/ReposListView.svelte';
  import BoardView from './lib/features/board/BoardView.svelte';
  import SessionLauncher from './lib/features/sessions/SessionLauncher.svelte';
  import SettingsPage from './lib/features/settings/SettingsPage.svelte';
  import DiffModal from './lib/features/diff/DiffModal.svelte';
  import ReferenceModalHost from './lib/features/references/ReferenceModalHost.svelte';
  import CommandPalette from './lib/features/commandPalette/CommandPalette.svelte';
  import { commandPaletteShortcut } from './lib/features/commandPalette/paletteState.svelte';
  import { setDragDropCoveredElement } from './lib/features/branches/dragDrop';
  import WorkspaceLayer from './lib/features/layout/WorkspaceLayer.svelte';
  import { tabDirection } from './lib/shared/tabDirection';
  import { safeAreaOffset } from './lib/shared/safeArea';
  import { viewport } from './lib/shared/viewport.svelte';
  import { guardDocumentScroll } from './lib/shared/documentScroll';
  import { guardTouchTaps } from './lib/shared/touchTapGuard';
  import { firstTabbableWithin, lastTabbableBefore } from './lib/shared/tabbable';
  import { Toaster } from '$lib/components/ui/sonner';
  import { Button } from '$lib/components/ui/button';
  import {
    preferences,
    initPreferences,
    setAiAgent,
    increaseSize,
    decreaseSize,
    resetSize,
  } from './lib/features/settings/preferences.svelte';
  import { refreshProviders } from './lib/features/agents/agent.svelte';
  import { ensureSqAvailabilityLoaded } from './lib/features/settings/sq.svelte';
  import {
    navigation,
    initNavigation,
    restoreInitialRoute,
    closeDiffRouteIfCurrent,
    openSettings,
    selectPreviousProject,
    selectNextProject,
  } from './lib/features/layout/navigation.svelte';
  import {
    initializeShortcutBindings,
    registerShortcuts,
    triggerShortcut,
  } from './lib/features/keyboard/shortcuts';
  import { runSearchShortcut } from './lib/features/keyboard/searchTargets';
  import { historyShortcuts } from './lib/features/layout/historyShortcuts';
  import { applyWindowTitle, formatWindowTitle } from './lib/features/layout/windowTitle';
  import { projectFiltersStore } from './lib/features/projects/projectFilters.svelte';
  import { projectStateStore } from './lib/stores/projectState.svelte';
  import { projectsDataStore } from './lib/stores/projectsData.svelte';
  import { tagsStore } from './lib/stores/tags.svelte';
  import { projectRunActionsStore } from './lib/stores/projectRunActions.svelte';
  import { initBloxEnv } from './lib/stores/bloxEnv.svelte';
  import { sweepExpiredDrafts } from './lib/shared/draftCache';
  import { replyDraftPresence } from './lib/features/sessions/replyDrafts';
  import { listenForSessionStatus } from './lib/listeners/sessionStatusListener';
  import { listenForCacheInvalidation } from './lib/listeners/cacheInvalidationListener';
  import { listenForPageLifecycle } from './lib/listeners/pageLifecycleListener';
  import { listenForAcpToolsReconciled } from './lib/listeners/acpToolsListener';
  import { listenForBranchBaseChanges } from './lib/listeners/branchBaseListener';
  import { listenForControlAuthorizations } from './lib/listeners/controlAuthorizationListener';
  import { listenForMenuEvents } from './lib/listeners/menuListener';
  import { listenForProjectOpens } from './lib/listeners/projectOpenListener';
  import { listenForReferenceCopy } from './lib/features/sessions/referenceClipboard';
  import { darkMode } from './lib/stores/isDark.svelte';
  import * as prPollingService from './lib/services/prPollingService';
  import { sweepCache } from './lib/cache';
  import { initUpdater, initUpdaterMirror } from './lib/services/updater.svelte';
  import { isUpdaterAvailable, logUpdaterMessage } from './lib/services/updater';
  import { revealWindow } from './lib/services/windowReveal';
  import { startSessionStream } from './lib/stores/sessionStream.svelte';
  import type { StoreIncompatibility } from './lib/types';

  let showSessionLab = $state(false);
  // The session stream: running sessions' titles and subtitles, and what an
  // open chat shows, are pushed to this window over it (see
  // sessionStream.svelte.ts). Started here and not in onMount, which runs
  // after every child has mounted: a chat pane that mounts before the stream
  // is started takes it for unavailable and starts its fallback poll.
  const stopSessionStream = startSessionStream();
  let unlistenMenu: UnlistenFn | undefined;
  let unlistenReferenceCopy: (() => void) | undefined;
  let unlistenSessionStatus: UnlistenFn | undefined;
  let unlistenCacheInvalidation: UnlistenFn | undefined;
  let unlistenPageLifecycle: (() => void) | undefined;
  let unlistenAcpToolsReconciled: UnlistenFn | undefined;
  let unlistenBranchBaseChanges: UnlistenFn | undefined;
  let unlistenControlAuthorizations: UnlistenFn | undefined;
  let unlistenProjectOpens: UnlistenFn | undefined;
  let unlistenStoreReset: UnlistenFn | undefined;
  let unlistenUpdaterOwnerAvailable: UnlistenFn | undefined;
  let unregisterShortcuts: (() => void) | null = null;
  let unguardDocumentScroll: (() => void) | undefined;
  let unguardTouchTaps: (() => void) | undefined;
  // Set only while this window owns the updater loop; ensureUpdaterLoopStarted
  // guards on it, so the mirror cleanup must live in its own handle or a later
  // `updater-owner-available` could never promote this window to owner.
  let stopUpdaterLoop: (() => void) | null = null;
  let stopUpdaterMirror: (() => void) | null = null;
  let updaterStartPending = false;
  let updaterStartQueued = false;
  let destroyed = false;
  let storeIncompat = $state<StoreIncompatibility | null>(null);
  let resetting = $state(false);
  let storeError = $state<string | null>(null);

  // Settings and the diff route render over the workspace, which stays
  // mounted but parked (see the template). Window-level requests that the
  // parked views would otherwise still answer are gated on this.
  let workspaceParked = $derived(navigation.workspaceParked);
  let workspaceEl = $state<HTMLDivElement | null>(null);
  let projectLayerEl = $state<HTMLDivElement | null>(null);
  let detailHostEl = $state<HTMLDivElement | null>(null);

  // The parked workspace is covered, not inert (see the template for why), so
  // it stays in the tab order and its components can still call `.focus()`.
  // Focus that lands in it goes back to the control the user had in the view
  // on top — focusing the bare host instead would drop their keystrokes until
  // they clicked again — except when they got there by tabbing: Tab (from the
  // top bar, or wrapping around from the host's last control) should land on
  // the host's first control rather than on the host itself, which is not a
  // tab stop and would cost an extra press, and Shift+Tab should carry on to
  // the top bar, which sits before the workspace in DOM order and would
  // otherwise be unreachable backwards. When parking happens with focus
  // inside, move it out.
  let lastHostFocus: HTMLElement | null = null;
  function handleHostFocusIn(e: FocusEvent) {
    if (e.target instanceof HTMLElement && e.target !== detailHostEl) lastHostFocus = e.target;
  }
  function handleWorkspaceFocusIn() {
    if (!workspaceParked) return;
    if (tabDirection.inFlight === 'backward') {
      const before = workspaceEl ? lastTabbableBefore(workspaceEl) : null;
      (before ?? detailHostEl)?.focus({ preventScroll: true });
      return;
    }
    if (tabDirection.inFlight === 'forward') {
      const first = detailHostEl ? firstTabbableWithin(detailHostEl) : null;
      (first ?? detailHostEl)?.focus({ preventScroll: true });
      return;
    }
    const restore = lastHostFocus?.isConnected ? lastHostFocus : null;
    restore?.focus({ preventScroll: true });
    // Connected is not focusable: `.focus()` on a control that is still in the
    // DOM but hidden is a silent no-op, which would leave focus in here.
    if (document.activeElement !== restore) detailHostEl?.focus({ preventScroll: true });
  }
  $effect(() => {
    if (!workspaceParked) return;
    lastHostFocus = null;
    if (workspaceEl?.contains(document.activeElement)) detailHostEl?.focus({ preventScroll: true });
  });

  // Native drag-drop hit-tests subscribed elements, not the DOM, so the cover
  // alone does not keep drops off the parked branch cards, nor the clip off
  // the retained project layer's cards while home is shown.
  $effect(() => {
    setDragDropCoveredElement(
      workspaceParked ? workspaceEl : navigation.homeActive ? projectLayerEl : null
    );
    return () => setDragDropCoveredElement(null);
  });

  // =========================================================================
  // App-wide PR polling — the backend scheduler owns cadence/concurrency and
  // derives the project list from the DB. The frontend only forwards the
  // selected project as an interest hint (focus + lifecycle wiring is in
  // prPollingService.init(), called from onMount).
  // =========================================================================
  $effect(() => {
    prPollingService.setSelectedProject(navigation.selectedProjectId);
  });

  // =========================================================================
  // Per-window title — each window names itself after what it is filtered to,
  // so the macOS Window menu can tell windows apart instead of listing
  // "Staged" three times. The filter store is per-webview, so this is already
  // window-local; see windowTitle.ts for the format and the IPC guards.
  // =========================================================================
  $effect(() => {
    // The base route's board, if that's what the workspace shows: under
    // settings or a diff the board is still the window's view.
    const layer = navigation.projectLayer;
    const boardName =
      !navigation.homeActive && layer?.kind === 'board'
        ? (tagsStore.catalog.groupsById.get(layer.groupId)?.name ?? null)
        : null;
    void applyWindowTitle(
      formatWindowTitle(projectFiltersStore.activeFilters, tagsStore.tagsById, boardName)
    );
  });

  // Refresh git state (TTL-gated) for the selected project's branches when the
  // window regains focus, so the user sees a fresh-enough view on return.
  $effect(() => {
    if (!isTauri) return;
    const handler = async () => {
      const projectId = navigation.selectedProjectId;
      if (!projectId) return;
      try {
        const { data: branches } = await commands.listBranchesForProject(projectId);
        await Promise.allSettled(branches.map((b) => commands.refreshBranchGitState(b.id)));
      } catch {
        // best-effort refresh; ignore failures
      }
    };
    window.addEventListener('focus', handler);
    return () => window.removeEventListener('focus', handler);
  });

  // Konami code: ↑↑↓↓←→←→BA
  const konamiSequence = [
    'ArrowUp',
    'ArrowUp',
    'ArrowDown',
    'ArrowDown',
    'ArrowLeft',
    'ArrowRight',
    'ArrowLeft',
    'ArrowRight',
    'b',
    'a',
  ];
  let konamiIndex = 0;

  function handleKonamiKey(e: KeyboardEvent) {
    if (e.key === konamiSequence[konamiIndex]) {
      konamiIndex++;
      if (konamiIndex === konamiSequence.length) {
        konamiIndex = 0;
        showSessionLab = !showSessionLab;
      }
    } else {
      konamiIndex = e.key === konamiSequence[0] ? 1 : 0;
    }
  }

  function requestNewProject() {
    if (workspaceParked) return;
    window.dispatchEvent(new CustomEvent('staged:new-project'));
  }

  function requestNewWindow() {
    // The new window inherits this window's selected project, mirroring the
    // macOS menu path in menuListener.ts.
    void commands.newWindow(navigation.selectedProjectId ?? null).catch((e) => {
      console.error('Failed to open new window:', e);
    });
  }

  function isTextInputActive(): boolean {
    const target = document.activeElement;
    if (!(target instanceof HTMLElement)) return false;
    if (target.isContentEditable) return true;
    return (
      target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.tagName === 'SELECT'
    );
  }

  function requestDeleteCurrentProject(): boolean {
    if (isTextInputActive()) return false;
    if (navigation.currentRoute.kind !== 'project') return false;

    const event = new CustomEvent('staged:delete-current-project', { cancelable: true });
    window.dispatchEvent(event);
    return event.defaultPrevented;
  }

  /** The T shortcut: ask the project page to open its tag picker. */
  function requestOpenTagPicker(): boolean {
    if (navigation.currentRoute.kind !== 'project') return false;

    const event = new CustomEvent('staged:open-tag-picker', { cancelable: true });
    window.dispatchEvent(event);
    return event.defaultPrevented;
  }

  async function startUpdaterLoop(): Promise<{ owner: boolean; stop: () => void } | null> {
    const windowLabel = getWindowLabel();

    // The updater service owns the build gate (see services/updater.ts); this
    // shell only decides *which* window runs it. Ask about the gate first, so
    // non-updating builds never reach the Tauri-only ownership command.
    if (!isUpdaterAvailable()) {
      logUpdaterMessage(
        `[updater] skipped because a gate condition was not met (window=${windowLabel})`
      );
      return null;
    }

    // Update prompts and relaunches are app-wide. The backend grants one live
    // window ownership and releases it from the native Destroyed hook, allowing
    // a surviving peer to take over even if frontend teardown never runs.
    // Losing windows mirror the owner's status and route manual checks to it,
    // so their Settings panel stays accurate and usable.
    if (!(await commands.claimUpdaterOwnership())) {
      logUpdaterMessage(
        `[updater] mirroring because another window owns the updater loop (window=${windowLabel})`
      );
      return { owner: false, stop: initUpdaterMirror() };
    }

    logUpdaterMessage(`[updater] window=${windowLabel} owns the updater loop`);
    return { owner: true, stop: initUpdater() };
  }

  async function ensureUpdaterLoopStarted() {
    if (destroyed || stopUpdaterLoop || updaterStartPending) return;
    updaterStartPending = true;
    try {
      const started = await startUpdaterLoop();
      if (destroyed) {
        started?.stop();
      } else if (started) {
        stopUpdaterMirror?.();
        stopUpdaterMirror = null;
        if (started.owner) stopUpdaterLoop = started.stop;
        else stopUpdaterMirror = started.stop;
      }
    } catch (error) {
      logUpdaterMessage(`[updater] failed to claim ownership: ${error}`);
    } finally {
      updaterStartPending = false;
      if (updaterStartQueued) {
        updaterStartQueued = false;
        requestUpdaterLoopStart();
      }
    }
  }

  function requestUpdaterLoopStart() {
    // An ownership-release event can cross an already-running claim that is
    // about to lose to the old owner. Preserve that event and retry once the
    // pending claim settles, or every window can end up ownerless.
    if (updaterStartPending) {
      updaterStartQueued = true;
      return;
    }
    void ensureUpdaterLoopStarted();
  }

  onMount(async () => {
    // Wire up PR-polling interest hints (window focus + backend lifecycle events).
    prPollingService.init();
    document.addEventListener('keydown', handleKonamiKey);
    unguardDocumentScroll = guardDocumentScroll();
    unguardTouchTaps = guardTouchTaps();

    // Web resume accelerator: the restored project id is available synchronously
    // (navigation seeds it from localStorage at module load). Warm that project's
    // branch timelines in parallel right away so cards find data ready, rather
    // than each doing its own serialized IndexedDB read after ProjectHome mounts.
    if (navigation.selectedProjectId) {
      void commands.warmProjectTimelines(navigation.selectedProjectId);
    }
    void projectsDataStore.ensureLoaded();

    // App-menu items, all nine registered and torn down as one. See
    // menuListener.ts for why they're window-scoped.
    unlistenMenu = listenForMenuEvents();
    // Copies out of rendered messages, notes and titles keep their references.
    unlistenReferenceCopy = listenForReferenceCopy();
    unlistenStoreReset = listenToEvent<void>('store-reset-completed', () => {
      storeIncompat = null;
      storeError = null;
      resetting = false;
    });
    unlistenUpdaterOwnerAvailable = listenToEvent<void>('updater-owner-available', () => {
      requestUpdaterLoopStart();
    });

    // Global session-status listener — must live at App level so it works
    // regardless of which view the user is on. See sessionStatusListener.ts.
    unlistenSessionStatus = listenForSessionStatus();
    // Registered before the data stores below on purpose: change-feed events
    // dispatch to listeners in registration order, so a store's forced reload
    // always starts after the cache invalidation for the same event and its
    // fresh write is kept rather than treated as pre-mutation.
    unlistenCacheInvalidation = listenForCacheInvalidation();
    unlistenPageLifecycle = listenForPageLifecycle();
    // Refresh provider discovery (and any loaded doctor report) once the
    // backend finishes installing/upgrading the managed ACP bridges.
    unlistenAcpToolsReconciled = listenForAcpToolsReconciled();
    // A branch's base that followed its pull request on GitHub is applied
    // without asking, so say so on whichever view the user is on.
    unlistenBranchBaseChanges = listenForBranchBaseChanges();
    // `stagedctl connect` consent prompts: desktop main window only, like the
    // launch-resume offer; the dialog answers them one at a time.
    if (isTauri && getWindowLabel() === 'main') {
      unlistenControlAuthorizations = listenForControlAuthorizations();
    }
    // Keep the shared project-list cache fresh for the app's lifetime — the
    // store dedupes, so starting before any view consumes it is safe.
    projectsDataStore.startListeners();
    // Tags back every project's status icon, so they load alongside the
    // project list rather than waiting on a view; icons stay placeholders
    // until they land.
    tagsStore.startListeners();
    void tagsStore.load();
    // Run-action state feeds the shared project filters (Running chip,
    // filtered lists), which every route renders via the sidebar or the
    // landing grid — so its listeners are app-lifetime too. A view-scoped
    // lifecycle wiped the state on the repos route, where neither view that
    // used to own it is mounted.
    projectRunActionsStore.startListening();

    // Read the persisted route alongside initPreferences' own store round
    // trips, so the first workspace render is already the last project rather
    // than the home grid (plus its per-project fan-out) replaced a beat later.
    // Never rejects, and settles within INITIAL_ROUTE_TIMEOUT_MS.
    const initialRoute = restoreInitialRoute();
    try {
      await initPreferences();
    } catch (e) {
      console.error('Failed to initialize preferences, rendering with defaults:', e);
      // initPreferences normally starts darkMode once the chrome theme is on
      // the root; without a theme it falls back to the stylesheet default.
      darkMode.init();
      preferences.loaded = true;
    }

    // Validate the restored project (persistent store is now ready).
    await initialRoute;
    try {
      await initNavigation();
    } catch (e) {
      console.error('Failed to restore last viewed project:', e);
    }

    // `stagedctl project open` requests for this window: every desktop
    // window, since the backend picks whichever one the user was last in.
    // Started only now, unlike the listeners above, so a request never
    // navigates underneath the route restore, which would then put the
    // restored or seeded project back over it. Nothing is missed by waiting:
    // the listener takes the backend's snapshot of a request parked earlier.
    let projectOpenStartupHandled: Promise<void> = Promise.resolve();
    if (isTauri && !destroyed) {
      const projectOpens = listenForProjectOpens();
      unlistenProjectOpens = projectOpens.stop;
      projectOpenStartupHandled = projectOpens.startupHandled;
    }

    const sweep = () => void sweepCache();
    if (typeof requestIdleCallback === 'function') {
      requestIdleCallback(sweep, { timeout: 10_000 });
    } else {
      setTimeout(sweep, 0);
    }

    // Cache the BLOX_ENV value once at startup (process-level, never changes).
    initBloxEnv();

    // Expire cached unsent drafts whose owning session/branch/project is gone —
    // nothing ever reads those keys again, so only this sweep can clear them.
    // Fire-and-forget: no view waits on it.
    void sweepExpiredDrafts().catch((e) => {
      console.error('Failed to sweep expired drafts:', e);
    });
    // Which sessions hold an unsent reply, for the draft icon on note rows.
    replyDraftPresence.start();

    // Restore persisted unread state and sync the dock badge.
    try {
      await projectStateStore.initFromStore();
      // If we restored into a project that was unread, mark it as read now
      if (
        navigation.selectedProjectId &&
        projectStateStore.isUnread(navigation.selectedProjectId)
      ) {
        projectStateStore.markAsRead(navigation.selectedProjectId);
      }
    } catch (e) {
      console.error('Failed to restore unread state:', e);
    }

    try {
      await initializeShortcutBindings();
    } catch (e) {
      console.warn('Failed to initialize custom keyboard bindings:', e);
    }

    unregisterShortcuts = registerShortcuts([
      {
        id: 'app-open-settings',
        description: 'Open settings',
        category: 'app',
        keys: [','],
        modifiers: { meta: true },
        allowInInputs: true,
        handler: () => openSettings(),
      },
      {
        id: 'app-new-project',
        description: 'New project',
        category: 'app',
        keys: ['n'],
        modifiers: { meta: true },
        handler: requestNewProject,
      },
      // New Window is Tauri-only (the web server rejects `new_window`). On
      // macOS the native File ▸ New Window accelerator (⇧⌘N) consumes the
      // keydown before the webview sees it and routes through the menu
      // listener instead, so this binding is effectively for Windows/Linux,
      // where the macOS-only menu — previously the sole caller of
      // `newWindow` — doesn't exist.
      ...(isTauri
        ? [
            {
              id: 'app-new-window',
              description: 'New window',
              category: 'app' as const,
              keys: ['n'],
              modifiers: { meta: true, shift: true },
              handler: requestNewWindow,
            },
          ]
        : []),
      // Back and Forward through the views visited (⌘[ / ⌘], ⌘← / ⌘→). The
      // definitions, and why the keys are swallowed with nowhere to go, are
      // historyShortcuts'.
      ...historyShortcuts(),
      {
        id: 'app-delete-project',
        description: 'Remove current project',
        category: 'app',
        keys: ['Backspace', 'Delete'],
        modifiers: { meta: true },
        handler: requestDeleteCurrentProject,
      },
      // The registry's first unmodified letter: the handler declines,
      // leaving the key alone, unless the project page is showing with no
      // dialog or menu open (see ProjectHome). Text fields never trigger it.
      {
        id: 'project-tags',
        description: 'Tag project',
        category: 'app',
        keys: ['t'],
        handler: requestOpenTagPicker,
      },
      // ⌘K: the project palette. The definition (key, input and key-repeat
      // rules, and why the key is swallowed even when a press does nothing)
      // is the palette's. Here: the store-reset and error screens have no
      // workspace to search or open a project in.
      commandPaletteShortcut(() => !storeIncompat && !storeError),
      {
        id: 'search-find',
        description: 'Find in open note/session',
        category: 'search',
        keys: ['f'],
        modifiers: { meta: true },
        allowInInputs: true,
        handler: () => {
          runSearchShortcut('find');
        },
      },
      {
        id: 'search-find-next',
        description: 'Find next match',
        category: 'search',
        keys: ['g'],
        modifiers: { meta: true },
        allowInInputs: true,
        handler: () => {
          runSearchShortcut('next');
        },
      },
      {
        id: 'search-find-previous',
        description: 'Find previous match',
        category: 'search',
        keys: ['g'],
        modifiers: { meta: true, shift: true },
        allowInInputs: true,
        handler: () => {
          runSearchShortcut('previous');
        },
      },
      {
        id: 'view-increase-size',
        description: 'Increase text size',
        category: 'view',
        keys: ['=', '+'],
        modifiers: { meta: true },
        allowInInputs: true,
        handler: increaseSize,
      },
      {
        id: 'view-decrease-size',
        description: 'Decrease text size',
        category: 'view',
        keys: ['-'],
        modifiers: { meta: true },
        allowInInputs: true,
        handler: decreaseSize,
      },
      {
        id: 'view-reset-size',
        description: 'Reset text size',
        category: 'view',
        keys: ['0'],
        modifiers: { meta: true },
        allowInInputs: true,
        handler: resetSize,
      },
      {
        id: 'app-previous-project',
        description: 'Previous project',
        category: 'app',
        keys: ['ArrowUp'],
        modifiers: { meta: true },
        handler: () => selectPreviousProject(),
      },
      {
        id: 'app-next-project',
        description: 'Next project',
        category: 'app',
        keys: ['ArrowDown'],
        modifiers: { meta: true },
        handler: () => selectNextProject(),
      },
    ]);

    try {
      storeIncompat = await commands.getStoreStatus();
    } catch (e) {
      storeError = e instanceof Error ? e.message : String(e);
    }

    // Offer to resume the sessions the last quit interrupted. Desktop main
    // window only: the backend holds the set until it is answered, and the
    // store-reset prompt wins when there is no store to resume against. Not awaited — the
    // dialog appears over the shell once the window shows.
    //
    // Loaded only once a `stagedctl project open` request parked before this
    // window was listening has been acted on. That request refuses while a
    // dialog is open, so loading the offer alongside it let the same command
    // end `opened` or `ui_busy` by whichever chain of round trips finished
    // first. In this order the project opens and the offer appears over it.
    // With nothing parked the wait is two round trips, started well before
    // this line, and it is capped (see `startupHandled`), so the offer is
    // never lost.
    if (isTauri && getWindowLabel() === 'main' && !storeIncompat && !storeError) {
      void projectOpenStartupHandled.then(() => resumeOnLaunch.load());
    }

    // Discover available agents in the background.
    const providers = await refreshProviders();

    // First launch: default to the first discovered agent so commit/note actions
    // don't run with an empty provider.
    if (preferences.recentAgents.length === 0 && providers.length > 0) {
      setAiAgent(providers[0].id);
    }

    // Check for `sq` CLI in the background if preferences did not need it.
    ensureSqAvailabilityLoaded();

    // Window was created hidden — show it now that the theme is applied,
    // and tell the backend it is revealed.
    await revealWindow();
    // Start the updater service in whichever window wins the ownership claim
    // (gated: only official release builds check).
    requestUpdaterLoopStart();
  });

  onDestroy(() => {
    destroyed = true;
    prPollingService.dispose();
    document.removeEventListener('keydown', handleKonamiKey);
    unguardDocumentScroll?.();
    unguardTouchTaps?.();
    unregisterShortcuts?.();
    unlistenMenu?.();
    unlistenReferenceCopy?.();
    unlistenSessionStatus?.();
    stopSessionStream();
    unlistenCacheInvalidation?.();
    unlistenPageLifecycle?.();
    unlistenAcpToolsReconciled?.();
    unlistenBranchBaseChanges?.();
    unlistenControlAuthorizations?.();
    unlistenProjectOpens?.();
    unlistenStoreReset?.();
    unlistenUpdaterOwnerAvailable?.();
    projectsDataStore.stopListeners();
    tagsStore.stopListeners();
    projectRunActionsStore.stopListening();
    stopUpdaterLoop?.();
    stopUpdaterMirror?.();
  });

  async function handleResetStore() {
    resetting = true;
    storeError = null;
    try {
      await commands.confirmResetStore();
      storeIncompat = null;
    } catch (e) {
      storeError = e instanceof Error ? e.message : String(e);
    } finally {
      resetting = false;
    }
  }

  // Quits rather than closing the window: closing the last window only hides
  // it, and there is no usable app behind this screen to come back to.
  function handleClose() {
    void commands.quitApp().catch((e) => console.error('Failed to quit:', e));
  }
</script>

<!-- Tab direction for the covered-view focus guards (here and in
     WorkspaceLayer). The blur reset covers a Tab keyup the webview never sees
     (the window deactivating or a native menu taking over mid-press). -->
<svelte:window
  onkeydowncapture={(e) => {
    tabDirection.inFlight = e.key === 'Tab' ? (e.shiftKey ? 'backward' : 'forward') : null;
  }}
  onkeyupcapture={(e) => {
    if (e.key === 'Tab') tabDirection.inFlight = null;
  }}
  onblur={() => (tabDirection.inFlight = null)}
/>

{#if preferences.loaded}
  {#if storeIncompat && storeIncompat.kind === 'needs_reset'}
    <main class="reset-shell">
      <div class="update-state">
        <div class="update-card">
          <div class="update-header">
            <h1 class="update-title">Update Required</h1>
            <span class="version-badge new">v{storeIncompat.appVersion}</span>
          </div>
          <p>
            Staged beta updates can require backwards-incompatible changes. The info stored by
            Staged (session history, notes) will be cleared, but your
            <strong>git repos and branches are not affected</strong>.
          </p>
          <div class="update-footer">
            <p class="version-hint">
              Not ready? Install <code>v{storeIncompat.dbAppVersion}</code> instead.
            </p>
            <div class="update-actions">
              <Button variant="ghost" size="sm" onclick={handleClose}>Close</Button>
              <Button variant="outline" size="sm" onclick={handleResetStore} disabled={resetting}>
                {resetting ? 'Resetting…' : 'Reset & Update'}
              </Button>
            </div>
          </div>
        </div>
      </div>
    </main>
  {:else if storeIncompat && storeIncompat.kind === 'too_new'}
    <main class="reset-shell">
      <div class="update-state">
        <div class="update-card">
          <div class="update-header">
            <h1 class="update-title">Update Staged</h1>
            <span class="version-badge new">v{storeIncompat.dbAppVersion}</span>
          </div>
          <p>
            This database was last used by a newer version of Staged. Please install
            <strong>v{storeIncompat.dbAppVersion}</strong> or newer to continue.
          </p>
          <div class="update-footer">
            <div></div>
            <div class="update-actions">
              <Button variant="ghost" size="sm" onclick={handleClose}>Close</Button>
            </div>
          </div>
        </div>
      </div>
    </main>
  {:else if navigation.initialRouteSettled}
    <!-- Held back until the persisted route is in place (bounded by
         INITIAL_ROUTE_TIMEOUT_MS): the whole main, not just the workspace,
         so the top bar's title and actions don't flip in either. -->
    <main>
      <TopBar />
      <div class="content">
        {#if storeError}
          <div class="error-state">
            <p>{storeError}</p>
          </div>
        {:else}
          <!-- The workspace stays mounted while settings or a diff is shown;
               the detail host below covers it, so returning is a hide/show
               instead of rebuilding the sidebar and project home and
               refetching everything they hold. Parked, it keeps its geometry
               (scroll positions, the cards' intersection state) and, on
               purpose, its style: on WebKit any style change on this element
               — `visibility`, `inert`, even `opacity` — or a change to its
               sibling position restyles the whole ~4k-node subtree (~55 ms),
               which is why it is covered rather than hidden and why the host
               is always present rather than conditionally rendered. -->
          <div
            class="workspace"
            aria-hidden={workspaceParked || undefined}
            bind:this={workspaceEl}
            onfocusin={handleWorkspaceFocusIn}
          >
            <!-- Two stacked layers in one grid cell. The home grid mounts on
                 the first visit and then stays, covered by the project layer
                 while a project is shown; the last project (or the repos
                 view) stays mounted under home, clipped, until another one
                 replaces it or it is released. Either direction is then a
                 hide/show and not a 3k-node rebuild plus the refetches. Both
                 hosts are always present, like the detail host: inserting
                 one as a sibling of the other's ~3k-node tree restyles that
                 whole tree on WebKit (~55 ms), so views mount inside a host
                 that is already there. The project host is clipped while
                 inactive (empty or not) so it doesn't cover the grid. -->
            <WorkspaceLayer active={navigation.homeActive}>
              {#if navigation.homeLayerRetained}
                <ProjectsList />
              {/if}
            </WorkspaceLayer>
            <WorkspaceLayer
              active={!navigation.homeActive}
              clipWhenInactive
              bind:element={projectLayerEl}
            >
              {#if navigation.projectLayer}
                {@const projectLayer = navigation.projectLayer}
                <!-- Hoisted out of ProjectHome so it survives project↔repos
                     and project↔board transitions. -->
                <ProjectsSidebar />
                {#if projectLayer.kind === 'repos'}
                  <ReposListView />
                {:else if projectLayer.kind === 'board'}
                  <BoardView groupId={projectLayer.groupId} />
                {:else}
                  <ProjectHome selectedProjectId={projectLayer.projectId} />
                {/if}
              {/if}
            </WorkspaceLayer>
          </div>
          <div
            class="detail-host"
            class:active={workspaceParked}
            tabindex="-1"
            bind:this={detailHostEl}
            onfocusin={handleHostFocusIn}
          >
            {#if navigation.activeView === 'settings'}
              <SettingsPage />
            {:else if navigation.currentRoute.kind === 'diff'}
              {@const diffRoute = navigation.currentRoute}
              <DiffModal
                branchId={diffRoute.branchId}
                projectId={diffRoute.projectId}
                commitSha={diffRoute.commitSha}
                scope={diffRoute.scope}
                reviewId={diffRoute.reviewId}
                beforeLabel={diffRoute.beforeLabel}
                afterLabel={diffRoute.afterLabel}
                readonly={diffRoute.readonly}
                commits={diffRoute.commits}
                baseBranchLabel={diffRoute.baseBranchLabel}
                branchLabel={diffRoute.branchLabel}
                projectName={diffRoute.projectName}
                githubRepo={diffRoute.githubRepo}
                subpath={diffRoute.subpath}
                onClose={() => closeDiffRouteIfCurrent(diffRoute)}
              />
            {/if}
          </div>
        {/if}
      </div>
    </main>
  {/if}

  {#if showSessionLab}
    <SessionLauncher onClose={() => (showSessionLab = false)} />
  {/if}

  <!-- Shared remove-project confirmation — serves every route's delete entry
       point (sidebar, landing grid, ProjectHome top bar/shortcut). -->
  <ProjectDeleteDialog />
  <!-- Shared transfer confirmation, likewise. -->
  <ProjectTransferDialog />
  <!-- "New tag…" from a project's context menu (the menu unmounts as it closes). -->
  <NewTagDialog />

  <!-- Launch-time "Resume interrupted sessions?" — opened by resumeOnLaunch.load()
       from onMount on the desktop main window; stays closed everywhere else. -->
  <ResumeOnLaunchDialog />
  <!-- "Allow <client> to control Staged?" for stagedctl connect requests; driven
       by controlAuthorization.pending, fed by the listener above. -->
  <ControlAuthorizationDialog />

  <ReferenceModalHost />
  <!-- ⌘K project palette — opened by the `search-projects` shortcut from any
       view; searches every project, whatever this window is filtered to. -->
  <CommandPalette />
  <!-- Toasts stack at the bottom right, clear of the content, except on a
       phone, where the bottom of the screen is the chat composer's Send
       button (and its on-screen keyboard): a toast there — the Undo offered
       for a removed quote, for one — sat over Send for its lifetime, and a
       tap meant for it after it had gone sent the message. On a phone they
       drop in from the top, over the dialog header — the full width of the
       screen (svelte-sonner's narrow layout), Close button included — so
       there they stay half as long and stack behind one another rather
       than expanded, to cover as little of the header for as short a time
       as the Undo needs. A press on a toast is kept from counting as a
       press outside a dialog wherever the toast is (dialog-content.svelte
       looks for the toaster up the target's ancestors, not at a position). -->
  <Toaster
    position={viewport.sheetMenus ? 'top-center' : 'bottom-right'}
    visibleToasts={4}
    duration={viewport.sheetMenus ? 4000 : 8000}
    closeButton
    expand={!viewport.sheetMenus}
    offset={safeAreaOffset('24px')}
    mobileOffset={safeAreaOffset('16px')}
  />
{/if}

<style>
  :global(body) {
    margin: 0;
    padding: 0;
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, Oxygen, Ubuntu, sans-serif;
    background-color: var(--bg-chrome);
    color: var(--text-primary);
  }

  /* The dynamic viewport, not 100vh: iOS Safari's 100vh is the viewport with
     its toolbar hidden, 40 px taller than <body>, and that overflow is what
     focus restoring scrolled <body> by (issue 02) and what hid the bottom of
     every pane under the toolbar (issue 08). 100vh stays as the fallback for
     webviews without dynamic units. */
  main {
    display: flex;
    flex-direction: column;
    height: 100vh;
    height: 100dvh;
    overflow: hidden;
    background-color: var(--bg-chrome);
    /* index.html sets viewport-fit=cover, so the page runs under the notch
       and the home indicator wherever there are any. Surfaces run to the
       screen's edges and only their content is inset: the TopBar pads the
       top inset itself so its background fills the status bar, and each
       pane's content pads the bottom inset (ProjectsList, ProjectHome,
       SplashScreen, ReposListView, ProjectsSidebar, SettingsPage,
       DiffModal) so it scrolls behind the home indicator and its end can
       still scroll clear of it. The side insets (landscape, around the
       Dynamic Island) stay here. Every inset is 0 on desktop. */
    padding: 0 env(safe-area-inset-right) 0 env(safe-area-inset-left);
  }

  /* One grid cell shared by the workspace and the detail host over it, so
     the parked workspace keeps exactly the box it had and the detail view
     gets the same box the flex column used to give it. */
  .content {
    flex: 1;
    min-height: 0;
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    grid-template-rows: minmax(0, 1fr);
  }

  /* One grid cell shared by the home and project layers (WorkspaceLayer),
     each a flex row of sidebar + view. Its own stacking context, so the
     host's z-index wins over the sticky and positioned descendants in here. */
  .workspace {
    grid-area: 1 / 1;
    min-width: 0;
    min-height: 0;
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    grid-template-rows: minmax(0, 1fr);
    background-color: var(--bg-chrome);
    overflow: hidden;
    isolation: isolate;
  }

  /* Settings / diff: reproduces the flex column their roots were written
     for. Hidden (not hit-testable) while empty so the workspace under it
     stays usable; its views paint their own opaque background. */
  .detail-host {
    grid-area: 1 / 1;
    position: relative;
    z-index: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    visibility: hidden;
    outline: none;
  }

  .detail-host.active {
    visibility: visible;
  }

  .reset-shell {
    /* No TopBar here to take the top inset. */
    padding-top: env(safe-area-inset-top);
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .error-state {
    display: flex;
    align-items: center;
    justify-content: center;
    flex: 1;
    color: var(--ui-danger);
  }

  .update-state {
    display: flex;
    align-items: center;
    justify-content: center;
    flex: 1;
  }

  .update-card {
    width: 460px;
    display: flex;
    flex-direction: column;
    gap: 16px;
  }

  /* A phone is narrower than the card: keep it on screen, 16px clear of
     each edge. */
  @media (pointer: coarse) {
    .update-card {
      width: min(460px, 100vw - 32px);
    }
  }

  .update-header {
    display: flex;
    align-items: baseline;
    gap: 10px;
  }

  .update-title {
    margin: 0;
    font-size: 22px;
    font-weight: 700;
    color: var(--text-primary);
    letter-spacing: -0.03em;
  }

  .version-badge.new {
    font-family: 'SF Mono', 'Menlo', monospace;
    font-size: var(--size-xs);
    font-weight: 600;
    padding: 2px 7px;
    border-radius: 4px;
    background-color: rgba(63, 185, 80, 0.12);
    color: var(--ui-accent);
  }

  .update-card > p {
    margin: 0;
    font-size: var(--size-sm);
    color: var(--text-muted);
    line-height: 1.6;
  }

  .update-footer {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
  }

  .version-hint {
    margin: 0;
    font-size: var(--size-xs);
    color: var(--text-faint);
  }

  .version-hint code {
    font-family: 'SF Mono', 'Menlo', monospace;
    font-size: var(--size-xs);
    padding: 1px 5px;
    background-color: var(--bg-elevated);
    border-radius: 3px;
    color: var(--text-muted);
  }

  .update-actions {
    display: flex;
    gap: 8px;
    flex-shrink: 0;
  }
</style>
