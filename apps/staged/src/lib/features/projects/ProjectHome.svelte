<!--
  ProjectHome.svelte - Project workspace page

  In app navigation this is the "project page". It can render a single selected
  project (detail view) or multiple projects when no filter is provided.
-->
<script lang="ts">
  import { onMount } from 'svelte';
  import AlertCircle from '@lucide/svelte/icons/alert-circle';
  import CirclePause from '@lucide/svelte/icons/circle-pause';
  import Cloud from '@lucide/svelte/icons/cloud';
  import CloudUpload from '@lucide/svelte/icons/cloud-upload';
  import Laptop from '@lucide/svelte/icons/laptop';
  import Pause from '@lucide/svelte/icons/pause';
  import Plus from '@lucide/svelte/icons/plus';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import type {
    Project,
    ProjectRepo,
    Branch,
    WorkspaceStatus,
    StoreIncompatibility,
  } from '../../types';
  import * as commands from '../../api/commands';
  import { listenToRepoActionsDetection } from '../actions/actions';
  import { projectDisplayName } from '../../shared/utils';
  import { leaveGoneProject, onViewHidden, selectProject } from '../layout/navigation.svelte';
  import TopBarPortal from '../layout/TopBarPortal.svelte';
  import { useWorkspaceLayer } from '../layout/workspaceLayer';
  import ProjectSection from './ProjectSection.svelte';
  import type { RepoSelection as RepoPickerSelection } from '../../shared/githubUrl';
  import AddRepoModal from './AddRepoModal.svelte';
  import NewProjectModal from './NewProjectModal.svelte';
  import SplashScreen from './SplashScreen.svelte';
  import Spinner from '../../shared/Spinner.svelte';
  import { Button } from '$lib/components/ui/button';
  import { workspaceLifecycle } from './workspaceLifecycle.svelte';
  import { projectActions } from './projectActions.svelte';
  import ProjectTransferBanner from './ProjectTransferBanner.svelte';
  import { transferActionLabel, transferDirectionFrom } from './projectTransfer';
  import { bloxAvailable } from '../settings/sq.svelte';
  import { projectRunActionsStore } from '../../stores/projectRunActions.svelte';
  import { projectsDataStore } from '../../stores/projectsData.svelte';
  import { tagsStore } from '../../stores/tags.svelte';
  import {
    canDeleteProjectWithoutConfirmation,
    computeSafeToDeleteSignature,
  } from './projectDeleteSafety';
  import { addRepoBlocker } from './addRepoBlocker';
  import { addBranchToProject, addRepoToProject } from './projectAdds';
  import type { StackOn } from './repoBranches';
  import { BranchDeletion } from '../branches/branchDeletion.svelte';
  import DeleteBranchDialog from '../branches/DeleteBranchDialog.svelte';
  import { repoSeedFromNewProjectEvent } from './newProjectEvent';

  interface Props {
    selectedProjectId?: string | null;
  }

  let { selectedProjectId = null }: Props = $props();

  // Data comes from the shared projectsData store (module-scoped, survives
  // route changes); this view only owns UI state and view-lifecycle policy.
  let projects = $derived(projectsDataStore.projects);
  let branchesByProject = $derived(projectsDataStore.branchesByProject);
  let reposByProject = $derived(projectsDataStore.reposByProject);
  let repoCountsByProject = $derived(projectsDataStore.repoCountsByProject);
  let deletingProjectNames = $derived(projectsDataStore.deletingProjectNames);

  /** Repos keyed by repo id for ProjectSection's branch.projectRepoId lookups. */
  let reposById = $derived.by(() => {
    const map = new Map<string, ProjectRepo>();
    for (const repos of reposByProject.values()) {
      for (const repo of repos) map.set(repo.id, repo);
    }
    return map;
  });

  // The store-status check runs before the first ensureLoaded call; hold the
  // loading state until it settles so the splash screen doesn't flash.
  let storeCheckPending = $state(true);
  // The store's `loaded` only covers the project list, so wait for the
  // selected project's own branches too. Gated on the project still being in
  // the list: a stale or deleted id must not pin the view in loading forever,
  // and the "selected project vanished → leaveGoneProject()" effect below needs
  // `loading` to clear so it can fire.
  let selectedProjectPending = $derived(
    !!selectedProjectId &&
      projects.some((project) => project.id === selectedProjectId) &&
      !projectsDataStore.isProjectHydrated(selectedProjectId)
  );
  let loading = $derived(storeCheckPending || projectsDataStore.loading || selectedProjectPending);
  // Store-status/reset failures are view-local; load failures come from the store.
  let viewError = $state<string | null>(null);
  let error = $derived(viewError ?? projectsDataStore.error);

  let initialLoadComplete = false;
  let lastSelectedProjectId: string | null = null;

  // Store health — if non-null the DB needs a reset before we can proceed
  let storeIncompat = $state<StoreIncompatibility | null>(null);
  let resetting = $state(false);

  // Modal state
  let showNewProjectModal = $state(false);
  let newProjectInitialRepo = $state<RepoPickerSelection | null>(null);
  let showAddRepoModal = $state(false);
  // The project the Add Repository dialog adds to, and the repo it opens on:
  // the selected project from the top bar, or a card's project and repo from
  // the card's "Add Branch".
  let addRepoProjectId = $state<string | null>(null);
  let addRepoInitialRepo = $state<RepoPickerSelection | null>(null);
  // The branch a card's "New Branch on Top" adds the new branch on.
  let addRepoStackOn = $state<StackOn | null>(null);

  // Project-detail top-bar title handoff.
  let mainPanelEl = $state<HTMLDivElement | null>(null);
  let projectTitleElement = $state<HTMLHeadingElement | null>(null);
  let showTopBarProjectName = $state(false);

  // Branch delete confirmation and the deletes in flight (remove-project
  // confirmation lives in the shared projectActions module + App-level
  // ProjectDeleteDialog)
  const branchDeletion = new BranchDeletion();

  // Off screen (home shown over this project, or parked under settings / the
  // diff view), these would stay open on top.
  onViewHidden(() => {
    showNewProjectModal = false;
    showAddRepoModal = false;
    branchDeletion.cancel();
  });

  // The workspace's project layer (App.svelte); the home grid stays mounted
  // under it, so window-level requests need to know which view is on screen.
  const layer = useWorkspaceLayer();
  // Guards the delete shortcut while the async safe-to-delete check is in flight,
  // before projectActions.pendingDelete/deletingProjectNames are set, so a held
  // key only deletes once.
  let deleteShortcutPending = $state(false);
  // Bumped by the T shortcut; the project's tag pills open their picker on
  // each bump.
  let tagPickerRequest = $state(0);

  // Set on unmount so checkStoreAndLoad's continuation can't hydrate a project
  // this view no longer shows (the retained layer is released when its project
  // is deleted, which can land mid-load).
  let destroyed = false;

  // Setup errors come from the shared workspace lifecycle orchestrator.
  let worktreeErrors = $derived(workspaceLifecycle.getWorktreeErrors());
  let workspaceErrors = $derived(workspaceLifecycle.getWorkspaceErrors());

  // Action detection state
  let detectingProjectIds = $state<Set<string>>(new Set());

  onMount(() => {
    // Backend/window listeners for the shared data (pr-status-changed,
    // session-status-changed, project-setup-progress, cache-stale) live in
    // the projectsData and projectRunActions stores, started once from
    // App.svelte.
    workspaceLifecycle.start({
      getBranchesByProject: () => projectsDataStore.branchesByProject,
      setBranchesByProject: (next) => projectsDataStore.setBranchesByProject(next),
      isProjectDeleting: (projectId) => projectsDataStore.isProjectDeleting(projectId),
      isProjectTransferring: (projectId) => projectsDataStore.isProjectTransferring(projectId),
      getProjectLocation: (projectId) =>
        projectsDataStore.projects.find((p) => p.id === projectId)?.location ?? null,
      refreshTransferredProject: (projectId) =>
        projectsDataStore.refreshTransferredProject(projectId),
    });
    checkStoreAndLoad();

    const onNewProject = (event: Event) => {
      if (!layer.visible) return;
      handleNewProject(repoSeedFromNewProjectEvent(event));
    };
    window.addEventListener('staged:new-project', onNewProject);
    const onDeleteCurrentProject = (event: Event) => {
      if (!layer.visible) return;
      handleDeleteCurrentProjectShortcut(event);
    };
    window.addEventListener('staged:delete-current-project', onDeleteCurrentProject);
    const onOpenTagPicker = (event: Event) => {
      if (!layer.visible) return;
      handleOpenTagPickerShortcut(event);
    };
    window.addEventListener('staged:open-tag-picker', onOpenTagPicker);

    const unlistenDetection = listenToRepoActionsDetection((event) => {
      const matchingProjectIds = projectsDataStore.projects
        .filter((p) => p.githubRepo === event.githubRepo && p.subpath === event.subpath)
        .map((p) => p.id);
      if (matchingProjectIds.length === 0) return;

      const next = new Set(detectingProjectIds);
      for (const projectId of matchingProjectIds) {
        if (event.detecting) {
          next.add(projectId);
        } else {
          next.delete(projectId);
        }
      }
      detectingProjectIds = next;
    });

    return () => {
      destroyed = true;
      window.removeEventListener('staged:new-project', onNewProject);
      window.removeEventListener('staged:delete-current-project', onDeleteCurrentProject);
      window.removeEventListener('staged:open-tag-picker', onOpenTagPicker);
      unlistenDetection();
      workspaceLifecycle.stop();
    };
  });

  async function checkStoreAndLoad() {
    try {
      const status = await commands.getStoreStatus();
      if (destroyed) return;
      if (status) {
        storeIncompat = status;
        return;
      }
      // ensureLoaded resolves on the project list alone, so the selected
      // project's branches are always ours to fetch — on a cold start the
      // store's idle drip dedupes into this one request.
      const load = projectsDataStore.ensureLoaded();
      storeCheckPending = false;
      await load;
      if (destroyed) return;
      lastSelectedProjectId = selectedProjectId;
      initialLoadComplete = true;
      if (selectedProjectId) {
        void projectsDataStore.hydrateProject(selectedProjectId);
      }
      void hydrateActionDetection();
    } catch (e) {
      viewError = e instanceof Error ? e.message : String(e);
    } finally {
      storeCheckPending = false;
    }
  }

  async function handleResetStore() {
    resetting = true;
    try {
      await commands.confirmResetStore();
      storeIncompat = null;
      viewError = null;
      await projectsDataStore.refresh();
    } catch (e) {
      viewError = e instanceof Error ? e.message : String(e);
    } finally {
      resetting = false;
    }
  }

  // Quits rather than closing the window: closing the last window only hides
  // it, and there is no usable app behind this screen to come back to.
  function handleClose() {
    void commands.quitApp().catch((e) => console.error('Failed to quit:', e));
  }

  // View-lifecycle side effects wired off the store's branch data — worktree/
  // workspace setup and run-action hydration. Both dedupe internally (the
  // run-action store skips a call whose project/branch membership is
  // unchanged), so re-running on every branch map reassignment is cheap. They
  // stay out of the store deliberately: they are this view's policies, not
  // properties of the data. The branch session queue is not driven from here:
  // the backend kicks it on startup and whenever a branch becomes ready.
  $effect(() => {
    const branchMap = projectsDataStore.branchesByProject;
    for (const [projectId, branches] of branchMap) {
      if (branches.length > 0) {
        workspaceLifecycle.enqueueInitialSetup(projectId, branches);
      }
    }
    projectRunActionsStore.hydrateFromProjectBranches(branchMap).catch(console.error);
  });

  let actionDetectionToken = 0;

  async function hydrateActionDetection() {
    const token = ++actionDetectionToken;
    try {
      const contexts = await commands.listActionContexts();
      if (token !== actionDetectionToken) return;
      detectingProjectIds = new Set(
        projectsDataStore.projects
          .filter((project) =>
            contexts.some(
              (context) =>
                context.detectingActions &&
                context.githubRepo === project.githubRepo &&
                context.subpath === project.subpath
            )
          )
          .map((project) => project.id)
      );
    } catch (e) {
      console.error('[ProjectHome] Failed to load action contexts:', e);
    }
  }

  $effect(() => {
    const projectId = selectedProjectId;
    if (!initialLoadComplete) return;
    if (projectId === lastSelectedProjectId) return;
    lastSelectedProjectId = projectId;
    // Foreground-refresh the newly selected project; ensureLoaded's
    // background revalidation drips the rest through the idle queue.
    void projectsDataStore.ensureLoaded();
    if (projectId) {
      void projectsDataStore.hydrateProject(projectId);
    }
    void hydrateActionDetection();
  });

  let visibleProjects = $derived(
    selectedProjectId ? projects.filter((project) => project.id === selectedProjectId) : projects
  );
  let hasContent = $derived(visibleProjects.length > 0);
  let selectedProject = $derived(
    selectedProjectId ? projects.find((project) => project.id === selectedProjectId) || null : null
  );

  function updateTopBarProjectNameVisibility(): void {
    if (!selectedProject || !mainPanelEl || !projectTitleElement) {
      showTopBarProjectName = false;
      return;
    }

    const panelTop = mainPanelEl.getBoundingClientRect().top;
    const titleBottom = projectTitleElement.getBoundingClientRect().bottom;
    showTopBarProjectName = titleBottom <= panelTop + 1;
  }

  function setProjectTitleElement(element: HTMLHeadingElement | null): void {
    projectTitleElement = element;
    updateTopBarProjectNameVisibility();
  }

  $effect(() => {
    selectedProject;
    projectTitleElement;
    mainPanelEl;
    loading;

    if (typeof requestAnimationFrame !== 'function') {
      updateTopBarProjectNameVisibility();
      return;
    }

    const frame = requestAnimationFrame(updateTopBarProjectNameVisibility);
    return () => cancelAnimationFrame(frame);
  });

  let selectedProjectDeleting = $derived(
    selectedProject ? deletingProjectNames.has(selectedProject.id) : false
  );
  let selectedProjectTransferring = $derived(
    selectedProject ? projectsDataStore.isProjectTransferring(selectedProject.id) : false
  );
  // Transfer offers the other location; a project with no repo has nothing to
  // move, and without the `sq` CLI neither direction can reach Blox.
  let selectedProjectTransferLabel = $derived(
    selectedProject && bloxAvailable() && (repoCountsByProject.get(selectedProject.id) ?? 0) > 0
      ? transferActionLabel(transferDirectionFrom(selectedProject.location))
      : null
  );
  let selectedProjectDetecting = $derived(
    selectedProject ? detectingProjectIds.has(selectedProject.id) : false
  );
  // Track which projects are safe to delete (for button styling)
  let safeToDeleteProjects = $state<Set<string>>(new Set());
  let selectedProjectSafeToDelete = $derived(
    selectedProject ? safeToDeleteProjects.has(selectedProject.id) : false
  );
  let selectedProjectAddRepoBlocker = $derived(
    selectedProject
      ? addRepoBlocker(selectedProject, branchesByProject.get(selectedProject.id) || [])
      : null
  );
  let selectedProjectAddRepoDisabled = $derived(
    !selectedProject ||
      selectedProjectDeleting ||
      selectedProjectTransferring ||
      selectedProjectAddRepoBlocker !== null
  );
  let addRepoProject = $derived(
    addRepoProjectId ? projects.find((project) => project.id === addRepoProjectId) || null : null
  );
  let addRepoModalOpen = $derived(showAddRepoModal && !!addRepoProject);

  // Update safe-to-delete status when branches change.
  // Only check visible projects — calling hasUnpushedCommits for every
  // project wastes IPC round-trips (especially expensive for remote branches)
  // and the result is only consumed in the visibleProjects render loop.
  // Signature of the last inputs the safe-to-delete check actually ran against.
  // Background hydration/pollers reassign visibleProjects/branchesByProject/
  // repoCountsByProject many times per switch even when the fields this check
  // depends on are unchanged; deduping on the signature keeps the expensive
  // per-branch git work from re-firing on every reassignment.
  let lastSafeSignature: string | null = null;
  // Set when a branch's `prState` actually flips (e.g. OPEN → MERGED) between
  // runs — with the pr-status-changed listener living in the projectsData
  // store, the transition is detected here by diffing against the previous
  // run. A live transition while parked on a project is not a switch-time
  // hydration storm, so the recompute below takes a prompt (next-tick) path
  // instead of the idle window — keeping the delete button in step with the
  // branch card's badge. Consumed (reset) by the effect once it acts on it.
  let prStateTransitionPending = false;
  let lastKnownPrStates = new Map<string, Branch['prState']>();
  $effect(() => {
    // Read reactive deps synchronously so the effect re-subscribes correctly.
    const projectsSnapshot = visibleProjects;
    const branches = branchesByProject;
    const repoCounts = repoCountsByProject;

    // Diff prState across all branches (not just visible ones) so a flip
    // elsewhere still arms the fast path for the next genuine recompute.
    const nextPrStates = new Map<string, Branch['prState']>();
    for (const branchList of branches.values()) {
      for (const b of branchList) {
        nextPrStates.set(b.id, b.prState);
        const previous = lastKnownPrStates.get(b.id);
        if (previous !== undefined && previous !== b.prState) {
          prStateTransitionPending = true;
        }
      }
    }
    lastKnownPrStates = nextPrStates;

    const signature = computeSafeToDeleteSignature(projectsSnapshot, branches, repoCounts);
    if (signature === lastSafeSignature) {
      // Inputs relevant to the result are unchanged — skip the git work.
      // Leave any pending fast-path signal intact so the next genuine recompute
      // still picks it up.
      return;
    }

    // Consume the fast-path signal here (after the dedup gate) so a no-op
    // re-fire never burns it. A live PR-state transition recomputes promptly;
    // every other input change stays on the idle path that protects switches.
    const fastPath = prStateTransitionPending;
    prStateTransitionPending = false;

    // Bail out of stale work: if the effect re-fires (or the component tears
    // down) before this run resolves, `stale` flips so we neither spawn the
    // git loop's tail nor clobber newer state.
    let stale = false;
    let idleHandle: number | undefined;

    const updateSafeStatus = async () => {
      // Parallelize across projects so the project-home grid doesn't serialize
      // every project's git work.
      const results = await Promise.all(
        projectsSnapshot.map(async (project) => {
          const projectBranches = branches.get(project.id) || [];
          const repoCount = repoCounts.get(project.id) || 0;

          // Don't show red styling for projects with no repos — there's nothing
          // to call attention to when no repositories have been added yet.
          if (repoCount === 0) {
            return { id: project.id, safe: false };
          }

          const safe = await canDeleteProjectWithoutConfirmation({
            branches: projectBranches,
            repoCount,
            hasUnpushedCommits: commands.hasUnpushedCommits,
          });
          return { id: project.id, safe };
        })
      );

      if (stale) return;

      const nextSafe = new Set<string>();
      for (const { id, safe } of results) {
        if (safe) nextSafe.add(id);
      }
      safeToDeleteProjects = nextSafe;
      // Only record the signature once the check actually completes. If this
      // run is cancelled (re-fire/teardown) before it gets here, the signature
      // stays unchanged so the next fire reschedules instead of dropping the
      // check permanently for that signature.
      lastSafeSignature = signature;
    };

    // A live PR-state transition (fast path) settles on the next tick so the
    // delete button keeps pace with the branch card's badge. Everything else
    // defers off the critical render path: let the switch's keyed-block swap
    // flush first, then settle the cosmetic styling during idle. The timeout
    // guarantees the check still runs even while the main thread stays busy
    // through the post-switch hydration window (otherwise an idle callback can
    // be deferred indefinitely under sustained load).
    const useIdle = !fastPath && typeof requestIdleCallback === 'function';
    const schedule = useIdle
      ? (cb: () => void) => requestIdleCallback(cb, { timeout: 2000 })
      : (cb: () => void) => setTimeout(cb, 0) as unknown as number;
    const cancel = useIdle
      ? (handle: number) => cancelIdleCallback(handle)
      : (handle: number) => clearTimeout(handle);

    idleHandle = schedule(() => {
      void updateSafeStatus();
    });

    return () => {
      stale = true;
      if (idleHandle !== undefined) cancel(idleHandle);
    };
  });

  // The project this view shows is gone (deleted here or elsewhere): leave
  // it, on screen or retained under home (navigation.leaveGoneProject).
  $effect(() => {
    if (projectsDataStore.loaded && !loading && selectedProjectId && !selectedProject) {
      leaveGoneProject(selectedProjectId, layer.active);
    }
  });

  // ── Project actions ──

  function handleNewProject(initialRepo: RepoPickerSelection | null = null) {
    newProjectInitialRepo = initialRepo;
    showNewProjectModal = true;
  }

  function handleProjectCreated(project: Project) {
    // The store registers the project synchronously and hydrates branches and
    // repos in the background, so the modal closes instantly.
    projectsDataStore.projectCreated(project);
    showNewProjectModal = false;
    selectProject(project.id);
  }

  // The backend's name write publishes on the store change feed, so the
  // project-changed refetch makes the new name authoritative in this window
  // and any peer. Painting it into the shared store first means the detail
  // title, sidebar row and sticky top-bar echo don't wait out the feed's
  // coalescing window.
  async function handleRenameProject(projectId: string, name: string): Promise<Project> {
    const project = await commands.renameProject(projectId, name);
    projectsDataStore.projectRenamed(project.id, project.name);
    return project;
  }

  function handleDeleteCurrentProjectShortcut(event: Event) {
    if (
      !selectedProject ||
      deleteShortcutPending ||
      selectedProjectDeleting ||
      selectedProjectTransferring ||
      projectActions.pendingDelete ||
      projectActions.pendingTransfer ||
      branchDeletion.pending ||
      showNewProjectModal ||
      addRepoModalOpen
    ) {
      return;
    }

    event.preventDefault();
    deleteShortcutPending = true;
    void projectActions.requestRemoveProject(selectedProject).finally(() => {
      deleteShortcutPending = false;
    });
  }

  /**
   * The T shortcut: open the selected project's tag picker. Unhandled (so the
   * key does nothing) while the project is going away, before tags load, or
   * while a dialog, popover or menu is open — the key belongs to that.
   */
  function handleOpenTagPickerShortcut(event: Event) {
    if (
      !selectedProject ||
      !tagsStore.loaded ||
      selectedProjectDeleting ||
      projectActions.pendingDelete ||
      projectActions.pendingTransfer ||
      branchDeletion.pending ||
      showNewProjectModal ||
      addRepoModalOpen ||
      document.querySelector('[role="dialog"], [role="alertdialog"], [role="menu"]')
    ) {
      return;
    }

    event.preventDefault();
    tagPickerRequest++;
  }

  // ── Branch actions ──

  /**
   * Open the Add Repository dialog for `projectId`, on `initialRepo` if
   * given, and with `stackOn` as the parent of a branch added to its repo.
   */
  function openAddRepoModal(
    projectId: string,
    initialRepo: RepoPickerSelection | null = null,
    stackOn: StackOn | null = null
  ) {
    addRepoProjectId = projectId;
    addRepoInitialRepo = initialRepo;
    addRepoStackOn = stackOn;
    showAddRepoModal = true;
  }

  /**
   * A card's "Add Branch": the dialog, opened on the card's repository. The
   * project has that repo + subpath, so the dialog adds a branch to it.
   */
  function handleAddBranchRequest(branchId: string, project: Project) {
    const branch = (branchesByProject.get(project.id) || []).find((b) => b.id === branchId);
    const repo = branch?.projectRepoId ? reposById.get(branch.projectRepoId) : undefined;
    if (!repo) return;
    openAddRepoModal(project.id, {
      nameWithOwner: repo.githubRepo,
      subpath: repo.subpath ?? undefined,
    });
  }

  /**
   * A card's "New Branch on Top": the dialog, opened on the card's
   * repository with the card's branch as the new branch's base. `base` is
   * that branch's name on origin, and the card has seen to it that the
   * branch is pushed.
   */
  function handleNewBranchOnTopRequest(branchId: string, base: string, project: Project) {
    const branch = (branchesByProject.get(project.id) || []).find((b) => b.id === branchId);
    const repo = branch?.projectRepoId ? reposById.get(branch.projectRepoId) : undefined;
    if (!branch || !repo) return;
    openAddRepoModal(
      project.id,
      { nameWithOwner: repo.githubRepo, subpath: repo.subpath ?? undefined },
      { projectRepoId: repo.id, branchName: branch.branchName, base }
    );
  }

  function getRemoteWorkspaceStatus(project: Project | null): WorkspaceStatus | null {
    if (!project || project.location !== 'remote') return null;
    return (
      (branchesByProject.get(project.id) || []).find((b) => b.workspaceStatus)?.workspaceStatus ??
      null
    );
  }

  function getRemoteWorkstationName(project: Project | null): string | null {
    if (!project || project.location !== 'remote') return null;
    return (
      (branchesByProject.get(project.id) || []).find((b) => b.workspaceName)?.workspaceName ?? null
    );
  }

  function statusLabel(status: WorkspaceStatus | null): string {
    switch (status) {
      case 'starting':
        return 'Provisioning';
      case 'running':
        return 'Running';
      case 'stopped':
        return 'Stopped';
      case 'suspended':
        return 'Suspended';
      case 'error':
        return 'Error';
      default:
        return '';
    }
  }

  async function handleModalRepoSelected(selection: RepoPickerSelection) {
    const project = addRepoProject;
    if (!project) return;
    showAddRepoModal = false;
    await addRepoToProject(project.id, selection);
  }

  async function handleModalBranchSelected(repo: ProjectRepo, selection: RepoPickerSelection) {
    const project = addRepoProject;
    if (!project) return;
    showAddRepoModal = false;
    await addBranchToProject(project.id, repo.id, selection);
  }

  $effect(() => {
    branchesByProject;
    // Setup skips a branch whose type doesn't match its project's location
    // until the two agree, which may happen on the project list's side.
    projectsDataStore.projects;
    if (!loading) {
      workspaceLifecycle.scheduleKickoff();
    }
  });

  // A transfer's branches are skipped by the setup above while it runs; once
  // it ends the project is refetched and the kickoff provisions it from the
  // fresh lists (a branch with nothing to carry lands as a workspace still to
  // start, or a local branch without a worktree). Diffed here, not in the
  // store: setting branches up is this view's policy, as for the kickoff
  // above.
  let lastTransferring = new Set<string>();
  $effect(() => {
    const transferring = new Set(projectsDataStore.transferringProjects.keys());
    for (const projectId of lastTransferring) {
      if (!transferring.has(projectId)) workspaceLifecycle.transferFinished(projectId);
    }
    lastTransferring = transferring;
  });

  async function setupBranchWorktree(branchId: string, projectId: string): Promise<void> {
    await workspaceLifecycle.retryWorktree(branchId, projectId);
  }

  function handleDeleteBranchRequest(branchId: string, project: Project) {
    const branches = branchesByProject.get(project.id) || [];
    const branch = branches.find((b) => b.id === branchId);
    if (branch) {
      branchDeletion.request(branch, branches, reposByProject.get(project.id) || []);
    }
  }

  async function handleRenameBranch(branchId: string, projectId: string, branchName: string) {
    try {
      const updated = await commands.renameBranch(branchId, branchName);
      const existing = branchesByProject.get(projectId) || [];
      projectsDataStore.setBranchesByProject(
        new Map(branchesByProject).set(
          projectId,
          existing.map((b) => (b.id === updated.id ? updated : b))
        )
      );
    } catch (e) {
      console.error('Failed to rename branch:', e);
      throw e;
    }
  }

  async function handleMoveBranch(
    branchId: string,
    sourceProjectId: string,
    targetProjectId: string
  ) {
    try {
      await commands.moveBranch(branchId, targetProjectId);
      // A move reshapes both ends: the branch leaves one project's list and
      // joins the other's, and each project's repos may have changed with it.
      await Promise.all([
        projectsDataStore.refreshProject(sourceProjectId),
        projectsDataStore.refreshProject(targetProjectId),
      ]);
    } catch (e) {
      console.error('Failed to move branch:', e);
      throw e;
    }
  }
