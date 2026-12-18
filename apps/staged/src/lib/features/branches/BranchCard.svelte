<!--
  BranchCard.svelte - Card display for a tracked branch

  Shows branch name, base branch, and a unified timeline of commits/notes/reviews.
  Footer has two buttons: "New note" and "New commit" for creating items.
  Opens a modal for prompt entry; draft text is preserved across open/close.

  Timeline items are clickable:
  - Commits open a limited diff view (no commenting / reference files)
  - Notes open a markdown viewer
  - Each item shows session + delete actions on hover
-->
<script module lang="ts">
  /**
   * Last-measured rendered height of each branch card's timeline interior,
   * keyed by `branch.id`. Module-scoped (not per-instance) so a cached height
   * survives both the interior unmounting when scrolled off-screen AND the
   * BranchCard component being destroyed/recreated across project switches —
   * letting the placeholder preserve scroll position without re-measuring.
   */
  const interiorHeightCache = new Map<string, number>();

  /**
   * Fallback placeholder height for a card whose interior has never been
   * measured (e.g. below the fold on the first render after a switch). It is
   * corrected to the real height the first time the interior mounts.
   */
  const DEFAULT_INTERIOR_HEIGHT = 160;
</script>

<script lang="ts">
  import { untrack } from 'svelte';
  import FileDiff from '@lucide/svelte/icons/file-diff';
  import AlertCircle from '@lucide/svelte/icons/alert-circle';
  import Cloud from '@lucide/svelte/icons/cloud';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import GitPullRequest from '@lucide/svelte/icons/git-pull-request';
  import GitPullRequestClosed from '@lucide/svelte/icons/git-pull-request-closed';
  import GitPullRequestDraft from '@lucide/svelte/icons/git-pull-request-draft';
  import Sprout from '@lucide/svelte/icons/sprout';
  import Spinner from '../../shared/Spinner.svelte';
  import { isSessionActive } from '../../shared/sessionStatus';
  import { deleteSessionLinkedItem } from '../../shared/deleteSessionLinkedItem';
  import { branchRepoLabel } from '../../shared/headRepo';
  import { LatestWins } from '../../shared/latestWins';
  import { subscribeDragDrop } from './dragDrop';
  import { rebaseInFlight } from './rebaseInFlight';
  import type {
    Branch,
    BranchGitState,
    BranchTimeline as BranchTimelineData,
    HashtagItem,
    NoteTimelineItem,
    ProjectRepo,
    WorkspaceStatus,
  } from '../../types';
  import { WRITTEN_NOTE_SUBTYPE } from '../../types';
  import * as commands from '../../api/commands';
  import BranchTimeline from '../timeline/BranchTimeline.svelte';
  import ImageViewerModal from '../timeline/ImageViewerModal.svelte';
  import { resumeSessionFromRow } from '../timeline/resumeSessionFromRow';
  import { countUserComments, shouldWarnBeforeDeletingReview } from '../timeline/reviewState';
  import SessionModal from '../sessions/SessionModal.svelte';
  import NewSessionModal from '../sessions/NewSessionModal.svelte';
  import NoteModal from '../notes/NoteModal.svelte';
  import WriteNoteModal from '../notes/WriteNoteModal.svelte';
  import { splitNoteMarkdown } from '../notes/noteMarkdown';
  import { forgetDeletedNote, setNoteReadState, writeNoteRead } from '../notes/noteReadActions';
  import { attachBasename, formatAttachErrors } from '../sessions/attachErrors';
  import { fileToBase64 } from '../sessions/attachmentData';
  import * as AlertDialog from '$lib/components/ui/alert-dialog';
  import ConfirmDeleteDialog, {
    type ConfirmDeleteRequest,
  } from '../../shared/ConfirmDeleteDialog.svelte';
  import { Button } from '$lib/components/ui/button';
  import {
    classifyPolledSession,
    createPollFailureTracker,
    createQueuedSessionCanceller,
    divergedPushTargetRef,
    fileNameFromPath,
    formatBaseBranch,
    stackBaseCapsule,
    countGitActionsInFlight,
    isImageAttachmentFile,
    isMaybeTextFile,
    pushTargetRef,
    renamePushTargetRef,
  } from './branchCardHelpers';
  import BranchCardHeaderInfo from './BranchCardHeaderInfo.svelte';
  import StackStaleBanner from './StackStaleBanner.svelte';
  import {
    restackAction,
    stackChips,
    unshownSquashBlock,
    type StackChip,
    type StackParent,
  } from './stackFlags';
  import ChangeBaseDialog from './ChangeBaseDialog.svelte';
  import RestackChildrenDialog from './RestackChildrenDialog.svelte';
  import PushParentFirstDialog from './PushParentFirstDialog.svelte';
  import { NewBranchOnTop } from './newBranchOnTop.svelte';
  import { newBranchOnTopBlocker } from '../projects/addRepoBlocker';
  import { retargetBeforePrReason, retargetedPrNumber, type ChangeBaseMode } from './changeBase';
  import BranchCardActionsBar from './BranchCardActionsBar.svelte';
  import BranchCardPrButton from './BranchCardPrButton.svelte';
  import BranchImagePicker from './BranchImagePicker.svelte';
  import {
    pruneLandedImages,
    storeTimelineImages,
    type PendingAdd,
    type TimelineImageUpload,
  } from './timelineImages';
  import BranchCardSessionManager from './BranchCardSessionManager.svelte';
  import {
    addPendingSession,
    getPendingSessionItems,
    prunePendingSessionItems,
    queuedSessionMeta,
  } from './branchSessionLaunch.svelte';
  import RemoteWorkspaceStatusBadge from './RemoteWorkspaceStatusBadge.svelte';
  import RemoteWorkspaceStatusView from './RemoteWorkspaceStatusView.svelte';
  import { branchTimelineReadyKey } from './branchTimelineReady';
  import { shouldRefreshGitStateOnActivation } from './gitStateRefreshGate';
  import { toast } from 'svelte-sonner';
  import { aggregateProjectPrStatus } from '../../shared/utils';
  import { timelineToHashtagItems, projectNotesToHashtagItems } from '../sessions/hashtagItems';
  import { reuseHashtagItems } from '../sessions/hashtagItemsIdentity';
  import { getPreferredAgent } from '../settings/preferences.svelte';
  import { agentState, REMOTE_AGENTS } from '../agents/agent.svelte';
  import { pullStateStore } from '../../stores/pullState.svelte';
  import { pushStateStore } from '../../stores/pushState.svelte';
  import { projectsDataStore } from '../../stores/projectsData.svelte';
  import { projectStateStore } from '../../stores/projectState.svelte';
  import { disconnectedSessionsStore } from '../../stores/disconnectedSessions.svelte';
  import {
    onBranchGitStateUpdated,
    onBranchSetupProgress,
    onSessionStatusChanged,
  } from '../../services/branchEventService';
  import {
    navigation,
    onLayerActivated,
    onViewHidden,
    openDiffRoute,
  } from '../layout/navigation.svelte';
  import type { WorktreeChangesPreview } from '../../commands';
  import type { NoteClickInfo } from '../sessions/noteFreshness';
  import {
    disabledReferenceNav,
    pushReferenceEntry,
    resolveHashtagReference,
    type HashtagClickInfo,
    type ReferenceDiffContext,
    type ReferenceHistoryEntry,
  } from '../references/referenceHistory.svelte';

  interface Props {
    branch: Branch;
    repoLabel?: ProjectRepo | null;
    projectName?: string;
    deleting?: boolean;
    worktreeError?: string;
    workspaceError?: string;
    onDelete?: () => void;
    onRename?: (branchName: string) => void | Promise<void>;
    onMove?: (targetProjectId: string) => void | Promise<void>;
    /** The project has another branch of this card's repository, so the
     *  header leads with the branch name instead of the repo label. */
    hasSiblingBranches?: boolean;
    /** The project branch this one is stacked on, when the project's list
     *  has it. The base capsule then names it with its pull request, and
     *  once it is merged its own base is where "Retarget and restack" moves
     *  this branch. */
    stackParent?: StackParent | null;
    /** Bring the card of that branch into view. */
    onShowStackParent?: () => void;
    /** How many project branches are stacked on this one, at any depth.
     *  With any, the menu offers "Restack Children…", and "Rebase and force
     *  push" offers it once the rebase is queued. */
    stackedBranchCount?: number;
    /** Add another branch of this card's repository to the project. Left
     *  out where the project can't take one. */
    onAddBranch?: () => void;
    /** Open the add-branch form for a new branch stacked on this one, with
     *  `base` (this branch's name on origin) as its base. Left out where
     *  the project can't take another branch. */
    onNewBranchOnTop?: (base: string) => void;
    onRetryWorktree?: () => void;
    onRetryWorkspace?: () => void;
  }

  let {
    branch,
    repoLabel: projectRepo = null,
    projectName,
    deleting = false,
    worktreeError,
    workspaceError,
    onDelete,
    onRename,
    onMove,
    hasSiblingBranches = false,
    stackParent = null,
    onShowStackParent,
    stackedBranchCount = 0,
    onAddBranch,
    onNewBranchOnTop,
    onRetryWorktree,
    onRetryWorkspace,
  }: Props = $props();

  // The repo as this branch's surfaces label it: the fork is the branch's
  // own. Rebuilt only when the repo row or the fork changes, not on every
  // refresh of the branch, since panes hold the label by reference.
  const headRepo = $derived(branch.headRepo);
  const repoLabel = $derived(branchRepoLabel(projectRepo, { headRepo }));
  // What the base capsule says when the branch is stacked on another one.
  const stackBase = $derived(stackBaseCapsule(branch, stackParent));

  // Determine if this is a local or remote branch
  const isLocal = $derived(branch.branchType === 'local');
  const isRemote = $derived(branch.branchType === 'remote');
  const remoteWorkspaceStatus = $derived(branch.workspaceStatus);
  const prStatus = $derived(aggregateProjectPrStatus([branch]));

  function cloudStatusClass(status: WorkspaceStatus | null): string {
    switch (status) {
      case 'running':
        return 'cloud-running';
      case 'starting':
        return 'cloud-starting';
      case 'error':
        return 'cloud-error';
      case 'stopped':
      case 'suspended':
      default:
        return 'cloud-inactive';
    }
  }

  function notifyError(title: string, e: unknown): void {
    toast.error(title, {
      description: e instanceof Error ? e.message : String(e),
      duration: Infinity,
    });
  }

  // =========================================================================
  // Timeline state
  // =========================================================================

  let timeline = $state<BranchTimelineData | null>(null);
  let loading = $state(true);
  /** True while a background git-state refresh (fetch + ref comparison) is in flight. */
  let refreshingGitState = $state(false);
  let error = $state<string | null>(null);
  let pullingOrigin = $state(false);
  let resettingToOrigin = $state(false);
  let discardingWorktreeChanges = $state(false);
  let showResetToOriginDialog = $state(false);
  let loadedTimelineKey = $state<string | null>(null);
  type OpenNoteState = {
    noteId?: string;
    title: string;
    content: string;
    sessionId?: string;
    noteUpdatedAt?: number;
    chatOpen?: boolean;
    nextSteps?: { commitStep: string | null; noteStep: string | null } | null;
  };
  // Hashtag items for rendering #type:id badges in timeline titles.
  // Timeline-derived items are computed reactively so badges update when timeline refreshes.
  // Project notes are loaded async separately (they don't change during note generation).
  let timelineHashtagItems = $derived(
    timeline
      ? timelineToHashtagItems(
          timeline,
          branch.branchName,
          repoLabel?.headRepo ?? repoLabel?.githubRepo,
          repoLabel?.subpath,
          { branchId: branch.id, projectId: branch.projectId }
        )
      : []
  );
  let projectNoteHashtagItems = $state<HashtagItem[]>([]);
  // The two project-note fetches below run concurrently in the backend, so an
  // older list can land after a newer one; only the latest sent is applied.
  const projectNoteFetchOrder = new LatestWins();
  $effect(() => {
    const projectId = branch.projectId;
    if (!projectId) {
      projectNoteHashtagItems = [];
      return;
    }
    let stale = false;
    const ticket = projectNoteFetchOrder.issue();
    commands.listProjectNotes(projectId).then((notes) => {
      if (stale || !projectNoteFetchOrder.admit(projectId, ticket)) return;
      projectNoteHashtagItems = projectNotesToHashtagItems(notes);
    });
    return () => {
      stale = true;
    };
  });
  // Project notes first, matching buildBranchHashtagItems: its comparator
  // orders by section before anything else and each sub-list is already
  // sorted by it, so this concatenation is the same order the session pane
  // would compute for itself.
  //
  // SessionChatPane keys its markdown cache on this array's identity, and
  // `timeline` is reassigned far more often than its items change (every
  // git-state merge, the cached→fresh reload), so hand out the previous
  // array whenever the items are the same.
  let lastHashtagItems: HashtagItem[] = [];
  let hashtagItems = $derived.by(() => {
    lastHashtagItems = reuseHashtagItems(lastHashtagItems, [
      ...projectNoteHashtagItems,
      ...timelineHashtagItems,
    ]);
    return lastHashtagItems;
  });
  let referenceDiffContext = $derived<ReferenceDiffContext>({
    branchId: branch.id,
    projectId: branch.projectId,
    commits: timeline?.commits,
    baseBranchLabel: formatBaseBranch(branch.baseBranch),
    branchLabel: branch.branchName,
    projectName,
    githubRepo: repoLabel?.headRepo ?? repoLabel?.githubRepo,
    subpath: repoLabel?.subpath,
  });
  /** True when the branch is still provisioning (local worktree or remote workspace). */
  let isProvisioning = $derived(
    (isLocal && !branch.worktreePath && !worktreeError) ||
      (isRemote && remoteWorkspaceStatus === 'starting')
  );

  /** True during provisioning OR the gap between worktree-ready and timeline-loaded. */
  let isSettingUp = $derived(
    isProvisioning || (isLocal && !!branch.worktreePath && !timeline && !error)
  );

  /** Empty timeline used during provisioning so the action buttons render. */
  const emptyTimeline: BranchTimelineData = {
    commits: [],
    notes: [],
    reviews: [],
    images: [],
    gitState: null,
  };

  // =========================================================================
  // Worktree setup progress (event-driven phases)
  // =========================================================================

  let setupPhase: string | undefined = $state(undefined);
  let setupDetail: string | null = $state(null);

  $effect(() => {
    const unlisten = onBranchSetupProgress(branch.id, (payload) => {
      setupPhase = payload.phase;
      setupDetail = payload.detail;
    });

    return () => unlisten();
  });

  // Reset setup state when provisioning completes
  $effect(() => {
    if (branch.worktreePath || (isRemote && remoteWorkspaceStatus === 'running')) {
      setupPhase = undefined;
      setupDetail = null;
    }
  });

  /** Label for the provisioning timeline row, if applicable. */
  let provisioningLabel = $derived.by(() => {
    if (!isSettingUp) return undefined;
    if (isProvisioning) {
      if (isLocal) {
        if (setupPhase) {
          const labels: Record<string, string> = {
            cloning: 'Cloning repository…',
            fetching: 'Fetching latest changes…',
            creating_worktree: 'Creating worktree…',
            running_setup_actions: 'Running setup actions…',
          };
          return labels[setupPhase] ?? 'Setting up…';
        }
        return 'Setting up…';
      }
      return 'Starting workspace…';
    }
    return 'Looking for changes…';
  });

  /** Map blox orchestrator CommandType enum names to display labels. */
  const remoteCommandLabels: Record<string, string> = {
    checkout: 'Git checkout',
    execute_process: 'Executing process',
    project_bootstrap: 'Project bootstrap',
    provision_workspace: 'Provision workspace',
    restore_snapshot: 'Restore snapshot',
    execute_bootstrap: 'Bootstrap',
  };

  /** Detail text for the provisioning row (e.g. git progress percentages or step info). */
  let provisioningDetail = $derived.by(() => {
    if (!isProvisioning) return null;
    if (isLocal) return setupDetail;
    // Remote workspace starting
    if (setupDetail && setupPhase) {
      const label = remoteCommandLabels[setupPhase] ?? setupPhase;
      return `${setupDetail} · ${label}`;
    }
    return setupDetail;
  });

  /** True when the branch has at least one finalized commit (code changes vs base). */
  let hasCodeChanges = $derived(timeline?.commits.some((c) => c.sha) ?? false);

  /** True when the branch has at least one queued or running session. */
  function hasActiveSessions(tl: NonNullable<typeof timeline>): boolean {
    return countActiveSessions(tl) > 0;
  }
  /** The timeline's sessions in flight: queued, running or disconnected. */
  function countActiveSessions(tl: NonNullable<typeof timeline>): number {
    return (
      tl.commits.filter((c) => isSessionActive(c.sessionStatus)).length +
      tl.notes.filter((n) => isSessionActive(n.sessionStatus)).length +
      tl.reviews.filter((r) => isSessionActive(r.sessionStatus)).length
    );
  }
  let commandPipelinePending = $state(false);

  // Push and pull state is sourced from the global stores so it survives the
  // BranchCard remount that happens when the user switches projects and back.
  // Both are read up here, above the handlers that use them, because a push or
  // pull is branch work `hasActiveSessions` cannot see: neither creates a
  // timeline artifact.
  let storePushState = $derived(pushStateStore.getPushState(branch.id));
  let storePullState = $derived(pullStateStore.getPullState(branch.id));
  /** Git actions of our own running or waiting on the branch queue. */
  let gitPipelinesInFlight = $derived(
    countGitActionsInFlight({
      push: storePushState,
      pull: storePullState,
      immediatePull: pullingOrigin,
    })
  );
  let gitPipelineInFlight = $derived(gitPipelinesInFlight > 0);
  /**
   * True when the branch has work in flight that a new action queues behind.
   *
   * Folding the git actions in matters for the gates that read this: without them
   * the frontend reads a mid-push branch as idle and keeps disabling actions the
   * backend would happily queue. The opposite skew — a timeline that still shows a
   * session which has just finished — is unavoidable from here; it costs an
   * immediate pull that fails with "Cannot pull with uncommitted changes" instead
   * of a disabled button.
   */
  let branchSessionsInFlight = $derived(
    (timeline ? countActiveSessions(timeline) : 0) + gitPipelinesInFlight
  );
  let branchSessionBusy = $derived(branchSessionsInFlight > 0);
  /**
   * The project's own sessions in flight: project-note sessions running or
   * disconnected. Sessions on the project's other branches are deliberately
   * not counted — the backend's idle check for a deferred push only looks at
   * this branch and the project's own sessions, so counting a sibling branch
   * here would offer a wait the backend would not perform. Both stores count
   * "has a project id, no branch id", which the backend only ever stamps on
   * a project-note session (see `getRunningProjectSessionIds`), so the set
   * matches the backend's `project_session_ids_in_flight` apart from queued
   * project sessions, which this client cannot see and which only err toward
   * not offering the wait. A session can sit in both stores briefly around a
   * reconnect, hence the Set.
   */
  let projectSessionsInFlight = $derived(
    new Set([
      ...projectStateStore.getRunningProjectSessionIds(branch.projectId),
      ...disconnectedSessionsStore.projectSessionsForProject(branch.projectId),
    ]).size
  );
  /**
   * What a deferred push ("Push after current work") waits for, as this
   * client can see it: this branch's sessions and git actions, and the
   * project's own sessions. The counts feed the timeline's footer row.
   */
  let deferredPushWaitingOn = $derived({
    branchSessions: branchSessionsInFlight,
    projectSessions: projectSessionsInFlight,
  });
  let workInFlight = $derived(branchSessionsInFlight > 0 || projectSessionsInFlight > 0);

  /** Timeline label the backend gives a queued rebase/squash pipeline session. */
  const branchCommandLabels = { rebase: 'Rebase branch', squash: 'Squash commits' } as const;

  async function startBranchCommandPipeline(
    kind: 'rebase' | 'squash',
    rebaseTarget?: 'base' | 'origin',
    options: { thenForcePush?: boolean } = {}
  ) {
    // Deliberately not gated on `branchSessionBusy`: the backend decides
    // between running now and queueing behind in-flight branch work, and it
    // dedupes repeat clicks of the same action.
    if (commandPipelinePending) return;
    commandPipelinePending = true;
    const agents = isRemote ? REMOTE_AGENTS : agentState.providers;
    const provider = getPreferredAgent(agents) ?? undefined;
    const pendingKey = `pipeline-${kind}-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    try {
      const result =
        kind === 'rebase'
          ? await commands.rebaseBranch(branch.id, provider, rebaseTarget, options.thenForcePush)
          : await commands.squashCommits(branch.id, provider);
      // "Rebase and force push": the backend queued the push behind the rebase
      // and only starts it if the rebase finishes, so the push chip just shows
      // it waiting like any other queued push — unless the chip is already
      // following a push, which keeps it.
      if (result.followUpSessionId) {
        pushStateStore.trackPushIfIdle(branch.id, result.followUpSessionId, 'queued', true);
      }
      // Add a pending session item so the session stub appears instantly
      // instead of waiting for the full timeline refresh. Queued pipelines get
      // the same label the persisted row will show, so the stub doesn't flash a
      // progress title for work that hasn't started.
      const queued = result.sessionStatus === 'queued';
      addPendingSession(branch.id, {
        key: pendingKey,
        type: queued ? 'queued-commit' : 'pending-commit',
        title: queued ? branchCommandLabels[kind] : kind === 'rebase' ? 'Rebasing…' : 'Squashing…',
        secondaryMeta: queued ? queuedSessionMeta(timeline) : undefined,
        sessionId: result.sessionId,
      });
      // The force push rewrites what the branches stacked on this one
      // carry. Offer their restack; nothing is queued for them unless the
      // dialog is confirmed.
      if (result.followUpSessionId && stackedBranchCount > 0) {
        openRestackChildren(true);
      }
      await loadTimeline();
    } catch (e) {
      notifyError(kind === 'rebase' ? 'Rebase failed' : 'Squash failed', e);
    } finally {
      commandPipelinePending = false;
    }
  }

  // Compute suggested prefill prompts from the latest visible timeline entry.
  // Only used when the user hasn't typed a draft yet.
  let suggestedPrefill = $derived.by(() => {
    const empty = { commit: '', note: '', commitRef: '', noteRef: '' };
    if (!timeline) return empty;

    // Don't prefill when there are active (queued or running) sessions — the user
    // should wait for those to complete before starting new work.
    if (hasActiveSessions(timeline)) return empty;

    // Find the latest completed item across commits, notes, and reviews
    type Candidate =
      | { kind: 'review'; id: string; commentCount: number; timestamp: number }
      | {
          kind: 'note';
          id: string;
          title: string;
          timestamp: number;
          suggestedNextCommitStep: string | null;
          suggestedNextNoteStep: string | null;
        };

    const candidates: Candidate[] = [];

    for (const review of timeline.reviews) {
      const ts = Math.floor((review.completedAt ?? review.createdAt) / 1000);
      candidates.push({
        kind: 'review',
        id: review.id,
        commentCount: review.commentCount,
        timestamp: ts,
      });
    }

    for (const note of timeline.notes) {
      const ts = Math.floor((note.completedAt ?? note.createdAt) / 1000);
      candidates.push({
        kind: 'note',
        id: note.id,
        title: note.title,
        timestamp: ts,
        suggestedNextCommitStep: note.suggestedNextCommitStep,
        suggestedNextNoteStep: note.suggestedNextNoteStep,
      });
    }

    // We also need commits so we can tell if the latest item overall is a commit
    // (in which case we return blank).
    type AnyCandidate = Candidate | { kind: 'commit'; timestamp: number };
    const all: AnyCandidate[] = [...candidates];
    for (const commit of timeline.commits) {
      if (!commit.sha) continue; // skip pending
      all.push({ kind: 'commit', timestamp: commit.sortTimestamp });
    }

    if (all.length === 0) return empty;

    all.sort((a, b) => b.timestamp - a.timestamp);
    const latest = all[0];

    // If latest item is a note with suggested next steps, use them
    if (
      latest.kind === 'note' &&
      (latest.suggestedNextCommitStep || latest.suggestedNextNoteStep)
    ) {
      const ref = `Re: #note:${latest.id}`;
      return {
        commit: latest.suggestedNextCommitStep ?? '',
        note: latest.suggestedNextNoteStep ?? '',
        commitRef: latest.suggestedNextCommitStep ? ref : '',
        noteRef: latest.suggestedNextNoteStep ? ref : '',
      };
    }

    // Fallback to existing heuristics for reviews and notes without suggestions
    if (latest.kind === 'review' && latest.commentCount > 0) {
      return {
        commit: 'Resolve code review comments',
        note: '',
        commitRef: `Re: #review:${latest.id}`,
        noteRef: '',
      };
    }
    if (latest.kind === 'note' && latest.title.toLowerCase().includes('plan')) {
      return {
        commit: 'Implement plan',
        note: '',
        commitRef: `Re: #note:${latest.id}`,
        noteRef: '',
      };
    }
    if (latest.kind === 'note' && latest.title.toLowerCase().endsWith(' log')) {
      return {
        commit: 'Look for any issues.',
        note: '',
        commitRef: `Re: #note:${latest.id}`,
        noteRef: '',
      };
    }

    return empty;
  });

  // Compute next-step suggestions for a note. Called once when the note modal
  // is opened so the result is static and doesn't cause DOM churn from polling.
  function computeNoteNextSteps(
    noteId: string
  ): { commitStep: string | null; noteStep: string | null } | null {
    if (!timeline) return null;
    const note = timeline.notes.find((n) => n.id === noteId);
    if (!note) return null;
    if (!note.suggestedNextCommitStep && !note.suggestedNextNoteStep) return null;

    return {
      commitStep: note.suggestedNextCommitStep,
      noteStep: note.suggestedNextNoteStep,
    };
  }

  // Commit diff modal (opened by clicking a commit in the timeline)

  // Note modal (opened by clicking a note in the timeline)
  let openNote = $state<OpenNoteState | null>(null);
  // Live, not part of the snapshot `openNote` was opened with: the session can
  // end, or be resumed, while the dialog is open, and its "Move" has to
  // follow. A note opened before the timeline listed its row is still a
  // pending item.
  let openNoteSessionStatus = $derived.by(() => {
    const sid = openNote?.sessionId;
    if (!sid) return null;
    const note = noteForSession(sid);
    if (note) return note.sessionStatus;
    const pending = getPendingSessionItems(branch.id).find((item) => item.sessionId === sid);
    if (!pending) return null;
    return pending.type.startsWith('queued-') ? 'queued' : 'running';
  });

  // Write-note editor. `null` while closed; `{ note: null }` for a new note,
  // `{ note }` when editing an existing user-written one.
  let openWriteNote = $state<{
    note: { id: string; title: string; content: string } | null;
  } | null>(null);

  // Image viewer modal (opened by clicking an image in the timeline)
  let viewImageId = $state<string | null>(null);
  let viewImageFilename = $state<string>('');

  // Off screen (home shown over this project, or parked under settings / the
  // diff view), the card's dialogs would stay open on top. The composer hands
  // its draft back on the way out; closing the session and note dialogs
  // releases their pooled chat panes.
  onViewHidden(() => {
    openNote = null;
    openWriteNote = null;
    viewImageId = null;
    sessionMgr.showNewSession = false;
    if (sessionMgr.openSessionId) void handleSessionModalClose();
    showForcePushDialog = false;
    showResetToOriginDialog = false;
    changeBaseOpen = false;
    restackChildrenOpen = false;
    newBranchOnTop.cancel();
    confirmDelete = null;
  });

  let deletingImageIds = $state<Set<string>>(new Set());
  let deletingCommitKeys = $state<Set<string>>(new Set());
  let timelineDeletingItems = $derived([
    ...[...deletingImageIds].map((id) => ({ type: 'image' as const, id })),
    ...[...deletingCommitKeys].map((id) => ({ type: 'commit' as const, id })),
  ]);

  /** Session IDs that were just pruned from pendingItems because the real timeline item arrived. */
  let prunedSessionIds = $state<Set<string>>(new Set());

  /**
   * "adding..." rows for dropped text files and dropped or picked images.
   * Declared before the cache hydration below, which prunes it.
   */
  let pendingAdds = $state<PendingAdd[]>([]);

  /** Drops the placeholders whose real rows are in `next`, in the same update. */
  function prunePlaceholders(next: BranchTimelineData) {
    prunedSessionIds = prunePendingSessionItems(branch.id, next);
    pendingAdds = pruneLandedImages(pendingAdds, next);
  }

  // Confirm delete dialog
  let confirmDelete = $state<ConfirmDeleteRequest | null>(null);

  // =========================================================================
  // Session manager (reactive .svelte.ts module)
  // =========================================================================

  const sessionMgr = new BranchCardSessionManager({
    getBranch: () => branch,
    getIsRemote: () => isRemote,
    loadTimeline: (opts) => loadTimeline(opts),
    getTimeline: () => timeline,
  });

  let requestedTimelineKey: string | null = null;
  let timelineLoadVersion = 0;
  /** The newest `loadTimeline()` run, which `timelineLoadsSettled` follows. */
  let latestTimelineLoad: Promise<void> = Promise.resolve();
  let revalidationVersion = 0;
  let gitRefreshVersion = 0;
  // When this card last started a git-state refresh or merged a
  // `git-state-updated` event; gates the layer-activation refresh below.
  let lastGitStateRefreshAt: number | null = null;

  /**
   * Kick off a background git-state refresh (TTL-gated fetch). Fresh state
   * arrives via the `git-state-updated` event listener below.
   *
   * Clear the flag on settle, not just on the event: branches with no workdir
   * (or a deleted worktree) resolve Ok without emitting. Version-gated so an
   * older refresh settling can't end the spinner while a newer one — e.g. a
   * `loadTimeline` re-run overlapping the mount-time hydration refresh — is
   * still in flight.
   */
  function startGitStateRefresh() {
    const version = ++gitRefreshVersion;
    lastGitStateRefreshAt = Date.now();
    refreshingGitState = true;
    commands
      .refreshBranchGitState(branch.id)
      .catch(() => {})
      .finally(() => {
        if (version === gitRefreshVersion) {
          refreshingGitState = false;
        }
      });
  }

  function isCurrentTimelineLoad(loadVersion: number, timelineKey: string): boolean {
    return loadVersion === timelineLoadVersion && branchTimelineReadyKey(branch) === timelineKey;
  }

  /**
   * Apply a cached timeline immediately and, if a `fresh` promise is provided,
   * set up revalidation handlers guarded by `revalidationVersion` so stale
   * responses are discarded.
   *
   * Shared by the synchronous-hydration block (below) and the `isInitialLoad`
   * path inside `loadTimeline()`.
   */
  function applyCachedTimeline(
    cached: BranchTimelineData,
    fresh: Promise<BranchTimelineData> | null,
    timelineKey: string
  ) {
    timeline = cached;
    loadedTimelineKey = timelineKey;
    loading = false;
    prunePlaceholders(cached);
    if (fresh) applyRevalidation(fresh, timelineKey);

    startGitStateRefresh();
  }

  /**
   * Show `fresh` when it lands, unless a newer load or revalidation has started
   * since (`revalidationVersion`) or the branch's timeline key has moved on.
   */
  function applyRevalidation(fresh: Promise<BranchTimelineData>, timelineKey: string) {
    const version = ++revalidationVersion;
    fresh
      .then((next) => {
        if (version !== revalidationVersion || branchTimelineReadyKey(branch) !== timelineKey) {
          return;
        }
        error = null;
        timeline = next;
        loadedTimelineKey = timelineKey;
        prunePlaceholders(next);
      })
      .catch((e) => {
        if (version !== revalidationVersion || branchTimelineReadyKey(branch) !== timelineKey) {
          return;
        }
        error = e instanceof Error ? e.message : String(e);
      });
  }

  // Back on screen after home covered this project. The remount this stands
  // in for refetched the timeline and git state on every visit; here the
  // timeline is only refetched when its cache entry is past TIMELINE_FRESH_MS
  // (the same rule as the mount-time hydration above), and the git-state
  // refresh is gated on the backend's fetch TTL client-side too: within it
  // the command would skip its fetch anyway, and issuing it per card on
  // every return made a project with 30–40 branches pay as many synchronous
  // Tauri commands. Past the TTL a commit made in the worktree while on home
  // shows up on return. Only when the shown timeline is current: a load in
  // flight for a new key owns the next render.
  onLayerActivated(() => {
    const key = branchTimelineReadyKey(branch);
    if (!key || loadedTimelineKey !== key) return;
    const { fresh } = commands.getBranchTimelineWithRevalidation(branch.id);
    if (fresh) applyRevalidation(fresh, key);
    if (shouldRefreshGitStateOnActivation(lastGitStateRefreshAt, Date.now())) {
      startGitStateRefresh();
    }
  });

  // Synchronously hydrate timeline from cache so isSettingUp is never true
  // on remount (e.g. project switch). This prevents the loading flash and
  // the slide-in animation for already-cached rows.
  {
    // svelte-ignore state_referenced_locally
    const initBranch = branch;
    untrack(() => {
      const key = branchTimelineReadyKey(initBranch);
      if (key) {
        const { cached, fresh } = commands.getBranchTimelineWithRevalidation(initBranch.id);
        if (cached) {
          applyCachedTimeline(cached, fresh, key);
        }
      }
    });
  }

  /** Number of finalized commits on this branch. */
  let commitCount = $derived(timeline?.commits.filter((c) => c.sha).length ?? 0);

  function gitIdentityWarning(state: BranchGitState | null | undefined): string | null {
    if (!state) return null;
    if (state.fetch.status === 'failed') return null; // branch info unreliable when fetch failed
    if (state.detachedHead) return 'Detached HEAD';
    if (!state.expectedBranchMatches) {
      return state.currentBranch ? `Checked out ${state.currentBranch}` : 'Wrong branch';
    }
    return null;
  }

  // What is out of step between this branch and the branch it is stacked
  // on. The flags from git arrive with the timeline.
  const stackStateChips = $derived(
    stackChips(branch, stackParent, timeline?.gitState?.stack, formatBaseBranch(branch.baseBranch))
  );

  // Set while git says the branch carries commits of its parent: Rebase is
  // then a restack and Squash waits for it. The pipelines look again in the
  // checkout, so this only decides what the controls say.
  const restack = $derived(
    restackAction(timeline?.gitState?.stack, formatBaseBranch(branch.baseBranch))
  );

  // Set while the branch has a merged pull request's commits and git could
  // not show whether its base has their changes. Rebase stays a rebase, and
  // Squash waits for it. The squash's own guard refuses in the checkout too.
  const squashHeldReason = $derived(
    unshownSquashBlock(timeline?.gitState?.stack, formatBaseBranch(branch.baseBranch))
  );

  // "Change base": from the card's menu on any base, or from the "parent
  // merged" chip on the parent's own base, which also restacks. "Create PR"
  // on a branch with that chip opens it the same way, and says why.
  let changeBaseOpen = $state(false);
  let changeBaseMode = $state<ChangeBaseMode>('change');
  let changeBaseInitial = $state<string | null>(null);
  let changeBaseReason = $state<string | null>(null);

  function openChangeBase(
    mode: ChangeBaseMode,
    initialBase: string | null = null,
    reason: string | null = null
  ) {
    changeBaseMode = mode;
    changeBaseInitial = initialBase;
    changeBaseReason = reason;
    changeBaseOpen = true;
  }

  // "Restack children": offered from the menu, and after "Rebase and force
  // push" on this branch. The dialog reads the plan and queues nothing
  // until it is confirmed.
  let restackChildrenOpen = $state(false);
  let restackChildrenAfterRewrite = $state(false);

  function openRestackChildren(afterRewrite = false) {
    restackChildrenAfterRewrite = afterRewrite;
    restackChildrenOpen = true;
  }

  async function queueRestackOfChildren() {
    const agents = isRemote ? REMOTE_AGENTS : agentState.providers;
    const provider = getPreferredAgent(agents) ?? undefined;
    const response = await commands.restackChildren(branch.id, provider);
    // The rows are on other branches' queues, and queueing a session
    // publishes nothing. Their cards read their timelines again, and their
    // push chips follow the queued force push.
    for (const step of response.queued) {
      pushStateStore.trackPushIfIdle(step.branchId, step.pushSessionId, 'queued', true);
      commands.invalidateBranchTimeline(step.branchId);
    }
    return response;
  }

  function handleStackChipAction(chip: StackChip) {
    if (chip.action) openChangeBase('retarget-and-restack', chip.action.base);
  }

  // The retarget a merged parent's chip offers, when it offers one. A pull
  // request is not created onto a merged parent: the PR button opens this
  // instead.
  const parentMergedRetarget = $derived(
    stackStateChips.find((chip) => chip.kind === 'parent-merged' && chip.action) ?? null
  );

  function retargetBeforePr(chip: StackChip) {
    if (!chip.action) return;
    openChangeBase('retarget-and-restack', chip.action.base, retargetBeforePrReason(chip.title));
  }

  let branchIdentityWarning = $derived(gitIdentityWarning(timeline?.gitState));
  let gitUnsafeActionsDisabled = $derived(!!branchIdentityWarning);
  /**
   * Gate for the queueable git actions (Rebase/Squash, push, force-push).
   * In-flight sessions are not a reason to disable: they all queue on the branch
   * session queue and drain when the branch frees up. Only identity problems
   * (detached HEAD, wrong branch) make them unsafe.
   */
  let branchCommandDisabledReason = $derived(
    branchIdentityWarning ?? (commandPipelinePending ? 'Command in progress' : null)
  );
  /**
   * A rebase is already queued or running, so the header Rebase button hides
   * and the menu's Rebase item disables — see `rebaseInFlight`.
   * `commandPipelinePending` covers the window between the click and the
   * timeline reload that surfaces the pipeline's pending row.
   */
  let rebaseAlreadyInFlight = $derived(rebaseInFlight(timeline?.commits));
  /** Why a base change cannot be followed by a restack right now. */
  let restackUnavailableReason = $derived(
    branchCommandDisabledReason ??
      (rebaseAlreadyInFlight ? 'A rebase is already queued or running' : null)
  );
  /**
   * Gate for reset to origin, which still executes immediately: it is validated
   * against a point-in-time preview of what would be discarded, so a busy branch
   * has to keep blocking it.
   */
  let immediateGitActionDisabledReason = $derived(
    branchCommandDisabledReason ?? (branchSessionBusy ? 'Session in progress' : null)
  );

  // =========================================================================
  // PR button ref
  // =========================================================================
  let prButton = $state<ReturnType<typeof BranchCardPrButton> | undefined>();

  // =========================================================================
  // Event listeners
  // =========================================================================

  $effect(() => {
    const branchId = branch.id;

    const unlistenStatus = onSessionStatusChanged((payload) => {
      const { sessionId: eventSessionId, status, branchId: eventBranchId } = payload;
      if (
        status === 'completed' ||
        status === 'paused' ||
        status === 'error' ||
        status === 'cancelled'
      ) {
        // Push/force-push session tracking lives in pushStateStore and is
        // cleared centrally by sessionStatusListener.handlePushCompletion.

        // Only handle completions for sessions that belong to our branch.
        // The timeline reload itself is central now: sessionStatusListener
        // invalidates the branch on the same event, and the resulting
        // timeline-invalidated dispatch force-reloads this card below.
        if (eventBranchId && eventBranchId !== branchId) return;

        // Handle PR session completion
        if (prButton && eventSessionId === prButton.getPrSessionId()) {
          prButton.handlePrSessionComplete(status);
        }
        // Handle push session completion
        if (prButton && eventSessionId === prButton.getPushSessionId()) {
          prButton.handlePushSessionComplete(status);
        }
      } else if (status === 'running' && eventBranchId === branchId) {
        // Refresh the timeline so the pending note/commit stub appears immediately.
        // Skip if a session start is in-flight (pending item has no sessionId yet),
        // because startOrQueueSession will call loadTimeline after
        // it gets the sessionId — otherwise pruning can't match the pending item
        // and both the pending and real items briefly render simultaneously.
        if (!sessionMgr.isSessionStartPending) {
          loadTimeline();
        }
      }
    });

    return () => {
      unlistenStatus();
    };
  });

  // Listen for git-state-updated events emitted by refresh_branch_git_state.
  // Merges the fresh git state into the existing timeline without a full reload.
  $effect(() => {
    const branchId = branch.id;

    const unlistenGitState = onBranchGitStateUpdated(branchId, (payload) => {
      if (timeline) {
        timeline = { ...timeline, gitState: payload.gitState };
      }
      // The backend just computed this branch's state (possibly for another
      // caller, e.g. the bulk refresh on project open or a forced post-push
      // refresh), so its fetch TTL is at least this fresh.
      lastGitStateRefreshAt = Date.now();
      // `refreshingGitState` is cleared by startGitStateRefresh's settle
      // handler, not here: an event from an external refresh (e.g. the bulk
      // refresh on project open) must not end the spinner while this card's
      // own refresh is still in flight.
    });

    return () => {
      unlistenGitState();
    };
  });

  // Load timeline when a branch becomes timeline-ready.
  //
  // While it is not ready, forget which key was loaded. A remote branch has
  // the same key every time its workspace runs, and `timeline-invalidated` is
  // ignored while it is stopped, so a note or image added then (a dropped
  // file) would otherwise never show: the restart would find its key already
  // loaded and skip. Forgetting it makes the restart an initial load, which
  // shows the cached timeline if it is still fresh and fetches otherwise.
  $effect(() => {
    const timelineKey = branchTimelineReadyKey(branch);
    if (!timelineKey) {
      loadedTimelineKey = null;
      return;
    }
    if (timelineKey === loadedTimelineKey || timelineKey === requestedTimelineKey) return;

    void loadTimeline({ timelineKey });
  });

  // Re-fetch timeline when the cache is invalidated (e.g. after project-setup-progress)
  $effect(() => {
    const handler = (e: Event) => {
      // A null list means "every branch" — the change feed lost track of what
      // it dropped, so nothing is known to be current.
      const { branchIds } = (e as CustomEvent<{ branchIds: string[] | null }>).detail;
      const timelineKey = branchTimelineReadyKey(branch);
      if ((branchIds === null || branchIds.includes(branch.id)) && timelineKey) {
        void loadTimeline({ force: true });
      }
    };
    window.addEventListener('timeline-invalidated', handler);
    return () => window.removeEventListener('timeline-invalidated', handler);
  });

  // Re-fetch project note hashtag items when a project note is deleted
  $effect(() => {
    const projectId = branch.projectId;
    if (!projectId) return;
    const handler = () => {
      const ticket = projectNoteFetchOrder.issue();
      commands.listProjectNotes(projectId).then((notes) => {
        if (!projectNoteFetchOrder.admit(projectId, ticket)) return;
        projectNoteHashtagItems = projectNotesToHashtagItems(notes);
      });
    };
    window.addEventListener('project-notes-invalidated', handler);
    return () => window.removeEventListener('project-notes-invalidated', handler);
  });

  // Re-fetch timeline when page resumes from a freeze (cache-stale event)
  $effect(() => {
    const handler = () => {
      if (branchTimelineReadyKey(branch)) {
        void loadTimeline();
      }
    };
    window.addEventListener('cache-stale', handler);
    return () => window.removeEventListener('cache-stale', handler);
  });

  function loadTimeline(options?: { timelineKey?: string | null; force?: boolean }) {
    const load = runTimelineLoad(options);
    latestTimelineLoad = load;
    return load;
  }

  /**
   * Resolves once the newest timeline load has settled. A load that a newer
   * one supersedes returns early, before anything it fetched is shown, so
   * awaiting a `loadTimeline()` does not mean its rows are on screen. This
   * follows on to whichever load started last.
   */
  async function timelineLoadsSettled() {
    let load: Promise<void>;
    do {
      load = latestTimelineLoad;
      await load;
    } while (load !== latestTimelineLoad);
  }

  async function runTimelineLoad({
    timelineKey = branchTimelineReadyKey(branch),
    force = false,
  }: { timelineKey?: string | null; force?: boolean } = {}) {
    if (!timelineKey) return;

    const loadVersion = ++timelineLoadVersion;
    requestedTimelineKey = timelineKey;
    const isInitialLoad = !timeline || loadedTimelineKey !== timelineKey;
    error = null;
    // Cancel any in-flight revalidation so it can't overwrite fresher data
    revalidationVersion++;

    try {
      if (isInitialLoad) {
        if (!force) {
          const { cached, fresh } = commands.getBranchTimelineWithRevalidation(branch.id);
          if (cached) {
            if (isCurrentTimelineLoad(loadVersion, timelineKey)) {
              applyCachedTimeline(cached, fresh, timelineKey);
            }
            return;
          }
        }
        // No cache — show loading spinner as before
        loading = true;
      }

      const nextTimeline = await commands.getBranchTimeline(branch.id, {
        force: force || !isInitialLoad,
      });
      if (!isCurrentTimelineLoad(loadVersion, timelineKey)) return;
      timeline = nextTimeline;
      loadedTimelineKey = timelineKey;
      prunePlaceholders(nextTimeline);
    } catch (e) {
      if (!isCurrentTimelineLoad(loadVersion, timelineKey)) return;
      error = e instanceof Error ? e.message : String(e);
    } finally {
      if (requestedTimelineKey === timelineKey) {
        requestedTimelineKey = null;
      }
      if (isCurrentTimelineLoad(loadVersion, timelineKey)) {
        loading = false;
      }
    }

    startGitStateRefresh();
  }

  // =========================================================================
  // Timeline item interactions
  // =========================================================================

  function openDiffDetail(options: {
    commitSha?: string;
    scope?: 'branch' | 'commit' | 'worktree';
    reviewId?: string;
    beforeLabel?: string;
    afterLabel?: string;
    readonly?: boolean;
  }) {
    openDiffRoute({
      branchId: branch.id,
      projectId: branch.projectId,
      commitSha: options.commitSha,
      scope: options.scope ?? 'branch',
      reviewId: options.reviewId,
      beforeLabel:
        options.beforeLabel ??
        (options.scope === 'commit' ? 'parent' : formatBaseBranch(branch.baseBranch)),
      afterLabel:
        options.afterLabel ??
        (options.scope === 'worktree'
          ? 'worktree'
          : options.commitSha
            ? options.commitSha.slice(0, 7)
            : branch.branchName),
      readonly: options.readonly,
      commits: timeline?.commits,
      baseBranchLabel: formatBaseBranch(branch.baseBranch),
      branchLabel: branch.branchName,
      projectName,
      githubRepo: repoLabel?.headRepo ?? repoLabel?.githubRepo,
      subpath: repoLabel?.subpath,
    });
  }

  /** Look up a note from timeline data by session ID. */
  function noteForSession(sessionId: string): NoteTimelineItem | null {
    return timeline?.notes.find((n) => n.sessionId === sessionId) ?? null;
  }

  function noteToOpenState(note: NoteTimelineItem, chatOpen = false): OpenNoteState {
    return {
      noteId: note.id,
      title: note.title,
      content: note.content,
      sessionId: note.sessionId ?? undefined,
      noteUpdatedAt: note.updatedAt,
      chatOpen,
      nextSteps: computeNoteNextSteps(note.id),
    };
  }

  function openNoteChatForSession(sessionId: string): boolean {
    const note = noteForSession(sessionId);
    if (note) {
      openNote = noteToOpenState(note, true);
      return true;
    }

    const pendingNote = getPendingSessionItems(branch.id).find(
      (item) =>
        item.sessionId === sessionId &&
        (item.type === 'generating-note' || item.type === 'queued-note')
    );
    if (!pendingNote) return false;

    openNote = {
      title: pendingNote.title,
      content: '',
      sessionId,
      chatOpen: true,
    };
    return true;
  }

  function handleCommitClick(sha: string) {
    openDiffDetail({
      commitSha: sha,
      scope: 'commit',
      beforeLabel: 'parent',
      afterLabel: sha.slice(0, 7),
    });
  }

  function handleNoteClick(note: NoteClickInfo) {
    // The user wrote this one, so clicking it reopens the editor rather than
    // the read-only viewer.
    if (note.subtype === WRITTEN_NOTE_SUBTYPE) {
      openWriteNote = {
        note: { id: note.noteId, title: note.title, content: note.content },
      };
      // The viewer marks the notes it shows read; the editor does it here.
      writeNoteRead('branch', note.noteId, true).catch((error) => {
        console.warn('Failed to mark note read', error);
      });
      return;
    }
    openNote = {
      noteId: note.noteId,
      title: note.title,
      content: note.content,
      sessionId: note.sessionId,
      noteUpdatedAt: note.updatedAt,
      nextSteps: computeNoteNextSteps(note.noteId),
    };
  }

  async function handleSaveWrittenNote(draft: { title: string; content: string }) {
    const existing = openWriteNote?.note;
    if (existing) {
      await commands.updateNote(existing.id, draft.title, draft.content);
    } else {
      await commands.createNote(branch.id, draft.title, draft.content, WRITTEN_NOTE_SUBTYPE);
    }
    commands.invalidateBranchTimeline(branch.id);
    await loadTimeline();
  }

  async function handleReviewClick(reviewId: string) {
    const item = timeline?.reviews.find((review) => review.id === reviewId);
    if (item) {
      openDiffDetail({
        commitSha: item.commitSha,
        scope: item.scope,
        reviewId,
        beforeLabel: item.scope === 'commit' ? 'parent' : formatBaseBranch(branch.baseBranch),
        afterLabel: item.commitSha.slice(0, 7),
      });
      return;
    }

    try {
      const review = await commands.getReview(reviewId);
      if (!review) {
        notifyError('Review not found', 'This review no longer exists.');
        await loadTimeline();
        return;
      }
      openDiffDetail({
        commitSha: review.commitSha,
        scope: review.scope,
        reviewId,
        beforeLabel: review.scope === 'commit' ? 'parent' : formatBaseBranch(branch.baseBranch),
        afterLabel: review.commitSha.slice(0, 7),
      });
    } catch (e) {
      console.error('Failed to open review:', e);
      notifyError('Failed to open review', e);
    }
  }

  // A queued pull outlives this component (it drains when the branch frees up),
  // so its state lives in the global pullStateStore (read as `storePullState`
  // above, alongside pushState). The immediate pull stays local: it is awaited
  // right here.
  /** Pull is waiting on the branch session queue rather than running. */
  let pullQueuedOrigin = $derived(storePullState?.state === 'queued');
  let pullSessionId = $derived(storePullState?.sessionId ?? null);
  /** True for both the immediate pull and a drained one still running. */
  let pullInFlight = $derived(pullingOrigin || storePullState?.state === 'pulling');

  /**
   * Pull origin's new commits, or queue the pull behind in-flight branch work.
   *
   * The backend decides which — an idle branch fast-forwards immediately, with no
   * session row for what is usually an instant operation — and it dedupes repeat
   * clicks, so this is deliberately not gated on `branchSessionBusy`.
   */
  async function handlePullOrigin() {
    if (pullInFlight || pullQueuedOrigin) return;
    pullingOrigin = true;
    try {
      const queuedSessionId = await commands.pullOrQueueBranch(branch.id);
      if (queuedSessionId) {
        pullStateStore.setPullQueued(branch.id, queuedSessionId);
      }
      await loadTimeline();
    } catch (e) {
      notifyError('Pull failed', e);
    } finally {
      pullingOrigin = false;
    }
  }

  /**
   * Drop a pull that is still waiting on the branch queue.
   *
   * The store entry is cleared here rather than by the completion listener: a
   * session that never ran isn't in the session registry, so its cancellation
   * event carries no pull session type to match on. It waits for the backend to
   * confirm the cancellation — see `createQueuedSessionCanceller`.
   */
  const runCancelQueuedPull = createQueuedSessionCanceller({
    cancel: (sessionId) => commands.cancelSession(sessionId),
    clearState: () => pullStateStore.clearPullState(branch.id),
    onError: (e) => notifyError('Could not cancel queued pull', e),
  });

  async function cancelQueuedPull() {
    const sessionId = pullSessionId;
    if (!pullQueuedOrigin || !sessionId) return;
    if (await runCancelQueuedPull(sessionId)) {
      commands.invalidateBranchTimeline(branch.id);
      await loadTimeline();
    }
  }

  /**
   * Fallback polling for a pull on the branch queue, mirroring the push poller in
   * BranchCardPrButton.
   *
   * A queued pull is drained headless, so `session-status-changed` is the only
   * thing that moves it off "Pull queued" and reports a failure. If that event is
   * missed the badge sticks until the user clicks Cancel and a failed pull loses
   * its toast, so poll the session too. The effect tracks `storePullState`, so
   * whichever of the two gets there first tears the other down.
   *
   * A deleted session comes back as `null` from `getSession`, so a rejection only
   * ever means the backend was unreachable. Those are tolerated for a few
   * consecutive attempts — dropping the badge on the first blip would strand a
   * still-queued pull with no Cancel button and no signal to re-click.
   */
  $effect(() => {
    const sessionId = storePullState?.sessionId;
    if (!sessionId) return;

    const failures = createPollFailureTracker();
    const interval = setInterval(async () => {
      try {
        const session = await commands.getSession(sessionId);
        failures.recordSuccess();
        const disposition = classifyPolledSession(session);
        if (disposition === 'waiting') return;
        if (disposition === 'active') {
          pullStateStore.markQueuedPullStarted(branch.id, sessionId);
          return;
        }
        // 'gone' or 'finished': either way the badge has to go, and a drained pull
        // that failed is the only outcome still worth telling the user about.
        pullStateStore.clearPullState(branch.id);
        if (session?.status === 'error') {
          notifyError(
            'Pull failed',
            session.errorMessage ?? 'The queued pull could not fast-forward this branch.'
          );
        }
        commands.invalidateBranchTimeline(branch.id);
        await loadTimeline();
      } catch (e) {
        if (!failures.recordFailure()) {
          console.warn(
            `[BranchCard] Could not poll pull session ${sessionId} for branch ${branch.id}, retrying:`,
            e
          );
          return;
        }
        console.error(
          `[BranchCard] Lost track of pull session ${sessionId} for branch ${branch.id}:`,
          e
        );
        pullStateStore.clearPullState(branch.id);
      }
    }, 5_000);

    return () => clearInterval(interval);
  });

  function formatCommitCount(count: number, noun = 'commit'): string {
    return `${count} ${noun}${count === 1 ? '' : 's'}`;
  }

  // The branch on origin this checkout pushes to, as the backend resolved it
  // from git's upstream tracking (`gitState.upstream.ref`).
  let resetToOriginTarget = $derived(pushTargetRef(branch, timeline?.gitState));
  let remoteRef = $derived(divergedPushTargetRef(branch, timeline?.gitState));
  let renameRemoteRef = $derived(renamePushTargetRef(branch, timeline?.gitState));
  let resetToOriginDescription = $derived.by(() => {
    const state = timeline?.gitState;
    if (state?.upstream.relation === 'diverged') {
      return (
        `Origin has ${formatCommitCount(state.upstream.behind)} that your local branch does not. ` +
        `Resetting will discard ${formatCommitCount(state.upstream.ahead, 'local commit')} ` +
        `and make this branch match ${resetToOriginTarget}. This will also discard ` +
        'uncommitted changes and remove untracked files.'
      );
    }

    return (
      `Reset ${branch.branchName} to ${resetToOriginTarget}? This will discard local commits ` +
      'that are not on origin, discard uncommitted changes, and remove untracked files.'
    );
  });

  function handleResetToOrigin() {
    if (timeline?.gitState?.upstream.relation !== 'diverged') return;
    showResetToOriginDialog = true;
  }

  async function confirmResetToOrigin() {
    if (resettingToOrigin || commandPipelinePending || branchSessionBusy) return;
    showResetToOriginDialog = false;
    resettingToOrigin = true;
    try {
      await commands.resetBranchToRemote(branch.id);
      commands.invalidateBranchTimeline(branch.id);
      await loadTimeline({ force: true });
    } catch (e) {
      notifyError('Reset to Origin failed', e);
    } finally {
      resettingToOrigin = false;
    }
  }

  // `storePushState` (read above) is shared with BranchCardPrButton (single entry
  // per branch.id), updated by the global sessionStatusListener on completion, and
  // covered by a 5s polling fallback in BranchCardPrButton.
  let pushingOrigin = $derived(storePushState?.state === 'pushing');
  /** Push is waiting on the branch session queue rather than running. */
  let pushQueuedOrigin = $derived(storePushState?.state === 'queued');
  let pushSessionId = $derived(storePushState?.sessionId ?? null);
  let forcePushingOrigin = $derived(pushingOrigin);
  let forcePushSessionId = $derived(pushSessionId);

  async function handlePushOrigin() {
    // Deliberately not gated on `branchSessionBusy`: the backend decides
    // between pushing now and queueing behind in-flight branch work, and it
    // dedupes repeat clicks of the same action.
    if (pushingOrigin || pushQueuedOrigin || commandPipelinePending) return;
    const agents = isRemote ? REMOTE_AGENTS : agentState.providers;
    const provider = getPreferredAgent(agents) ?? undefined;
    pushStateStore.setPushing(branch.id, '__pending__', false);
    try {
      const response = await commands.pushBranch(branch.id, provider, false);
      pushStateStore.setPushLaunch(branch.id, response, false);
    } catch (e) {
      pushStateStore.setPushError(branch.id, e instanceof Error ? e.message : String(e));
      notifyError('Push failed', e);
    }
  }

  // "New Branch on Top…": the form opens on a pushed branch. One with
  // commits origin lacks is pushed first, from PushParentFirstDialog.
  const newBranchOnTop = new NewBranchOnTop({
    branch: () => branch,
    gitState: () => timeline?.gitState,
    hasUnpushedCommits: (branchId) => commands.hasUnpushedCommits(branchId),
    push: handlePushOrigin,
    pushState: () => storePushState,
    open: (base) => onNewBranchOnTop?.(base),
    onError: notifyError,
  });
  const onTopBlocker = $derived(newBranchOnTopBlocker(branch, projectRepo?.githubRepo));

  /**
   * Drop a push that is still waiting on the branch queue.
   *
   * The store entry is cleared here rather than by the completion listener: a
   * session that never ran isn't in the session registry, so its cancellation
   * event carries no push session type to match on. It waits for the backend to
   * confirm the cancellation — see `createQueuedSessionCanceller`.
   */
  const runCancelQueuedPush = createQueuedSessionCanceller({
    cancel: (sessionId) => commands.cancelSession(sessionId),
    clearState: () => pushStateStore.clearPushState(branch.id),
    onError: (e) => notifyError('Could not cancel queued push', e),
  });

  async function cancelQueuedPush() {
    const sessionId = pushSessionId;
    if (!pushQueuedOrigin || !sessionId || sessionId === '__pending__') return;
    if (await runCancelQueuedPush(sessionId)) {
      commands.invalidateBranchTimeline(branch.id);
      await loadTimeline();
    }
  }

  /**
   * Clear the deferred push ("Push after current work") from its footer row.
   * Unlike a queued push there is no session to cancel: the flag on the branch
   * is all there is, and clearing it locally hides the row before the
   * `branch-changed` refetch lands.
   */
  function cancelDeferredPush() {
    commands
      .cancelDeferredPush(branch.id)
      .then(() => {
        branch.deferredPush = null;
        branch.deferredPushRequestedAt = null;
      })
      .catch((e) => notifyError('Could not cancel deferred push', e));
  }

  function openPushSession() {
    if (pushSessionId && pushSessionId !== '__pending__') {
      sessionMgr.openSessionId = pushSessionId;
    }
  }

  let showForcePushDialog = $state(false);

  function handleForcePush() {
    showForcePushDialog = true;
  }

  async function confirmForcePush() {
    // Like `handlePushOrigin`, not gated on `branchSessionBusy` — the backend
    // queues the force push behind in-flight branch work.
    if (forcePushingOrigin || pushQueuedOrigin || commandPipelinePending) {
      // Another operation is in progress — keep the dialog open so the user
      // understands why the action didn't proceed.
      return;
    }
    showForcePushDialog = false;
    const agents = isRemote ? REMOTE_AGENTS : agentState.providers;
    const provider = getPreferredAgent(agents) ?? undefined;
    pushStateStore.setPushing(branch.id, '__pending__', true);
    try {
      const response = await commands.pushBranch(branch.id, provider, true);
      pushStateStore.setPushLaunch(branch.id, response, true);
    } catch (e) {
      pushStateStore.setPushError(branch.id, e instanceof Error ? e.message : String(e));
      notifyError('Force push failed', e);
    }
  }

  function openForcePushSession() {
    if (forcePushSessionId && forcePushSessionId !== '__pending__') {
      sessionMgr.openSessionId = forcePushSessionId;
    }
  }

  async function handleSessionModalClose() {
    const closedSessionId = sessionMgr.openSessionId;
    sessionMgr.openSessionId = null;
    void loadTimeline();
    // If the closed modal was the PR session, check if it finished while open
    if (
      prButton &&
      closedSessionId &&
      closedSessionId === prButton.getPrSessionId() &&
      prButton.getPrCreatingState() === 'creating'
    ) {
      try {
        const session = await commands.getSession(closedSessionId);
        if (session && classifyPolledSession(session) === 'finished') {
          prButton.handlePrSessionComplete(session.status);
        }
      } catch {
        // Ignore — the polling fallback will catch it
      }
    }
    // If the closed modal was the push session, check if it finished while open
    if (
      prButton &&
      closedSessionId &&
      closedSessionId === prButton.getPushSessionId() &&
      prButton.getPushingState() === 'pushing'
    ) {
      try {
        const session = await commands.getSession(closedSessionId);
        if (session && classifyPolledSession(session) === 'finished') {
          prButton.handlePushSessionComplete(session.status, session);
        }
      } catch {
        // Ignore — the polling fallback will catch it
      }
    }
  }

  function formatDiscardPreview(preview: WorktreeChangesPreview): string {
    const sections: string[] = [];
    if (preview.revertPaths.length > 0) {
      sections.push(
        `Revert tracked changes:\n${preview.revertPaths.map((path) => `- ${path}`).join('\n')}`
      );
    }
    if (preview.removePaths.length > 0) {
      sections.push(
        `Remove untracked/new files:\n${preview.removePaths.map((path) => `- ${path}`).join('\n')}`
      );
    }
    return `This will discard uncommitted worktree changes.\n\n${sections.join('\n\n')}`;
  }

  async function handleDiscardWorktreeChanges() {
    if (discardingWorktreeChanges) return;

    let preview: WorktreeChangesPreview;
    try {
      preview = await commands.getWorktreeChangesPreview(branch.id);
    } catch (e) {
      notifyError('Could not inspect changes', e);
      return;
    }

    if (preview.conflictedPaths.length > 0) {
      toast.error('Conflicts need manual recovery', {
        description: preview.conflictedPaths.join('\n'),
        duration: Infinity,
      });
      return;
    }

    if (preview.revertPaths.length === 0 && preview.removePaths.length === 0) {
      await loadTimeline();
      return;
    }

    const doDiscard = async () => {
      confirmDelete = null;
      discardingWorktreeChanges = true;
      try {
        await commands.discardWorktreeChanges(branch.id, preview);
        commands.invalidateBranchTimeline(branch.id);
        await loadTimeline();
      } catch (e) {
        notifyError('Discard failed', e);
      } finally {
        discardingWorktreeChanges = false;
      }
    };

    confirmDelete = {
      title: 'Discard Changes',
      message: formatDiscardPreview(preview),
      confirmLabel: 'Discard',
      onConfirm: doDiscard,
    };
  }

  function handleDeleteCommit(sha: string, sessionId?: string, opts?: { altKey: boolean }) {
    const doDelete = async () => {
      confirmDelete = null;
      deletingCommitKeys = new Set([...deletingCommitKeys, sha]);
      try {
        await commands.deleteCommit(branch.id, sha, !!sessionId);
        await loadTimeline();
      } catch (e) {
        console.error('Failed to delete commit:', e);
        notifyError('Failed to delete commit', e);
      } finally {
        deletingCommitKeys = new Set([...deletingCommitKeys].filter((k) => k !== sha));
      }
    };
    if (opts?.altKey) {
      doDelete();
      return;
    }
    confirmDelete = {
      title: 'Delete Commit',
      message:
        'This will reset the branch to the parent commit, removing this commit and its changes.' +
        (sessionId ? ' The linked session will also be deleted.' : ''),
      onConfirm: doDelete,
    };
  }

  function handleDeleteNote(noteId: string, sessionId?: string, opts?: { altKey: boolean }) {
    const doDelete = async () => {
      confirmDelete = null;
      try {
        await deleteSessionLinkedItem(() => commands.deleteNote(noteId, !!sessionId), sessionId);
        forgetDeletedNote('branch', noteId);
        loadTimeline();
      } catch (e) {
        console.error('Failed to delete note:', e);
        notifyError('Failed to delete note', e);
      }
    };
    if (opts?.altKey) {
      doDelete();
      return;
    }
    confirmDelete = {
      title: 'Delete Note',
      message:
        'Are you sure you want to delete this note?' +
        (sessionId ? ' The linked session will also be deleted.' : ''),
      onConfirm: doDelete,
    };
  }

  function handleDeleteReview(reviewId: string, sessionId?: string, opts?: { altKey: boolean }) {
    const doDelete = async () => {
      confirmDelete = null;
      try {
        await deleteSessionLinkedItem(
          () => commands.deleteReview(reviewId, !!sessionId),
          sessionId
        );
        loadTimeline();
      } catch (e) {
        console.error('Failed to delete review:', e);
        notifyError('Failed to delete review', e);
      }
    };
    const showConfirmDelete = () => {
      confirmDelete = {
        title: 'Delete Review',
        message:
          'Are you sure you want to delete this review and all its comments?' +
          (sessionId ? ' The linked session will also be deleted.' : ''),
        onConfirm: doDelete,
      };
    };
    const decideDelete = async () => {
      let review: Awaited<ReturnType<typeof commands.getReview>>;
      try {
        review = await commands.getReview(reviewId);
      } catch (e) {
        console.error('Failed to check review before delete:', e);
        showConfirmDelete();
        return;
      }

      // Conservative fallback: if we couldn't load the review, always warn
      if (!review) {
        showConfirmDelete();
        return;
      }

      const shouldWarn = shouldWarnBeforeDeletingReview({
        review,
        commits: timeline?.commits ?? [],
        userCommentCount: countUserComments(review.comments),
      });
      if (shouldWarn) {
        showConfirmDelete();
      } else {
        doDelete();
      }
    };
    if (opts?.altKey) {
      doDelete();
      return;
    }
    void decideDelete();
  }

  async function handleDeletePendingCommit(commitId: string, sessionId?: string) {
    deletingCommitKeys = new Set([...deletingCommitKeys, commitId]);
    try {
      await deleteSessionLinkedItem(
        () => commands.deletePendingCommit(commitId, !!sessionId),
        sessionId
      );
      await loadTimeline();
    } catch (e) {
      console.error('Failed to delete pending commit:', e);
      notifyError('Failed to delete pending commit', e);
    } finally {
      deletingCommitKeys = new Set([...deletingCommitKeys].filter((k) => k !== commitId));
    }
  }

  function handleImageClick(imageId: string) {
    const image = timeline?.images.find((img) => img.id === imageId);
    if (image) {
      viewImageId = imageId;
      viewImageFilename = image.filename;
    }
  }

  function currentDialogReferenceEntry(): ReferenceHistoryEntry | null {
    if (openNote) {
      return {
        kind: 'note',
        noteKind: 'branch',
        id: openNote.noteId ?? openNote.sessionId ?? 'note',
        ref: openNote.noteId ? `#note:${openNote.noteId}` : `#chat:${openNote.sessionId}`,
        title: openNote.title,
        content: openNote.content,
        view: openNote.chatOpen ? 'chat' : 'note',
        sessionId: openNote.sessionId,
        noteUpdatedAt: openNote.noteUpdatedAt,
        branchId: branch.id,
        projectId: branch.projectId,
        repoDir: branch.worktreePath,
        repoLabel,
        hashtagItems,
        diffContext: referenceDiffContext,
      };
    }

    if (sessionMgr.openSessionId) {
      const note = noteForSession(sessionMgr.openSessionId);
      if (note) {
        return {
          kind: 'note',
          noteKind: 'branch',
          id: note.id,
          ref: `#note:${note.id}`,
          title: note.title,
          content: note.content,
          view: 'chat',
          sessionId: sessionMgr.openSessionId,
          noteUpdatedAt: note.updatedAt,
          branchId: branch.id,
          projectId: branch.projectId,
          repoDir: branch.worktreePath,
          repoLabel,
          hashtagItems,
          diffContext: referenceDiffContext,
        };
      }

      return {
        kind: 'chat',
        ref: `#chat:${sessionMgr.openSessionId}`,
        sessionId: sessionMgr.openSessionId,
        branchId: branch.id,
        projectId: branch.projectId,
        repoDir: branch.worktreePath,
        repoLabel,
        hashtagItems,
        diffContext: referenceDiffContext,
      };
    }

    if (viewImageId) {
      return {
        kind: 'image',
        ref: `#image:${viewImageId}`,
        imageId: viewImageId,
        filename: viewImageFilename,
        branchId: branch.id,
        projectId: branch.projectId,
        hashtagItems,
        diffContext: referenceDiffContext,
      };
    }

    return null;
  }

  function closeReferenceDialogs() {
    openNote = null;
    sessionMgr.openSessionId = null;
    viewImageId = null;
  }

  function handleHashtagClick(click: HashtagClickInfo) {
    const target = resolveHashtagReference(click, {
      hashtagItems,
      diffContext: referenceDiffContext,
    });
    if (!target) return;

    const current = currentDialogReferenceEntry();
    if (current) pushReferenceEntry(current);
    pushReferenceEntry(target);
    closeReferenceDialogs();

    if (target.kind === 'diff') {
      openDiffRoute(target.route);
    }
  }

  function handleOpenInnerSession(sessionId: string) {
    const current = currentDialogReferenceEntry();
    if (current) pushReferenceEntry(current);
    pushReferenceEntry({
      kind: 'chat',
      ref: `#chat:${sessionId}`,
      sessionId,
      branchId: branch.id,
      projectId: branch.projectId,
      repoDir: branch.worktreePath,
      repoLabel,
      hashtagItems,
      diffContext: referenceDiffContext,
    });
    closeReferenceDialogs();
  }

  function handleDeleteImage(imageId: string, opts?: { altKey: boolean }) {
    const doDelete = async () => {
      confirmDelete = null;
      deletingImageIds = new Set([...deletingImageIds, imageId]);
      if (viewImageId === imageId) {
        viewImageId = null;
      }
      try {
        await commands.deleteImage(imageId);
        loadTimeline();
      } catch (e) {
        console.error('Failed to delete image:', e);
        notifyError('Failed to delete image', e);
      } finally {
        deletingImageIds = new Set([...deletingImageIds].filter((id) => id !== imageId));
      }
    };
    if (opts?.altKey) {
      doDelete();
      return;
    }
    confirmDelete = {
      title: 'Delete Image',
      message: 'Are you sure you want to delete this image?',
      onConfirm: doDelete,
    };
  }

  // =========================================================================
  // Drag-and-drop: text files → notes, images → timeline (via Tauri native
  // drag-drop events)
  // =========================================================================

  let dragOver = $state(false);
  let cardElement: HTMLDivElement | undefined = $state();

  // Lazy-mount the heavy timeline interior only when this card is within ~1.5
  // viewports of the scroll container. Off-screen cards render just the cheap
  // shell (header) plus a height-preserving placeholder, so switching projects
  // doesn't synchronously build every branch's <BranchTimeline> at once (the
  // dominant project-switch-freeze cost). See Phase 2a of the switch-freeze plan.
  let shouldMountInterior = $state(false);
  let interiorEl: HTMLDivElement | undefined = $state();

  async function handleFileDrop(paths: string[]) {
    const textPaths = paths.filter(isMaybeTextFile);
    const imagePaths = paths.filter(isImageAttachmentFile);

    const [notesAdded, imagesAdded] = await Promise.all([
      textPaths.length > 0 ? addTextFileNotes(textPaths) : 0,
      imagePaths.length > 0 ? addImagePaths(imagePaths) : 0,
    ]);
    notifyAddedOffTimeline(notesAdded + imagesAdded);
  }

  /** Stores each text file as a note. Resolves to how many were stored. */
  async function addTextFileNotes(textPaths: string[]): Promise<number> {
    const placeholders = textPaths.map((filePath) => ({
      key: `drop-${Date.now()}-${filePath}`,
      title: fileNameFromPath(filePath),
      type: 'generating-note' as const,
    }));
    pendingAdds = [...pendingAdds, ...placeholders];

    // Every file is read before any note is created. The reads run
    // concurrently on the backend and answer in any order, and `createNote`
    // keeps the order it is called in (see `writeOrder` in commands.ts). So a
    // note created as soon as its own file had been read would be created in
    // the order the reads answered: a small file dropped after a large one
    // would be listed first, and take the plain title two same-named files
    // compete for.
    const reads = await Promise.all(
      textPaths.map((filePath) =>
        commands.readTextFile(filePath).then(
          (content) => ({ ok: true as const, content }),
          (error: unknown) => ({ ok: false as const, error })
        )
      )
    );
    const stored = await Promise.all(
      // Each callback runs up to its `createNote` call before the next one
      // starts, so the creates are called in drop order.
      reads.map(async (read, i) => {
        const filePath = textPaths[i];
        try {
          if (!read.ok) throw read.error;
          // Through the same split the editor saves through, so a dropped file
          // is stored like any other note: its own leading H1 becomes the
          // title (and leaves the body, which the viewer would otherwise show
          // straight under the file name), and the file name titles the rest.
          const note = splitNoteMarkdown(read.content, fileNameFromPath(filePath));
          await commands.createNote(branch.id, note.title, note.body);
          return true;
        } catch (e) {
          const reason = e instanceof Error ? e.message : typeof e === 'string' ? e : null;
          const detail = reason ?? 'it may be a binary file';
          toast.error('Error', {
            description: `Could not read "${fileNameFromPath(filePath)}" \u2014 ${detail}`,
          });
          pendingAdds = pendingAdds.filter((p) => p.key !== placeholders[i].key);
          return false;
        }
      })
    );
    // A stored note's row stays until the newest load has settled, as an
    // image's does in addTimelineImages, so it gives way to the note rather
    // than clearing before the reload brings the note in.
    void loadTimeline();
    await timelineLoadsSettled();
    const keys = placeholders.map((p) => p.key);
    pendingAdds = pendingAdds.filter((p) => !keys.includes(p.key));
    return stored.filter(Boolean).length;
  }

  /**
   * Confirms a drop or an "Add image" pick that the timeline cannot show yet.
   * Without a timeline key (a remote workspace that is not running, a local
   * branch with no worktree) the card shows a status view, or an empty setup
   * timeline whose "adding..." rows clear without the item appearing. With a
   * key, a failed reload leaves the card showing the error and Retry, with no
   * timeline or an older one that lacks the item. The note or image is still
   * stored and shows once the timeline loads, so say so rather than leave the
   * drop looking like a no-op that invites a duplicate. Checked once the
   * stores and their reload finish, not at drop time: what matters is whether
   * that reload showed the items. `error` then reflects the newest load only,
   * since each load clears it as it starts and cancels older revalidations.
   * Called once per drop or pick with everything it stored, so a drop of
   * notes and images gets one toast.
   */
  function notifyAddedOffTimeline(count: number) {
    if (count === 0) return;
    let when: string;
    if (!branchTimelineReadyKey(branch)) {
      const until = isRemote
        ? 'the workspace is running'
        : worktreeError
          ? 'a retry creates the worktree'
          : 'the worktree is ready';
      when = `on the timeline once ${until}`;
    } else if (error) {
      when = 'once the timeline loads';
    } else {
      return;
    }
    const pronoun = count === 1 ? 'It' : 'They';
    toast.success(`Added ${count} ${count === 1 ? 'file' : 'files'}`, {
      description: `${pronoun} will appear ${when}.`,
    });
  }

  // =========================================================================
  // Images → timeline (drop, or the "…" menu's "Add image")
  // =========================================================================

  let imagePicker: BranchImagePicker | undefined = $state();
  let nextPendingImageId = 0;

  /**
   * Stores images straight onto the timeline — not pending on a session. A
   * drop and "Add image" both land here, so a picked image ends up exactly
   * where a dropped one does.
   *
   * Batches go through `storeTimelineImages`, one queue shared by every card,
   * so only one file is stored at a time. Every image gets an "adding..." row
   * up front, even when its batch queues behind another, since a multi-photo
   * upload from iOS can take seconds.
   * Each store publishes a branch change, and the reload it triggers brings in
   * that image's real row. The placeholder carries the stored image's ID, so
   * `prunePlaceholders` swaps one for the other in that reload's update.
   *
   * Resolves to how many images were stored.
   */
  async function addTimelineImages(images: TimelineImageUpload[]): Promise<number> {
    // Keyed by counter, not name: iOS can hand back several "image.jpg"s.
    const placeholders = images.map(({ name }) => ({
      key: `image-${nextPendingImageId++}`,
      title: name,
      type: 'pending-image' as const,
    }));
    const removePlaceholders = (keys: string[]) => {
      pendingAdds = pendingAdds.filter((p) => !keys.includes(p.key));
    };
    pendingAdds = [...pendingAdds, ...placeholders];

    try {
      const rejections = await storeTimelineImages(images, {
        onStored: (i, image) => {
          const { key } = placeholders[i];
          pendingAdds = pendingAdds.map((p) => (p.key === key ? { ...p, imageId: image.id } : p));
          // In case the change-feed reload landed before the store returned.
          if (timeline) pendingAdds = pruneLandedImages(pendingAdds, timeline);
        },
        onRejected: (i) => removePlaceholders([placeholders[i].key]),
      });
      // One toast for the batch, like the composer's attach errors, so a
      // rejected PDF or oversized image is not a silent no-op. The extension
      // stays in each name: it is what explains a PDF failure.
      const message = formatAttachErrors(rejections);
      if (message) toast.error('Error', { description: message });

      // Wait for the newest load, not just this one: a change-feed reload
      // that supersedes it makes it return early, and dropping the rows below
      // before that reload lands would blink them out.
      void loadTimeline();
      await timelineLoadsSettled();
      return images.length - rejections.length;
    } catch (e) {
      notifyError('Could not add images', e);
      return 0;
    } finally {
      // Fallback for a stored image whose row never arrives (the refresh
      // failed, or it was deleted meanwhile), and for every row after a batch
      // that failed outright, so no spinner can stay forever.
      removePlaceholders(placeholders.map((p) => p.key));
    }
  }

  /** Desktop: files dropped on the card or picked in the open panel. */
  function addImagePaths(paths: string[]) {
    return addTimelineImages(
      paths.map((filePath) => ({
        name: attachBasename(filePath),
        store: () => commands.createImage(branch.id, branch.projectId, filePath),
      }))
    );
  }

  /** Web: files picked through the file input (on iOS, Photo Library or Files). */
  function addImageFiles(files: File[]) {
    return addTimelineImages(
      files.map((file) => ({
        name: file.name,
        store: async () =>
          commands.createImageFromData(
            branch.id,
            branch.projectId,
            file.name,
            file.type,
            await fileToBase64(file)
          ),
      }))
    );
  }

  // Remote cards take drops too, whatever their workspace's status: the file is
  // read on this machine and the note or image lands in the local store, never
  // on the workspace.
  //
  // A card being deleted takes neither the highlight nor the drop. The store
  // would race the delete, and its toast would promise the file to a card about
  // to vanish, or, if the delete won, blame the file ("Could not read …").
  // `onDrop` reads `deleting` as each drop arrives, not the effect, so the
  // subscription stays put while it flips; a failed delete restores the card.
  // The highlight derives from it in the markup, so it follows a flip mid-hover
  // too.
  $effect(() => {
    const el = cardElement;
    if (!el) return;

    const unsub = untrack(() =>
      subscribeDragDrop({
        element: el,
        onDragOver: (over) => {
          dragOver = over;
        },
        onDrop: (paths) => {
          if (deleting) return;
          void handleFileDrop(paths);
        },
      })
    );

    return unsub;
  });

  // Drive shouldMountInterior from an IntersectionObserver on the card root.
  // The observer is created (and disconnected on cleanup) inside this effect,
  // so switching projects tears it down with the component — no leaked
  // observers. Depends only on cardElement, so it isn't re-created on every
  // timeline refresh.
  $effect(() => {
    const el = cardElement;
    if (!el) return;
    // SSR / unsupported environment: mount eagerly so content is never hidden.
    if (typeof IntersectionObserver === 'undefined') {
      shouldMountInterior = true;
      return;
    }
    // Prefer the real scroll container (.main-panel) as the observer root; fall
    // back to the viewport (null) if the card isn't inside one — the card still
    // moves within the viewport as .main-panel scrolls, so null works too.
    const root = el.closest('.main-panel');
    const observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          shouldMountInterior = entry.isIntersecting;
        }
      },
      // ~1.5 viewports of slop so interiors mount just before scrolling into
      // view (seamless) and brief scroll-bys don't thrash mount/unmount.
      { root, rootMargin: '150% 0px', threshold: 0 }
    );
    observer.observe(el);
    return () => observer.disconnect();
  });

  // While the interior is mounted, keep its rendered height cached by branch.id
  // so the placeholder shown after unmount preserves scroll position (no jump).
  $effect(() => {
    const el = interiorEl;
    if (!el) return;
    if (typeof ResizeObserver === 'undefined') {
      const height = el.offsetHeight;
      if (height > 0) interiorHeightCache.set(branch.id, height);
      return;
    }
    const ro = new ResizeObserver(() => {
      const height = el.offsetHeight;
      if (height > 0) interiorHeightCache.set(branch.id, height);
    });
    ro.observe(el);
    return () => ro.disconnect();
  });
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  bind:this={cardElement}
  class="branch-card"
  class:deleting
  class:creating-worktree={isLocal && !branch.worktreePath && !worktreeError && !deleting}
  data-branch-id={branch.id}
  class:drag-over={dragOver && !deleting}