</script>

<TopBarPortal
  title={selectedProject ? '' : 'Project'}
  center={projectTopBarCenter}
  badges={projectTopBarBadges}
  rightActions={projectTopBarRightActions}
/>

{#snippet projectTopBarCenter()}
  {#if selectedProject && showTopBarProjectName}
    {@const topBarProjectName = projectDisplayName(selectedProject)}
    <span class="top-bar-project-name" title={topBarProjectName}>{topBarProjectName}</span>
  {/if}
{/snippet}

{#snippet projectTopBarBadges()}
  {@const workspaceStatus = getRemoteWorkspaceStatus(selectedProject)}
  {@const workstationName = getRemoteWorkstationName(selectedProject)}

  {#if selectedProjectDeleting}
    <span class="top-bar-badge" role="status" aria-live="polite">
      <Spinner size={12} />
      <span>Deleting</span>
    </span>
  {/if}

  {#if selectedProjectDetecting}
    <span class="top-bar-badge">
      <Spinner size={12} />
      <span>Detecting actions</span>
    </span>
  {/if}

  {#if workspaceStatus}
    <span
      class="top-bar-badge workspace-badge"
      class:starting={workspaceStatus === 'starting'}
      class:running={workspaceStatus === 'running'}
      class:stopped={workspaceStatus === 'stopped'}
      class:suspended={workspaceStatus === 'suspended'}
      class:error={workspaceStatus === 'error'}
      title={workspaceStatus === 'running' && workstationName ? workstationName : undefined}
    >
      {#if workspaceStatus === 'starting'}
        <Spinner size={12} />
      {:else if workspaceStatus === 'running'}
        <Cloud size={12} />
      {:else if workspaceStatus === 'stopped'}
        <CirclePause size={12} />
      {:else if workspaceStatus === 'suspended'}
        <Pause size={12} />
      {:else if workspaceStatus === 'error'}
        <AlertCircle size={12} />
      {/if}
      <span class="status-label">{statusLabel(workspaceStatus)}</span>
      {#if workspaceStatus === 'suspended' && workstationName && selectedProject}
        <Button
          variant="ghost"
          class="ml-1 h-auto rounded-none border-l border-[var(--border-muted)] bg-transparent px-1 py-0 text-[length:calc(var(--size-xs)-1px)] font-semibold text-[var(--ui-accent)] shadow-none focus-visible:ring-0 hover:bg-transparent hover:text-[var(--ui-accent)] hover:underline"
          onclick={() => workspaceLifecycle.resumeWorkspace(selectedProject!.id, workstationName)}
        >
          Resume
        </Button>
      {/if}
    </span>
  {/if}
{/snippet}

{#snippet projectTopBarRightActions()}
  {#if selectedProject && !selectedProjectDeleting}
    <span class="add-repo-action inline-flex" title={selectedProjectAddRepoBlocker ?? 'Add repo'}>
      <Button
        variant="ghost"
        size="sm"
        class="top-bar-action group h-[28px] gap-1.5 text-foreground hover:bg-[var(--ui-selection)] hover:text-foreground"
        aria-label="Add Repo"
        onclick={() => selectedProject && openAddRepoModal(selectedProject.id)}
        disabled={selectedProjectAddRepoDisabled}
      >
        <span
          class="flex shrink-0 items-center justify-center text-muted-foreground transition-colors group-hover:not-disabled:text-foreground"
        >
          <Plus size={12} />
        </span>
        <span
          class="top-bar-action-label"
          class:narrow-window-hidden={selectedProjectTransferLabel !== null}
        >
          Add Repo
        </span>
      </Button>
    </span>

    {#if selectedProjectTransferLabel}
      <Button
        variant="ghost"
        size="sm"
        class="top-bar-action group gap-1.5 text-foreground hover:bg-[var(--ui-selection)] hover:text-foreground"
        title={selectedProjectTransferLabel}
        aria-label={selectedProjectTransferLabel}
        onclick={() => projectActions.requestTransferProject(selectedProject)}
        disabled={selectedProjectTransferring}
      >
        <span
          class="flex size-4 shrink-0 items-center justify-center text-muted-foreground transition-colors group-hover:not-disabled:text-foreground"
        >
          {#if selectedProject.location === 'local'}
            <CloudUpload size={13} />
          {:else}
            <Laptop size={13} />
          {/if}
        </span>
        <span class="top-bar-action-label desktop-only">
          {selectedProjectTransferLabel}
        </span>
      </Button>
    {/if}

    <Button
      variant="ghost"
      size="sm"
      class={[
        'top-bar-action group h-[28px] gap-1.5 text-foreground hover:bg-[var(--ui-selection)] hover:text-destructive',
        selectedProjectSafeToDelete && 'border border-destructive text-destructive',
      ]}
      title="Remove project"
      aria-label="Remove project"
      onclick={() => projectActions.requestRemoveProject(selectedProject)}
      disabled={selectedProjectTransferring}
    >
      <span
        class={[
          'flex shrink-0 items-center transition-colors',
          selectedProjectSafeToDelete
            ? 'text-destructive'
            : 'text-muted-foreground group-hover:text-destructive',
        ]}
      >
        <Trash2 size={14} />
      </span>
      <span class="top-bar-action-label desktop-only">Remove Project</span>
    </Button>
  {/if}
{/snippet}

<!-- The projects sidebar renders alongside this view from App.svelte. -->
<div class="project-home">
  <div
    class="main-panel"
    class:no-pad={!loading && !hasContent}
    bind:this={mainPanelEl}
    onscroll={updateTopBarProjectNameVisibility}
  >
    {#if storeIncompat && storeIncompat.kind === 'needs_reset'}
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
    {:else if storeIncompat && storeIncompat.kind === 'too_new'}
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
    {:else if error}
      <div class="error-state">
        <p>{error}</p>
      </div>
    {:else if !loading && !hasContent}
      <SplashScreen
        onCreated={handleProjectCreated}
        requestOpen={showNewProjectModal && !hasContent}
        onFormOpenChange={(open) => (showNewProjectModal = open)}
      />
    {:else}
      <div class="projects-list">
        {#each visibleProjects as project (project.id)}
          {#if projectsDataStore.isProjectTransferring(project.id)}
            <ProjectTransferBanner projectId={project.id} />
          {/if}
          <ProjectSection
            {project}
            branches={branchesByProject.get(project.id) || []}
            {reposById}
            deleting={deletingProjectNames.has(project.id)}
            transferring={projectsDataStore.isProjectTransferring(project.id)}
            deletingBranches={branchDeletion.deleting}
            {worktreeErrors}
            {workspaceErrors}
            onRenameProject={handleRenameProject}
            onDeleteBranch={(branchId) => handleDeleteBranchRequest(branchId, project)}
            onRenameBranch={(branchId, branchName) =>
              handleRenameBranch(branchId, project.id, branchName)}
            onMoveBranch={(branchId, targetProjectId) =>
              handleMoveBranch(branchId, project.id, targetProjectId)}
            onProjectTitleElement={selectedProjectId ? setProjectTitleElement : undefined}
            onAddBranch={(branchId) => handleAddBranchRequest(branchId, project)}
            onNewBranchOnTop={(branchId, base) =>
              handleNewBranchOnTopRequest(branchId, base, project)}
            onRepoSelected={(selection) => addRepoToProject(project.id, selection)}
            onRetryWorktree={(branchId) => setupBranchWorktree(branchId, project.id)}
            onRetryWorkspace={(branchId) => workspaceLifecycle.retryWorkspace(project.id, branchId)}
            {tagPickerRequest}
          />
        {/each}
      </div>
    {/if}
  </div>
</div>

<!-- New project modal (only when projects exist; splash screen handles inline form otherwise) -->
<NewProjectModal
  open={showNewProjectModal && hasContent}
  initialRepo={newProjectInitialRepo}
  onCreated={handleProjectCreated}
  onClose={() => (showNewProjectModal = false)}
/>

<AddRepoModal
  open={addRepoModalOpen}
  attachedRepos={addRepoProject ? (reposByProject.get(addRepoProject.id) ?? []) : []}
  branches={addRepoProject ? (branchesByProject.get(addRepoProject.id) ?? []) : []}
  canAddBranch={addRepoProject?.location !== 'remote'}
  initialRepo={addRepoInitialRepo}
  stackOn={addRepoStackOn}
  onAdded={handleModalRepoSelected}
  onBranchAdded={handleModalBranchSelected}
  onClose={() => {
    showAddRepoModal = false;
  }}
/>

<DeleteBranchDialog deletion={branchDeletion} />

<style>
  .project-home {
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    background-color: var(--bg-chrome);
    overflow: hidden;
  }

  .top-bar-badge {
    height: 22px;
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 0 10px;
    border-radius: 999px;
    border: 1px solid var(--border-muted);
    background-color: var(--bg-primary);
    color: var(--text-primary);
    font-size: calc(var(--size-xs) - 1px);
    font-weight: 500;
    line-height: 1;
    white-space: nowrap;
  }

  .top-bar-project-name {
    display: inline-block;
    max-width: 100%;
    min-width: 0;
    overflow: hidden;
    color: var(--text-primary);
    font-size: var(--size-sm);
    font-weight: 650;
    line-height: 1.2;
    text-align: center;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .workspace-badge.starting {
    border-color: var(--ui-accent);
    color: var(--ui-accent);
  }

  .workspace-badge.running {
    border-color: var(--border-muted);
    color: var(--text-primary);
  }

  .workspace-badge.stopped,
  .workspace-badge.suspended {
    border-color: var(--border-muted);
    color: var(--text-muted);
  }

  .workspace-badge.error {
    border-color: var(--ui-danger);
    color: var(--ui-danger);
  }

  /* On phones the pill shares the bar with the history and search buttons
     and the labelled Add Repo, and its Resume is the only way to resume the
     workspace. To fit
     it, "Suspended" is hidden visually (the pause icon shows the state and
     screen readers still read it), and Add Repo, disabled until the workspace
     is running, drops its label (its aria-label still names it). */
  /* The mobile layout (MOBILE_LAYOUT_QUERY, viewport.svelte.ts). */
  @media (max-width: 768px),
    (pointer: coarse) and (max-device-width: 500px),
    (pointer: coarse) and (max-device-height: 500px) {
    .workspace-badge.suspended .status-label {
      position: absolute;
      width: 1px;
      height: 1px;
      overflow: hidden;
      clip-path: inset(50%);
      white-space: nowrap;
    }

    .add-repo-action :global(.top-bar-action:disabled .top-bar-action-label) {
      display: none;
    }

    /* Transfer is its icon in this whole layout: its label is `desktop-only`
       (TopBar.svelte), as Remove Project's is, and its aria-label and title
       name it. Measured on a 375px phone, the labelled Add Repo and Transfer
       ran 24px past the screen's edge, and 68px once Forward showed, which
       put Remove project off the bar. With Transfer an icon the labelled Add
       Repo fits, with 15px to spare while Forward shows.

       A narrow desktop window takes this layout too, with a mouse and, on a
       Mac, 70px of room for the traffic lights ahead of the history and
       search buttons (TopBar.svelte). That is more than the 15px, so there
       Add Repo is its icon as well while Transfer is shown, which fits with
       41px to spare while Forward shows. A mouse has a tooltip to name a
       button with, which a finger does not, and Add Repo keeps its
       aria-label. Without Transfer the labelled Add Repo fits (33px to
       spare) and keeps its label. Nested, so the layout's own query stays
       the one shared form. */
    @media (pointer: fine) {
      .narrow-window-hidden {
        display: none;
      }
    }
  }

  .main-panel {
    flex: 1;
    min-width: 0;
    min-height: 0;
    overflow: auto;
    /* Reserve the scrollbar gutter so the centered column never re-centers
       when the vertical scrollbar appears/disappears (avoids a ~4px jog). */
    scrollbar-gutter: stable;
    /* Without this, the page cannot be scrolled up past a branch card whose
       timeline is unmounted (over 1.5 viewports above the view). The timeline
       root is an inline-size query container (`.timeline` in
       BranchTimeline.svelte), which WebKit first lays out 0px tall. So when
       the card mounts it, scroll anchoring adds the timeline's height, less
       48px, to `scrollTop`, and the card goes out of range and unmounts again.
       Try removing this if the timeline is no longer a query container or
       inside one (`container-type` on `.timeline-interior` or `.card-content`
       still jumps), or the element it mounts in reserves its height. Cost: the
       view shifts when content above it really changes height. */
    overflow-anchor: none;
    display: flex;
    flex-direction: column;
  }

  .main-panel.no-pad {
    padding: 0;
  }

  .error-state {
    display: flex;
    align-items: center;
    justify-content: center;
    flex: 1;
    color: var(--text-muted);
  }

  .error-state {
    color: var(--ui-danger);
  }

  /* Store update state */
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

  /* Projects list */
  /* The bottom inset is the home indicator's (App.svelte's main leaves it to
     the panes' content). */
  .projects-list {
    width: 100%;
    max-width: 900px;
    margin: 0 auto;
    padding: 16px;
    padding-bottom: calc(16px + var(--safe-bottom));
    box-sizing: border-box;
    display: flex;
    flex-direction: column;
    gap: 32px;
  }

  @media (max-width: 720px) {
    .update-state {
      padding: 16px;
    }

    .update-card {
      width: 100%;
      max-width: 460px;
    }

    .update-footer {
      align-items: stretch;
      flex-direction: column;
    }

    .update-actions {
      justify-content: flex-end;
    }

    .update-actions :global(button) {
      min-height: 40px;
    }

    .projects-list {
      padding: 12px;
      padding-bottom: calc(12px + var(--safe-bottom));
      gap: 20px;
    }
  }
</style>