>
  {#if deleting}
    <div class="deleting-overlay">
      <Spinner size={16} />
      <span>Deleting…</span>
    </div>
  {:else if isLocal && !branch.worktreePath && worktreeError}
    <div class="card-header">
      <BranchCardHeaderInfo
        branchId={branch.id}
        branchName={branch.branchName}
        {remoteRef}
        {repoLabel}
        leadWithBranch={hasSiblingBranches}
        baseBranch={formatBaseBranch(branch.baseBranch)}
        {stackBase}
        {onShowStackParent}
        stackChips={stackStateChips}
      />
      <div class="header-actions">
        <Button
          variant="ghost"
          size="icon-sm"
          title="Delete branch"
          aria-label="Delete branch"
          onclick={() => onDelete?.()}
          class="size-7 text-[var(--text-faint)]"
        >
          <Trash2 size={16} />
        </Button>
      </div>
    </div>
    <div class="card-content">
      <div class="worktree-error">
        <div class="worktree-error-message">
          <AlertCircle size={14} />
          <span>Failed to create worktree: {worktreeError}</span>
        </div>
        <Button variant="outline" size="sm" onclick={() => onRetryWorktree?.()}>Retry</Button>
      </div>
    </div>
  {:else}
    <div class="card-header">
      {#if isRemote}
        <Cloud size={14} class="header-icon {cloudStatusClass(remoteWorkspaceStatus)}" />
      {:else if prStatus === 'merged'}
        <GitPullRequest size={14} class="header-icon pr-status-merged" />
      {:else if prStatus === 'checks_failing'}
        <GitPullRequest size={14} class="header-icon pr-status-checks-failing" />
      {:else if prStatus === 'open'}
        <GitPullRequest size={14} class="header-icon" />
      {:else if prStatus === 'closed'}
        <GitPullRequestClosed size={14} class="header-icon" />
      {:else if prStatus === 'conflict'}
        <GitPullRequestClosed size={14} class="header-icon pr-status-conflict" />
      {:else if hasCodeChanges}
        <GitPullRequestDraft size={14} class="header-icon pr-status-draft" />
      {:else}
        <Sprout size={14} class="header-icon pr-status-clean" />
      {/if}
      <BranchCardHeaderInfo
        branchId={branch.id}
        branchName={branch.branchName}
        {remoteRef}
        {repoLabel}
        leadWithBranch={hasSiblingBranches}
        baseBranch={formatBaseBranch(branch.baseBranch)}
        {stackBase}
        {onShowStackParent}
        stackChips={stackStateChips}
        onStackChipAction={handleStackChipAction}
        parentAheadCount={timeline?.gitState?.base.commitsSinceFork ?? 0}
        onRebase={rebaseAlreadyInFlight ? undefined : () => startBranchCommandPipeline('rebase')}
        onRebaseAndForcePush={() =>
          startBranchCommandPipeline('rebase', undefined, { thenForcePush: true })}
        rebaseDisabledReason={branchCommandDisabledReason}
        {restack}
        warning={branchIdentityWarning}
        {refreshingGitState}
        fetchError={timeline?.gitState?.fetch.error ?? null}
      />
      <div class="header-actions touch-hit-group">
        {#if isRemote && remoteWorkspaceStatus !== 'running' && remoteWorkspaceStatus !== 'starting'}
          <RemoteWorkspaceStatusBadge status={remoteWorkspaceStatus} />
        {/if}
        <BranchCardActionsBar
          {branch}
          repoLabel={projectRepo}
          {isLocal}
          {isRemote}
          {isSettingUp}
          {remoteWorkspaceStatus}
          {onDelete}
          {onRename}
          {renameRemoteRef}
          {onMove}
          onChangeBase={() => openChangeBase('change')}
          {onAddBranch}
          onNewBranchOnTop={onNewBranchOnTop ? () => void newBranchOnTop.request() : undefined}
          newBranchOnTopBlocker={onTopBlocker}
          onNoteCreated={() => loadTimeline()}
          onRebaseBranch={() => startBranchCommandPipeline('rebase')}
          onSquashCommits={() => startBranchCommandPipeline('squash')}
          rebaseSquashDisabled={!!branchCommandDisabledReason}
          {rebaseAlreadyInFlight}
          {restack}
          squashBlockedReason={squashHeldReason}
          onRestackChildren={stackedBranchCount > 0 ? () => openRestackChildren() : undefined}
          {commitCount}
        />
      </div>
    </div>

    <BranchCardPrButton
      bind:this={prButton}
      {branch}
      {isLocal}
      {isRemote}
      {hasCodeChanges}
      {timeline}
      showButton={false}
      {workInFlight}
      {stackParent}
      {restack}
      onRestack={restackUnavailableReason ? undefined : () => startBranchCommandPipeline('rebase')}
      onRetargetBeforeCreate={parentMergedRetarget
        ? () => retargetBeforePr(parentMergedRetarget)
        : undefined}
      onOpenSession={(sid) => {
        sessionMgr.openSessionId = sid;
      }}
    />

    <div class="card-content">
      {#if isRemote && (remoteWorkspaceStatus === 'stopped' || remoteWorkspaceStatus === 'suspended' || remoteWorkspaceStatus === 'error')}
        <RemoteWorkspaceStatusView
          status={remoteWorkspaceStatus}
          {workspaceError}
          fallbackError={error}
          onRetry={onRetryWorkspace}
        />
      {:else if loading && !isSettingUp}
        <div class="loading">
          <Spinner size={14} />
          <span>Loading...</span>
        </div>
      {:else if error && !timeline}
        <div class="error">
          <span>{error}</span>
          <Button variant="outline" size="xs" onclick={() => loadTimeline()}>Retry</Button>
        </div>
      {:else if timeline || isSettingUp}
        <StackStaleBanner
          commits={timeline?.gitState?.stack?.parentCommits}
          unshown={timeline?.gitState?.stack?.unshownMergedParent}
          baseBranch={formatBaseBranch(branch.baseBranch)}
        />
        {#if shouldMountInterior}
          <div class="timeline-interior" bind:this={interiorEl}>
            <BranchTimeline
              timeline={timeline ?? emptyTimeline}
              repoDir={branch.worktreePath}
              {hashtagItems}
              {pendingAdds}
              pendingItems={getPendingSessionItems(branch.id)}
              {prunedSessionIds}
              {error}
              transferring={projectsDataStore.isProjectTransferring(branch.projectId)}
              gitActionDisabledReason={branchIdentityWarning}
              onRetry={() => loadTimeline()}
              deletingItems={timelineDeletingItems}
              onSessionClick={(sid) => {
                if (!openNoteChatForSession(sid)) {
                  sessionMgr.handleTimelineSessionClick(sid);
                }
              }}
              onResumeClick={(sid) => {
                // The Resume button stays up until this reload lands, so the
                // reload runs inside the resume's in-flight guard.
                void resumeSessionFromRow(sid, branch.id, () => loadTimeline());
              }}
              onCommitClick={handleCommitClick}
              onNoteClick={handleNoteClick}
              onReviewClick={handleReviewClick}
              onDeleteCommit={handleDeleteCommit}
              onDeletePendingCommit={handleDeletePendingCommit}
              onDeleteNote={handleDeleteNote}
              onSetNoteRead={(noteId, read) =>
                void setNoteReadState({ kind: 'branch', noteId }, read)}
              onDeleteReview={handleDeleteReview}
              onImageClick={handleImageClick}
              onDeleteImage={handleDeleteImage}
              onStartQueuedNow={(sid) => {
                commands
                  .startQueuedSessionNow(branch.id, sid)
                  .then(() => loadTimeline())
                  .catch((e) => {
                    console.error('Failed to start queued session:', e);
                    toast.error('Start failed', {
                      description:
                        e instanceof Error
                          ? e.message
                          : typeof e === 'string'
                            ? e
                            : 'Could not start the session. Please try again.',
                    });
                  });
              }}
              remote={isRemote}
              onStartQueuedInParallel={(sid) => {
                commands
                  .startQueuedSessionInParallel(branch.id, sid)
                  .then(() => loadTimeline())
                  .catch((e) => {
                    console.error('Failed to start queued session in parallel:', e);
                    // The backend says why. A refusal has left the session
                    // queued as it was. A start that failed after its claim
                    // has not: the session is an independent one by then,
                    // and ended as failed, which the reload shows.
                    toast.error('Start in parallel failed', {
                      description:
                        e instanceof Error
                          ? e.message
                          : typeof e === 'string'
                            ? e
                            : 'Could not start the session in parallel. Please try again.',
                    });
                    void loadTimeline();
                  });
              }}
              onNewNote={() => sessionMgr.openNewSession('note')}
              onNewCommit={() => sessionMgr.openNewSession('commit')}
              onNewReview={hasCodeChanges || sessionMgr.hasCommitSessionInProgress
                ? (e) => sessionMgr.openNewSession('review', e)
                : undefined}
              onWriteNote={() => (openWriteNote = { note: null })}
              onAddImage={() => imagePicker?.open()}
              onPullOrigin={handlePullOrigin}
              onPushOrigin={handlePushOrigin}
              onOpenPushSession={pushSessionId && pushSessionId !== '__pending__'
                ? openPushSession
                : undefined}
              onRebaseBranch={() => startBranchCommandPipeline('rebase')}
              onForcePush={handleForcePush}
              onResetToOrigin={handleResetToOrigin}
              onOpenForcePushSession={forcePushSessionId && forcePushSessionId !== '__pending__'
                ? openForcePushSession
                : undefined}
              onCancelQueuedPush={cancelQueuedPush}
              onCancelQueuedPull={cancelQueuedPull}
              onCancelDeferredPush={cancelDeferredPush}
              deferredPush={branch.deferredPush}
              {deferredPushWaitingOn}
              {forcePushingOrigin}
              {pushQueuedOrigin}
              {pullQueuedOrigin}
              {branchSessionBusy}
              {immediateGitActionDisabledReason}
              queueableGitActionDisabledReason={branchCommandDisabledReason}
              onViewWorktreeDiff={isLocal
                ? () =>
                    openDiffDetail({
                      scope: 'worktree',
                      readonly: true,
                      beforeLabel: 'HEAD',
                      afterLabel: 'worktree',
                    })
                : undefined}
              onCommitWorktreeChanges={() =>
                sessionMgr.startOrQueueSession('commit', 'Commit uncommitted changes')}
              onDiscardWorktreeChanges={handleDiscardWorktreeChanges}
              onNewSessionReferring={(ref) => sessionMgr.openNewSessionReferring(ref)}
              newSessionDisabled={sessionMgr.isNewSessionDisabled || gitUnsafeActionsDisabled}
              pullingOrigin={pullInFlight}
              {pushingOrigin}
              {resettingToOrigin}
              {discardingWorktreeChanges}
              {provisioningLabel}
              {provisioningDetail}
            >
              {#snippet footerActions()}
                {#if hasCodeChanges || branch.prNumber}
                  <div class="footer-right-actions">
                    {#if prButton}
                      {@render prButton.renderButton()}
                    {/if}
                    {#if hasCodeChanges}
                      <Button
                        variant="outline"
                        size="sm"
                        onclick={() => {
                          openDiffDetail({
                            scope: 'branch',
                            beforeLabel: formatBaseBranch(branch.baseBranch),
                            afterLabel: branch.branchName,
                          });
                        }}
                        class="min-w-0 max-w-full !shrink text-xs"
                      >
                        <FileDiff size={13} />
                        <span class="truncate">Diff</span>
                      </Button>
                    {/if}
                  </div>
                {/if}
              {/snippet}
            </BranchTimeline>
          </div>
        {:else}
          <!-- Off-screen: render a height-preserving placeholder (last-measured
               interior height, cached by branch.id) instead of the heavy
               timeline, so the scrollbar/scroll position stay correct. -->
          <div
            class="timeline-placeholder"
            style:min-height="{interiorHeightCache.get(branch.id) ?? DEFAULT_INTERIOR_HEIGHT}px"
            aria-hidden="true"
          ></div>
        {/if}
      {/if}
    </div>
  {/if}
</div>

<!-- Outside the "…" menu, whose content unmounts as it closes: the web
     build's file input has to outlive the tap that opened it. -->
<BranchImagePicker
  bind:this={imagePicker}
  onPickPaths={(paths) => void addImagePaths(paths).then(notifyAddedOffTimeline)}
  onPickFiles={(files) => void addImageFiles(files).then(notifyAddedOffTimeline)}
  onError={(e) => notifyError('Could not open the image picker', e)}
/>

{#if openNote}
  <NoteModal
    open={true}
    title={openNote.title}
    content={openNote.content}
    sessionId={openNote.sessionId}
    sessionStatus={openNoteSessionStatus}
    noteUpdatedAt={openNote.noteUpdatedAt}
    noteId={openNote.noteId}
    noteKind="branch"
    branchId={branch.id}
    projectId={branch.projectId}
    repoDir={branch.worktreePath}
    {repoLabel}
    chatOpen={openNote.chatOpen ?? false}
    onChatOpenChange={(chatOpen) => {
      if (openNote) openNote = { ...openNote, chatOpen };
    }}
    nextSteps={openNote.nextSteps}
    {hashtagItems}
    referenceNav={disabledReferenceNav}
    onOpenSession={handleOpenInnerSession}
    onClose={() => (openNote = null)}
    onHashtagClick={handleHashtagClick}
    onStartSession={(mode, prefill) => {
      const noteRef = openNote?.noteId ? `Re: #note:${openNote.noteId}` : '';
      openNote = null;
      void sessionMgr.startOrQueueSession(mode, noteRef ? `${noteRef}\n${prefill}` : prefill);
    }}
    onStartSessionFromChat={async (mode, request) =>
      (await sessionMgr.startOrQueueSession(mode, request.prompt, request.imageIds)) !== null}
    startSessionFromChatDisabled={sessionMgr.isNewSessionDisabled || gitUnsafeActionsDisabled}
  />
{/if}

{#if openWriteNote}
  <WriteNoteModal
    open={true}
    note={openWriteNote.note}
    projectId={branch.projectId}
    onSave={handleSaveWrittenNote}
    onClose={() => (openWriteNote = null)}
  />
{/if}

{#if viewImageId}
  <ImageViewerModal
    open={true}
    imageId={viewImageId}
    filename={viewImageFilename}
    referenceNav={disabledReferenceNav}
    onClose={() => {
      viewImageId = null;
    }}
    onDelete={() => {
      if (viewImageId) {
        handleDeleteImage(viewImageId);
      }
    }}
  />
{/if}

{#if sessionMgr.showNewSession}
  {@const commitPrefillBase = suggestedPrefill.commit}
  {@const notePrefillBase = suggestedPrefill.note}
  {@const commitPrefill = suggestedPrefill.commitRef
    ? `${suggestedPrefill.commitRef}\n${commitPrefillBase}`
    : commitPrefillBase}
  {@const notePrefill = suggestedPrefill.noteRef
    ? `${suggestedPrefill.noteRef}\n${notePrefillBase}`
    : notePrefillBase}
  {@const usePrefill =
    !sessionMgr.draftPrompt &&
    ((sessionMgr.newSessionMode === 'commit' && !!commitPrefillBase) ||
      (sessionMgr.newSessionMode === 'note' && !!notePrefillBase))}
  {@const prefillText =
    sessionMgr.newSessionMode === 'note'
      ? notePrefill
      : sessionMgr.newSessionMode === 'commit'
        ? commitPrefill
        : ''}
  {@const hasRef =
    (sessionMgr.newSessionMode === 'commit' && !!suggestedPrefill.commitRef) ||
    (sessionMgr.newSessionMode === 'note' && !!suggestedPrefill.noteRef)}
  <NewSessionModal
    open={true}
    {branch}
    mode={sessionMgr.newSessionMode}
    {repoLabel}
    {hasSiblingBranches}
    initialPrompt={usePrefill ? prefillText : sessionMgr.draftPrompt}
    initialImageIds={sessionMgr.draftImageIds}
    prefilled={usePrefill}
    prefillSelection={usePrefill && hasRef ? 'last-line' : 'all'}
    {commitPrefill}
    {notePrefill}
    remote={isRemote}
    willQueue={sessionMgr.willQueue}
    willQueueForMode={(mode, commitMode) => sessionMgr.willQueueForMode(mode, commitMode)}
    loadDraftForMode={(mode) => sessionMgr.loadNewSessionDraftForMode(mode)}
    onDraftChange={(draft, opts) => {
      // Don't persist prefilled text as a draft — it should be re-evaluated
      // each time the dialog opens based on the current timeline state.
      const prompt =
        draft.prompt.trim() === commitPrefill.trim() || draft.prompt.trim() === notePrefill.trim()
          ? ''
          : draft.prompt;
      sessionMgr.handleNewSessionDraftChange({ ...draft, prompt }, opts);
    }}
    onClose={(draft) => {
      // Don't persist prefilled text as a draft — it should be re-evaluated
      // each time the dialog opens based on the current timeline state.
      const prompt =
        draft.prompt.trim() === commitPrefill.trim() || draft.prompt.trim() === notePrefill.trim()
          ? ''
          : draft.prompt;
      sessionMgr.handleNewSessionClose({ ...draft, prompt });
    }}
    onSubmit={(data) => sessionMgr.handleNewSessionSubmit(data)}
  />
{/if}

{#if sessionMgr.openSessionId}
  <SessionModal
    open={true}
    sessionId={sessionMgr.openSessionId}
    repoDir={branch.worktreePath}
    branchId={branch.id}
    projectId={branch.projectId}
    {repoLabel}
    {hashtagItems}
    referenceNav={disabledReferenceNav}
    onClose={handleSessionModalClose}
    onOpenSession={handleOpenInnerSession}
    onHashtagClick={handleHashtagClick}
  />
{/if}

<!-- Mounted only while open, like the dialogs after them: a card that never
     opens one, which is every card of a project with one branch per
     repository, pays for no dialog root. Each resets itself on the rising
     edge of `open`, which a mount that is already open is. -->
{#if changeBaseOpen}
  <ChangeBaseDialog
    bind:open={changeBaseOpen}
    mode={changeBaseMode}
    branchName={branch.branchName}
    currentBase={branch.baseBranch}
    initialBase={changeBaseInitial}
    reason={changeBaseReason}
    prNumber={retargetedPrNumber(branch)}
    onChangeBase={(baseBranch) => commands.changeBranchBase(branch.id, baseBranch)}
    onRestack={restackUnavailableReason ? undefined : () => startBranchCommandPipeline('rebase')}
    {restackUnavailableReason}
  />
{/if}

{#if restackChildrenOpen}
  <RestackChildrenDialog
    bind:open={restackChildrenOpen}
    branchName={branch.branchName}
    afterRewrite={restackChildrenAfterRewrite}
    onPlan={() => commands.planRestackChildren(branch.id)}
    onRestack={queueRestackOfChildren}
  />
{/if}

<!-- There from the offer to the end of the push it starts: the dialog is
     what watches that push for the flow. -->
{#if newBranchOnTop.showsDialog}
  <PushParentFirstDialog
    flow={newBranchOnTop}
    branchName={branch.branchName}
    pushState={storePushState}
  />
{/if}

{#if showForcePushDialog}
  <AlertDialog.Root bind:open={showForcePushDialog}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>Force Push</AlertDialog.Title>
        <AlertDialog.Description>
          {resetToOriginTarget} has commits that would be lost. Do you want to force push? This will overwrite
          {resetToOriginTarget} with your local version.
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel>Cancel</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" onclick={confirmForcePush}>
          Force Push
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>
{/if}

{#if showResetToOriginDialog}
  <AlertDialog.Root bind:open={showResetToOriginDialog}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>Reset to Origin</AlertDialog.Title>
        <AlertDialog.Description>{resetToOriginDescription}</AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel>Cancel</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" onclick={confirmResetToOrigin}>
          Reset to Origin
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>
{/if}

<ConfirmDeleteDialog request={confirmDelete} onCancel={() => (confirmDelete = null)} />

<style>
  .branch-card {
    display: flex;
    flex-direction: column;
    min-width: 0;
    max-width: 100%;
    background-color: var(--bg-primary);
    border-radius: 8px;
    border: 1px solid var(--border-subtle);
  }

  .branch-card.deleting {
    opacity: 0.6;
  }

  /* Drag-and-drop highlight */
  .branch-card.drag-over {
    border-color: var(--note-color, var(--ui-accent));
    background-color: color-mix(in srgb, var(--note-color, var(--ui-accent)) 5%, var(--bg-primary));
  }

  /* Deleting overlay */
  .deleting-overlay {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 20px 16px;
    color: var(--text-muted);
    font-size: var(--size-sm);
  }

  /* Header */
  .card-header {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 12px;
    padding: 12px 16px;
    min-width: 0;
    border-bottom: 1px solid var(--border-subtle);
  }

  .header-actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    flex-wrap: wrap;
    gap: 4px;
    flex: 0 1 auto;
    min-width: 0;
    max-width: 100%;
    margin-left: auto;
  }

  .card-header :global(svg.header-icon) {
    flex-shrink: 0;
    stroke: var(--text-faint);
  }

  .card-header :global(svg.pr-status-merged) {
    stroke: var(--ui-success);
  }

  .card-header :global(svg.pr-status-conflict) {
    stroke: var(--ui-danger);
  }

  .card-header :global(svg.pr-status-checks-failing) {
    stroke: var(--ui-danger);
  }

  .card-header :global(svg.pr-status-draft) {
    stroke: var(--text-muted);
  }

  .card-header :global(svg.pr-status-clean) {
    stroke: var(--text-faint);
  }

  .card-header :global(svg.cloud-running) {
    stroke: var(--ui-accent);
  }

  .card-header :global(svg.cloud-starting) {
    stroke: var(--ui-info);
  }

  .card-header :global(svg.cloud-error) {
    stroke: var(--ui-danger);
  }

  .card-header :global(svg.cloud-inactive) {
    stroke: var(--text-muted);
  }

  :global(.branch-icon) {
    color: var(--branch-color);
    flex-shrink: 0;
  }

  /* Content */
  .card-content {
    --timeline-row-bleed: 16px;

    padding: 16px;
    min-width: 0;
    min-height: 80px;
  }

  .timeline-interior,
  .timeline-placeholder {
    min-width: 0;
  }

  .loading {
    display: flex;
    align-items: center;
    gap: 8px;
    color: var(--text-muted);
    font-size: var(--size-sm);
  }

  .error {
    display: flex;
    align-items: center;
    gap: 8px;
    color: var(--ui-danger);
    font-size: var(--size-sm);
  }

  /* Worktree error state */
  .worktree-error {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .worktree-error-message {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    color: var(--ui-danger);
    font-size: var(--size-sm);
    line-height: 1.4;
    min-width: 0;
  }

  .worktree-error-message :global(svg) {
    flex-shrink: 0;
    margin-top: 1px;
  }

  /* Footer right actions (PR and diff buttons) */
  .footer-right-actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    flex: 0 1 auto;
    flex-wrap: wrap;
    gap: 4px;
    min-width: 0;
    max-width: 100%;
  }

  .footer-right-actions :global(.inline-flex) {
    min-width: 0;
    max-width: 100%;
    flex: 0 1 auto;
  }

  .footer-right-actions :global([data-slot='button']) {
    min-width: 0;
    max-width: 100%;
    flex-shrink: 1;
  }

  /* Taller footer controls on a touch screen (as in BranchTimeline's
     footer-left-actions). */
  @media (pointer: coarse) {
    .footer-right-actions :global(button) {
      min-width: 36px;
      min-height: 36px;
    }
  }
</style>
