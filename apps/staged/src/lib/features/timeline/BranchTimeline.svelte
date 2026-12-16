<!--
  BranchTimeline.svelte - Renders the unified timeline for a branch

  Commits, notes, and reviews are merged by timestamp into a single linear list.
  Active pending items (running sessions, generating notes) appear near the bottom.
  Bottom git status rows appear below active and queued work.
  Failed sessions appear in chronological order with completed items.
-->
<script lang="ts">
  import { onDestroy } from 'svelte';
  import type { Snippet } from 'svelte';
  import { slide } from 'svelte/transition';
  import FileText from '@lucide/svelte/icons/file-text';
  import GitCommitVertical from '@lucide/svelte/icons/git-commit-vertical';
  import FileSearch from '@lucide/svelte/icons/file-search';
  import Plus from '@lucide/svelte/icons/plus';
  import MoreHorizontal from '@lucide/svelte/icons/more-horizontal';
  import PencilLine from '@lucide/svelte/icons/pencil-line';
  import ImagePlus from '@lucide/svelte/icons/image-plus';
  import type {
    BranchGitState,
    BranchTimeline as BranchTimelineData,
    DeferredPushName,
    HashtagItem,
    IndependentPhase,
    NoteSubtype,
    PipelineKind,
    UpstreamRelation,
  } from '../../types';
  import { noteChatState, type NoteChatState, type NoteClickInfo } from '../sessions/noteFreshness';
  import type { PendingAdd } from '../branches/timelineImages';
  import {
    deferredPushLabel,
    deferredPushWaitingMeta,
    type DeferredPushWaitingOn,
  } from '../branches/prButtonMenu';
  import TimelineRow from './TimelineRow.svelte';
  import TimelineContextMenu, {
    type TimelineContextMenuAction,
  } from './TimelineContextMenu.svelte';
  import { Button, buttonVariants } from '$lib/components/ui/button';
  import * as DropdownMenu from '$lib/components/ui/dropdown-menu';
  import type { TimelineItemType, TimelineBadge } from './TimelineRow.svelte';
  import { computeFooterOverflow, overflowedActions } from './footerOverflow';
  import { escapeHtml, hasHashtagTokens, renderHashtagTokens } from '../sessions/hashtagItems';
  import {
    formatRelativeTime,
    formatRelativeTimeSeconds,
    minuteNow,
  } from '../../shared/relativeTime.svelte';
  import {
    collectRunningSessionIds,
    createLiveSessionRows,
    fallbackHintForPendingType,
    type PendingHintItemType,
  } from './liveSessionHints';
  import { isEmptyFailedReview } from './reviewState';
  import { isSessionInFlight } from '../../shared/sessionStatus';
  import {
    formatNoteTimestamp,
    noteLastWrittenAt,
    noteReadState,
    type NoteReadState,
  } from '../notes/noteTimestamps';
  import { reviewBadges } from './reviewBadges';
  import { standaloneQueuedPullRowCopy } from './queuedPullRow';
  import {
    canStartQueuedSessionNow,
    queuedCommitKind,
    startInParallelOffer,
    type QueuedSessionKind,
    type StartInParallelOffer,
  } from './queuedSessionStart';
  import { agentState } from '../agents/agent.svelte';
  import { queuedLabel } from '../projects/projectTransfer';
  import { failedArtifactSubtitle } from './sessionFailureCopy';
  import {
    branchRowResumeOffer,
    noteRowPhase,
    type BranchRowResumeOffer,
    type SessionRowPhase,
  } from './sessionRowState';
  import {
    queuedCommitMeta,
    RETRY_INTEGRATION_LABEL,
    runningCommitMeta,
  } from './independentSessionCopy';
  import { isImplementingPhase } from '../../shared/independentPhase';
  import { parallelSlotFree, waitingOnBranchMeta } from '../branches/branchSessionQueue';
  import { springLoadTarget } from '../branches/springLoadTarget';
  import { disconnectedSessionsStore } from '../../stores/disconnectedSessions.svelte';
  import { disconnectedLabel } from '../../shared/disconnectedSession';
  import { resumeButtonLabel } from '../../shared/resumeLabel';
  import { stripXmlTags } from '../sessions/sessionModalHelpers';
  import { sessionRowTitle } from './sessionRowTitle';
  import { itemClickTarget } from './itemClickTarget';
  import { replyDraftPresence } from '../sessions/replyDrafts';
  import { useWorkspaceLayer } from '../layout/workspaceLayer';

  type PendingItem = {
    key: string;
    type: PendingHintItemType | 'queued-commit' | 'queued-note' | 'queued-review';
    title: string;
    secondaryMeta?: string;
    sessionId?: string;
    /** See `PendingSessionItem.independent`. */
    independent?: boolean;
  };

  interface Props {
    timeline: BranchTimelineData;
    /** Repo base directory — tool call paths within it are shown as relative in hints. */
    repoDir?: string | null;
    /**
     * Placeholder rows for items the user is adding directly: notes from
     * dropped text files, and dropped or picked images (with `imageId` once
     * stored).
     */
    pendingAdds?: PendingAdd[];
    /** Placeholder items for newly started sessions before timeline persistence catches up. */
    pendingItems?: PendingItem[];
    /** Session IDs that were just pruned from pendingItems because the real timeline item arrived. */
    prunedSessionIds?: Set<string>;
    /** Existing timeline rows currently being deleted (rendered in-place as deleting). */
    deletingItems?: { type: 'commit' | 'note' | 'review' | 'image'; id: string }[];
    onSessionClick?: (sessionId: string) => void;
    onResumeClick?: (sessionId: string) => void;
    onCommitClick?: (sha: string) => void;
    onNoteClick?: (note: NoteClickInfo) => void;
    onReviewClick?: (reviewId: string) => void;
    onImageClick?: (imageId: string) => void;
    onDeleteCommit?: (sha: string, sessionId?: string, opts?: { altKey: boolean }) => void;
    onDeletePendingCommit?: (commitId: string, sessionId?: string) => void;
    onDeleteNote?: (noteId: string, sessionId?: string, opts?: { altKey: boolean }) => void;
    /** Mark a note read or unread from its context menu. */
    onSetNoteRead?: (noteId: string, read: boolean) => void;
    onDeleteReview?: (reviewId: string, sessionId?: string, opts?: { altKey: boolean }) => void;
    onDeleteImage?: (imageId: string, opts?: { altKey: boolean }) => void;
    /** Start a specific queued session ahead of the branch queue. */
    onStartQueuedNow?: (sessionId: string) => void;
    /**
     * Turn a queued commit session into an independent one and start it now,
     * in a worktree of its own ("Start in parallel").
     */
    onStartQueuedInParallel?: (sessionId: string) => void;
    /** The branch is on a remote workstation, where no session runs in parallel. */
    remote?: boolean;
    onNewNote?: () => void;
    onNewCommit?: () => void;
    /** Alt-click skips the prompt dialog; the overflow menu item passes no event. */
    onNewReview?: (e?: MouseEvent) => void;
    /** Open the editor for a note the user writes themselves (no agent session). */
    onWriteNote?: () => void;
    /** Pick image files to add straight to the timeline. */
    onAddImage?: () => void;
    onPullOrigin?: () => void;
    onPushOrigin?: () => void;
    onRebaseBranch?: () => void;
    onForcePush?: () => void;
    onResetToOrigin?: () => void;
    onOpenForcePushSession?: () => void;
    forcePushingOrigin?: boolean;
    onOpenPushSession?: () => void;
    /** Cancel a push/force-push that is still waiting on the branch queue. */
    onCancelQueuedPush?: () => void;
    /** Cancel a pull that is still waiting on the branch queue. */
    onCancelQueuedPull?: () => void;
    /**
     * The branch's project is being transferred: queued sessions wait for
     * the transfer rather than the queue, and can't be started ahead of it.
     */
    transferring?: boolean;
    /** Clear the deferred push ("Push after current work") armed on the branch. */
    onCancelDeferredPush?: () => void;
    /** The deferred push armed on the branch, shown as a footer row. */
    deferredPush?: DeferredPushName | null;
    /** What the deferred push is waiting on, for the footer row's text. */
    deferredPushWaitingOn?: DeferredPushWaitingOn | null;
    /** Push is queued behind in-flight branch work. */
    pushQueuedOrigin?: boolean;
    /** Pull is queued behind in-flight branch work. */
    pullQueuedOrigin?: boolean;
    /**
     * True when the branch has queued or running sessions, so the backend will
     * queue a git action rather than run it now. Only loosens the clean-worktree
     * requirement on Pull — see `pullDisabledReason`.
     */
    branchSessionBusy?: boolean;
    /**
     * Why reset-to-origin can't run right now.
     *
     * Reset still executes immediately rather than queueing — it is validated
     * against a point-in-time preview — so unlike Rebase/Squash/Push/Pull it stays
     * disabled while the branch has sessions in flight.
     */
    immediateGitActionDisabledReason?: string | null;
    /**
     * Why push and force-push can't run right now.
     *
     * These queue on the branch session queue like Rebase/Squash, so in-flight
     * sessions are not a reason to disable them — only branch identity problems
     * are. Pull is queueable too, but computes its own reason from the git state.
     */
    queueableGitActionDisabledReason?: string | null;
    onViewWorktreeDiff?: () => void;
    onCommitWorktreeChanges?: () => void;
    onDiscardWorktreeChanges?: () => void;
    onNewSessionReferring?: (hashtagRef: string) => void;
    newSessionDisabled?: boolean;
    pullingOrigin?: boolean;
    pushingOrigin?: boolean;
    resettingToOrigin?: boolean;
    discardingWorktreeChanges?: boolean;
    /** Error message from a failed load/revalidation. */
    error?: string | null;
    /** When set, git-mutating row actions are disabled with this reason. */
    gitActionDisabledReason?: string | null;
    /** Callback to retry loading the timeline. */
    onRetry?: () => void;
    /** When set, a provisioning row is shown at the start of the timeline. */
    provisioningLabel?: string;
    /** Optional detail text for the provisioning row (e.g. git progress). */
    provisioningDetail?: string | null;
    /** Hashtag items for rendering #type:id badges in timeline titles. */
    hashtagItems?: HashtagItem[];
    footerActions?: Snippet;
  }

  let {
    timeline,
    repoDir,
    pendingAdds = [],
    pendingItems = [],
    prunedSessionIds = new Set(),
    deletingItems = [],
    onSessionClick,
    onResumeClick,
    onCommitClick,
    onNoteClick,
    onReviewClick,
    onImageClick,
    onDeleteCommit,
    onDeletePendingCommit,
    onDeleteNote,
    onSetNoteRead,
    onDeleteReview,
    onDeleteImage,
    onStartQueuedNow,
    onStartQueuedInParallel,
    remote = false,
    onNewNote,
    onNewCommit,
    onNewReview,
    onWriteNote,
    onAddImage,
    onPullOrigin,
    onPushOrigin,
    onRebaseBranch,
    onForcePush,
    onResetToOrigin,
    onOpenForcePushSession,
    forcePushingOrigin = false,
    onOpenPushSession,
    onCancelQueuedPush,
    onCancelQueuedPull,
    transferring = false,
    onCancelDeferredPush,
    deferredPush = null,
    deferredPushWaitingOn = null,
    pushQueuedOrigin = false,
    pullQueuedOrigin = false,
    branchSessionBusy = false,
    immediateGitActionDisabledReason,
    queueableGitActionDisabledReason,
    onViewWorktreeDiff,
    onCommitWorktreeChanges,
    onDiscardWorktreeChanges,
    onNewSessionReferring,
    newSessionDisabled = false,
    pullingOrigin = false,
    pushingOrigin = false,
    resettingToOrigin = false,
    discardingWorktreeChanges = false,
    error,
    gitActionDisabledReason,
    onRetry,
    provisioningLabel,
    hashtagItems = [],
    provisioningDetail,
    footerActions,
  }: Props = $props();

  // ── Suppress transitions when a pending item is replaced by a real one ──
  //
  // When a pending session placeholder is pruned because the real timeline
  // row arrived, the parent passes the pruned session IDs via the
  // prunedSessionIds prop.  Both the pending item removal and the real
  // timeline data arrive in the same synchronous block (inside loadTimeline),
  // so Svelte batches them into a single render cycle.
  //
  // We suppress the slide-in on the new real item and the slide-out on
  // the departing pending item so neither animates — the real row simply
  // replaces the placeholder in place.

  /**
   * Slide transition that skips animation when the given session ID is in the
   * pruned set — used for both the intro on the arriving real row and the outro
   * on the departing pending row so neither side animates during replacement.
   */
  function maybeSlide(node: Element, params: { sessionId?: string }) {
    if (params.sessionId && prunedSessionIds.has(params.sessionId)) {
      return { duration: 0 };
    }
    return slide(node, { duration: 200 });
  }

  /**
   * The same for an "adding..." image row: when it leaves because its image
   * is now on the timeline, the image row replaces it in place. Rows that go
   * for any other reason (a rejected image, a finished text drop) slide out.
   */
  function maybeSlideAdd(node: Element, params: { imageId?: string }) {
    if (params.imageId && timeline.images.some((image) => image.id === params.imageId)) {
      return { duration: 0 };
    }
    return slide(node, { duration: 200 });
  }

  // The hints and titles of the running rows, read from the session stream,
  // each row its own session's. The card stays mounted while home covers its
  // project (and while the workspace is parked under settings / the diff
  // view), where its sessions are let go of and the rows keep what they
  // showed.
  const layer = useWorkspaceLayer();
  const liveSessionRows = createLiveSessionRows({
    visible: () => layer.visible,
    displayRoots: () => repoDir,
  });

  // Unified timeline item for display
  type DisplayItem = {
    key: string;
    type: TimelineItemType;
    title: string;
    /** Pre-rendered HTML title with hashtag badges (set when title contains tokens). */
    titleHtml?: string;
    meta?: string;
    secondaryMeta?: string;
    tertiaryMeta?: string;
    deleting?: boolean;
    /** Set on session-backed artifact rows (commits, notes, reviews) only. */
    phase?: SessionRowPhase;
    /** Sort key in unix seconds. Commits pass their clamped `sortTimestamp`; displayed times come from `meta`. */
    timestamp: number;
    /** Position in git's topological order (0 = oldest). Tiebreaker for same-second timestamps. */
    order: number;
    sessionId?: string;
    commitSha?: string;
    commitId?: string;
    noteId?: string;
    noteTitle?: string;
    noteContent?: string;
    noteUpdatedAt?: number;
    noteSubtype?: NoteSubtype;
    chatState?: NoteChatState;
    /** Set on a completed note row: whether the user has opened it since it landed. */
    noteReadState?: NoteReadState;
    reviewId?: string;
    imageId?: string;
    imageFilename?: string;
    badges?: TimelineBadge[];
    onPull?: () => void;
    pullDisabledReason?: string;
    onPush?: () => void;
    pushDisabledReason?: string;
    onRebase?: () => void;
    rebaseDisabledReason?: string;
    onForcePush?: () => void;
    forcePushDisabledReason?: string;
    forcePushing?: boolean;
    onResetToOrigin?: () => void;
    resetToOriginDisabledReason?: string;
    resettingToOrigin?: boolean;
    pushing?: boolean;
    pushQueued?: boolean;
    /** A deferred push is armed; the push button cancels it. */
    pushDeferred?: boolean;
    forcePushQueued?: boolean;
    pullQueued?: boolean;
    onViewDiff?: () => void;
    onCommitChanges?: () => void;
    commitChangesDisabledReason?: string;
    onDiscardChanges?: () => void;
    discardChangesDisabledReason?: string;
    /** When set, delete button is shown but disabled with this tooltip. */
    deleteDisabledReason?: string;
    completionReason?: string | null;
    /** Set on the row of an independent commit session (see `IndependentPhase`). */
    independentPhase?: IndependentPhase | null;
    /**
     * Set on a queued commit row the timeline reported: what "Start in
     * parallel" asks about its session (see `startInParallelOffer`). A row
     * that is only this client's placeholder for a start has none.
     */
    queuedCommit?: {
      pipelineKind?: PipelineKind | null;
      resumesConversation?: boolean;
      sessionProvider?: string | null;
    };
    /**
     * The row's session is `disconnected`: a Blox session whose agent may
     * still be working on the workstation, with nothing in Staged attached.
     */
    disconnected?: boolean;
    rateLimitResetsAt?: string | null;
    rateLimitKind?: string | null;
    /** The session will resume by itself (`Session.willAutoResume`). */
    willAutoResume?: boolean;
    /** Hashtag reference token for context menu (e.g. "#commit:abc123"). */
    hashtagRef?: string;
    showConnector?: boolean;
    placement?: 'git-footer';
  };

  type CommitAnchor = {
    timestamp: number;
    order: number;
    shortSha?: string;
  };

  type TimelinePlacement = {
    timestamp: number;
    order: number;
    anchor?: CommitAnchor;
  };

  let runningSessionIds = $derived.by(() => collectRunningSessionIds(timeline, pendingItems));
  let runningSessionIdSet = $derived(new Set(runningSessionIds));

  // Only for a session the stream was asked for: a read of any other waits
  // on every session's changes (see `createLiveSessionRows`).
  function liveHintFor(sessionId: string | null | undefined): string | undefined {
    return sessionId && runningSessionIdSet.has(sessionId)
      ? liveSessionRows.hint(sessionId)
      : undefined;
  }

  function liveTitleFor(sessionId: string | null | undefined): string | undefined {
    return sessionId && runningSessionIdSet.has(sessionId)
      ? liveSessionRows.title(sessionId)
      : undefined;
  }

  /**
   * True when there is at least one non-queued active session in the branch's
   * own worktree (running in timeline or pending-but-not-queued). An
   * independent commit session that is implementing is not one: it works in
   * a side worktree of its own, so it is no reason to hold back a discard or
   * a Resume here.
   */
  let hasActiveSession = $derived.by(() => {
    for (const commit of timeline.commits) {
      if (commitSessionInBranchWorktree(commit)) return true;
    }
    for (const note of timeline.notes) {
      if (isSessionInFlight(note.sessionStatus)) return true;
    }
    for (const review of timeline.reviews) {
      if (isSessionInFlight(review.sessionStatus)) return true;
    }
    for (const item of pendingItems) {
      if (item.sessionId && !item.type.startsWith('queued-') && !item.independent) return true;
    }
    return false;
  });

  /**
   * Whether the branch has room for one more session implementing in
   * parallel: what "Start now" and Resume ask of an independent commit
   * session that has yet to implement its change.
   */
  let hasParallelSlot = $derived(
    parallelSlotFree(
      timeline,
      pendingItems.filter((item) => item.independent && item.type === 'pending-commit').length
    )
  );

  /** A git action of the branch's own is running, holding the worktree or the queue. */
  /** The meta on a queued row: what it is waiting for. */
  let queuedMeta = $derived(queuedLabel(transferring));

  let gitActionRunning = $derived(
    pushingOrigin ||
      forcePushingOrigin ||
      pullingOrigin ||
      resettingToOrigin ||
      discardingWorktreeChanges
  );

  /**
   * A commit session owns the worktree for writing. Covers running rebase and
   * squash pipelines too: each owns the pending-commit row it is rewriting.
   * An independent commit session that is implementing does not: its writes
   * are in a side worktree.
   *
   * Kept apart from `gitActionRunning` because the worktree status rows key
   * off commit sessions alone; "Start now" reads both — see
   * `canStartQueuedSessionNow`.
   */
  let hasActiveCommitSession = $derived.by(() => {
    for (const commit of timeline.commits) {
      if (commitSessionInBranchWorktree(commit)) return true;
    }
    for (const item of pendingItems) {
      if (item.type === 'pending-commit' && item.sessionId && !item.independent) return true;
    }
    return false;
  });

  /** Whether a commit row's session is at work in the branch's own worktree. */
  function commitSessionInBranchWorktree(commit: {
    sessionStatus: string | null;
    independentPhase?: IndependentPhase | null;
  }): boolean {
    return isSessionInFlight(commit.sessionStatus) && !isImplementingPhase(commit.independentPhase);
  }

  $effect(() => {
    liveSessionRows.sync(runningSessionIds);
  });

  onDestroy(() => {
    liveSessionRows.destroy();
  });

  /** Timestamp that sorts the git status rows below every timeline artifact. */
  const gitFooterTimestamp = Number.MAX_SAFE_INTEGER - 1000;

  function plural(count: number, noun: string): string {
    return `${count} ${noun}${count === 1 ? '' : 's'}`;
  }

  function worktreeSummary(state: BranchGitState): string {
    const parts: string[] = [];
    if (state.worktree.conflicted > 0) parts.push(plural(state.worktree.conflicted, 'conflict'));
    if (state.worktree.modified > 0) parts.push(`${state.worktree.modified} modified`);
    if (state.worktree.added > 0) parts.push(`${state.worktree.added} added`);
    if (state.worktree.deleted > 0) parts.push(`${state.worktree.deleted} deleted`);
    if (state.worktree.untracked > 0) parts.push(`${state.worktree.untracked} untracked`);
    return parts.join(', ');
  }

  function withDetail(title: string, detail: string): string {
    return detail ? `${title}: ${detail}` : title;
  }

  /**
   * Why Pull can't run right now.
   *
   * A dirty worktree only blocks the *immediate* pull: `git merge --ff-only`
   * needs a clean tree. When the branch is busy the pull queues instead, and the
   * dirt is almost always an agent's work in progress that its commit session
   * clears before the pull drains — so the requirement is dropped there rather
   * than disabling an action the backend would happily queue.
   *
   * `branchSessionBusy` is the frontend's read of that, and it can disagree with
   * the lock-held decision the backend makes on the click: on a timeline that
   * still shows a session which has just finished, the pull runs immediately
   * against the dirty worktree and fails with "Cannot pull with uncommitted
   * changes" rather than being disabled up front. That is the failure mode this
   * trade accepts; the reverse skew is covered by BranchCard folding in-flight
   * push/pull sessions (which have no timeline artifact) into the signal.
   *
   * Detached HEAD, the wrong branch, and a diverged upstream stay hard disables:
   * none of them resolve by waiting.
   */
  function pullDisabledReason(state: BranchGitState): string | undefined {
    if (pullingOrigin) return 'Pulling...';
    if (state.detachedHead) return 'Detached HEAD';
    if (!state.expectedBranchMatches) {
      return state.currentBranch ? `Checked out ${state.currentBranch}` : 'Wrong branch';
    }
    if (state.worktree.dirty && !branchSessionBusy) return 'Clean worktree required';
    if (state.upstream.relation !== 'originAhead') return 'Not fast-forwardable';
    return undefined;
  }

  function timelinePlacementAfter(
    commitAnchors: Map<string, CommitAnchor>,
    sha: string | null | undefined,
    fallbackTimestamp: number,
    fallbackOrder: number,
    offset = 0.25
  ): TimelinePlacement {
    const anchor = sha ? commitAnchors.get(sha) : undefined;
    if (!anchor) {
      return { timestamp: fallbackTimestamp, order: fallbackOrder };
    }
    return {
      timestamp: anchor.timestamp,
      order: anchor.order + offset,
      anchor,
    };
  }

  function gitStateRows(
    state: BranchGitState,
    commitAnchors: Map<string, CommitAnchor>
  ): DisplayItem[] {
    const rows: DisplayItem[] = [];
    const topTimestamp = 0;
    const bottomTimestamp = gitFooterTimestamp;
    const commitChangesDisabledReason = gitActionDisabledReason
      ? gitActionDisabledReason
      : newSessionDisabled
        ? 'Session in progress'
        : undefined;
    const discardChangesDisabledReason = discardingWorktreeChanges
      ? 'Discarding...'
      : gitActionDisabledReason
        ? gitActionDisabledReason
        : hasActiveSession
          ? 'Session in progress'
          : undefined;

    switch (state.upstream.relation) {
      case 'missing':
        break;
      case 'localAhead':
        {
          const placement = timelinePlacementAfter(
            commitAnchors,
            state.upstream.sha,
            topTimestamp,
            2
          );
          const summary = `is ${plural(state.upstream.ahead, 'commit')} behind`;
          const disabledReason =
            pushingOrigin || pushQueuedOrigin
              ? undefined // button stays clickable: it opens the session, or cancels the queued push
              : (queueableGitActionDisabledReason ?? undefined);
          rows.push({
            key: 'git-local-ahead',
            type: 'git-push',
            title: `origin ${summary}`,
            titleHtml: `<span class="git-ref-badge">origin</span> ${escapeHtml(summary)}`,
            meta: pushQueuedOrigin ? 'Push queued' : undefined,
            timestamp: placement.timestamp,
            order: placement.order,
            onPush: pushQueuedOrigin
              ? onCancelQueuedPush
              : pushingOrigin
                ? onOpenPushSession
                : disabledReason
                  ? undefined
                  : onPushOrigin,
            pushDisabledReason: disabledReason,
            pushing: pushingOrigin,
            pushQueued: pushQueuedOrigin,
          });
        }
        break;
      case 'originAhead': {
        // A queued pull keeps the button live so it can cancel the queued
        // session. If the relation moves off `originAhead` while the pull is
        // still queued, the standalone row below takes over.
        const disabledReason = pullQueuedOrigin ? undefined : pullDisabledReason(state);
        rows.push({
          key: 'git-origin-ahead',
          type: 'git-pull',
          title: `Origin has ${plural(state.upstream.behind, 'new commit')}`,
          meta: pullQueuedOrigin ? 'Pull queued' : undefined,
          timestamp: bottomTimestamp,
          order: 1,
          placement: 'git-footer',
          onPull: pullQueuedOrigin ? onCancelQueuedPull : disabledReason ? undefined : onPullOrigin,
          pullDisabledReason: disabledReason,
          pullQueued: pullQueuedOrigin,
        });
        break;
      }
      case 'diverged': {
        const placement = timelinePlacementAfter(
          commitAnchors,
          state.upstream.mergeBaseSha,
          topTimestamp,
          2
        );
        const behindCount = state.upstream.behind;
        const baseRefShort = state.base.ref.replace(/^origin\//, '') || state.base.ref;
        const upstreamBehindBase = state.upstream.behindBase;
        const baseSummary =
          upstreamBehindBase > 0
            ? ` and is ${plural(upstreamBehindBase, 'commit')} behind ${baseRefShort}`
            : '';
        const divergedTitle = `origin diverges here and has ${plural(behindCount, 'more commit')}${baseSummary}`;
        const divergedTitleHtml = `<span class="git-ref-badge">origin</span> diverges here and has ${escapeHtml(plural(behindCount, 'more commit'))}${escapeHtml(baseSummary)}`;
        const resetToOriginReason = resettingToOrigin
          ? 'Resetting...'
          : pushQueuedOrigin
            ? 'Push queued'
            : forcePushingOrigin
              ? 'Push in progress'
              : onResetToOrigin
                ? (immediateGitActionDisabledReason ?? undefined)
                : undefined;
        rows.push({
          key: 'git-diverged',
          type: 'git-merge-warning',
          title: divergedTitle,
          titleHtml: divergedTitleHtml,
          meta: pushQueuedOrigin ? 'Push queued' : undefined,
          timestamp: placement.timestamp,
          order: placement.order,
          onForcePush: pushQueuedOrigin
            ? onCancelQueuedPush
            : forcePushingOrigin
              ? onOpenForcePushSession
              : queueableGitActionDisabledReason
                ? undefined
                : onForcePush,
          forcePushDisabledReason:
            forcePushingOrigin || pushQueuedOrigin
              ? undefined
              : onForcePush
                ? (queueableGitActionDisabledReason ?? undefined)
                : undefined,
          forcePushing: forcePushingOrigin,
          forcePushQueued: pushQueuedOrigin,
          onResetToOrigin: resetToOriginReason ? undefined : onResetToOrigin,
          resetToOriginDisabledReason: resetToOriginReason,
          resettingToOrigin,
        });
        break;
      }
    }

    if (state.worktree.conflicted > 0 && !hasActiveCommitSession) {
      rows.push({
        key: 'git-conflicted',
        type: 'git-warning',
        title: withDetail('Merge conflicts in worktree', worktreeSummary(state)),
        timestamp: bottomTimestamp,
        order: 2,
        placement: 'git-footer',
      });
    } else if (state.worktree.dirty && !hasActiveCommitSession) {
      rows.push({
        key: 'git-dirty',
        type: 'git-diff',
        title: withDetail('Uncommitted changes', worktreeSummary(state)),
        timestamp: bottomTimestamp,
        order: 2,
        placement: 'git-footer',
        onViewDiff: onViewWorktreeDiff,
        onCommitChanges: commitChangesDisabledReason ? undefined : onCommitWorktreeChanges,
        commitChangesDisabledReason,
        onDiscardChanges: discardChangesDisabledReason ? undefined : onDiscardWorktreeChanges,
        discardChangesDisabledReason,
      });
    }

    return rows;
  }

  /**
   * Footer row for a queued pull the upstream rows above can no longer host.
   *
   * A pull is only startable while origin is ahead, so that row owns the badge
   * and the Cancel button — but the queued session outlives the relation it was
   * created in: whatever sits ahead of it in the branch queue can land a local
   * commit before the pull drains. This row takes over in the slot the
   * origin-ahead row occupied, so the queued pull stays visible and cancellable
   * instead of draining into a surprise `merge --ff-only` failure.
   */
  function queuedPullFooterRow(relation: UpstreamRelation | null): DisplayItem | null {
    const copy = standaloneQueuedPullRowCopy({ pullQueued: pullQueuedOrigin, relation });
    if (!copy) return null;
    return {
      key: 'git-queued-pull',
      type: 'git-pull',
      title: copy.title,
      meta: copy.meta,
      timestamp: gitFooterTimestamp,
      order: 1,
      placement: 'git-footer',
      onPull: onCancelQueuedPull,
      pullQueued: true,
    };
  }

  /**
   * The deferred push ("Push after current work") armed on the branch, as a
   * footer row below the git-state rows: it names the armed variant, says what
   * it waits for, and its button clears it. The row is the undo affordance,
   * which is why the plain deferred rows in the PR menu need no confirm.
   */
  function deferredPushFooterRow(): DisplayItem | null {
    if (!deferredPush) return null;
    return {
      key: 'git-deferred-push',
      type: 'git-push',
      title: deferredPushLabel(deferredPush),
      meta: deferredPushWaitingMeta(deferredPushWaitingOn),
      timestamp: gitFooterTimestamp,
      order: 2,
      placement: 'git-footer',
      onPush: onCancelDeferredPush,
      pushQueued: true,
      pushDeferred: true,
    };
  }

  // Merge commits, notes, and reviews into a single sorted list
  let items = $derived.by(() => {
    const nowMs = minuteNow.now();
    const all: DisplayItem[] = [];
    const commitAnchors = new Map<string, CommitAnchor>();
    const deletingCommitIds = new Set(
      deletingItems.filter((item) => item.type === 'commit').map((item) => item.id)
    );
    const deletingNoteIds = new Set(
      deletingItems.filter((item) => item.type === 'note').map((item) => item.id)
    );
    const deletingReviewIds = new Set(
      deletingItems.filter((item) => item.type === 'review').map((item) => item.id)
    );
    const deletingImageIds = new Set(
      deletingItems.filter((item) => item.type === 'image').map((item) => item.id)
    );

    for (const commit of timeline.commits) {
      const isPending = !commit.sha;
      const isRunning = isSessionInFlight(commit.sessionStatus);
      const isDisconnected = commit.sessionStatus === 'disconnected';
      const isQueued = commit.sessionStatus === 'queued';
      const isFailed = isPending && !isRunning && !isQueued && !!commit.sessionId;
      const isDeleting =
        (!!commit.id && deletingCommitIds.has(commit.id)) ||
        (!!commit.sha && deletingCommitIds.has(commit.sha));
      const liveHint = liveHintFor(commit.sessionId);

      let phase: SessionRowPhase;
      let type: TimelineItemType;
      let secondaryMeta: string | undefined;

      if (isFailed) {
        phase = 'failed';
        type = 'failed-commit';
        secondaryMeta = failedArtifactSubtitle(commit.completionReason, 'commit', {
          errorMessage: commit.sessionErrorMessage,
          rateLimitResetsAt: commit.rateLimitResetsAt,
          rateLimitKind: commit.rateLimitKind,
          independentPhase: commit.independentPhase,
          sessionStatus: commit.sessionStatus,
          pipelineKind: commit.pipelineKind,
        });
      } else if (isQueued) {
        phase = 'queued';
        type = 'queued-commit';
        // A transfer holds every queued row, whatever it would otherwise be
        // waiting for.
        secondaryMeta = transferring
          ? queuedMeta
          : (waitingOnBranchMeta(commit) ?? queuedCommitMeta(commit.independentPhase, queuedMeta));
      } else if (isPending || isRunning) {
        phase = 'running';
        type = 'pending-commit';
        secondaryMeta = isDisconnected
          ? disconnectedLabel(disconnectedSessionsStore.getReconcileState(commit.sessionId))
          : (liveHint ?? runningCommitMeta(commit.independentPhase, 'Generating commit'));
      } else {
        phase = 'done';
        type = 'commit';
        secondaryMeta = formatRelativeTimeSeconds(commit.timestamp, nowMs);
      }

      const showAuthor = type === 'commit' && !isDeleting && !!commit.author && !commit.isOwnCommit;
      const liveTitle = type === 'pending-commit' ? liveTitleFor(commit.sessionId) : undefined;

      all.push({
        key: commit.sha || `pending-${commit.sessionId || commit.timestamp}`,
        type,
        title: sessionRowTitle('commit', commit.subject, liveTitle),
        meta: isDeleting ? 'Deleting...' : secondaryMeta,
        secondaryMeta: isDeleting || isRunning ? undefined : commit.shortSha || undefined,
        tertiaryMeta: showAuthor ? commit.author : undefined,
        deleting: isDeleting,
        phase,
        timestamp: commit.sortTimestamp,
        order: commit.order,
        sessionId: commit.sessionId ?? undefined,
        commitSha: commit.sha || undefined,
        commitId: commit.id ?? undefined,
        deleteDisabledReason: isDeleting
          ? 'Deleting...'
          : type === 'commit'
            ? (gitActionDisabledReason ?? undefined)
            : undefined,
        completionReason: commit.completionReason,
        independentPhase: commit.independentPhase,
        queuedCommit:
          type === 'queued-commit'
            ? {
                pipelineKind: commit.pipelineKind,
                resumesConversation: commit.resumesConversation,
                sessionProvider: commit.sessionProvider,
              }
            : undefined,
        disconnected: type === 'pending-commit' && isDisconnected,
        rateLimitResetsAt: commit.rateLimitResetsAt,
        rateLimitKind: commit.rateLimitKind,
        willAutoResume: commit.willAutoResume,
        hashtagRef: type === 'commit' ? `#commit:${commit.sha}` : undefined,
      });

      if (type === 'commit' && commit.sha) {
        commitAnchors.set(commit.sha, {
          timestamp: commit.sortTimestamp,
          order: commit.order,
          shortSha: commit.shortSha || undefined,
        });
      }
    }

    for (const note of timeline.notes) {
      const phase = noteRowPhase(note);
      const isDisconnected = note.sessionStatus === 'disconnected';
      const isDeleting = deletingNoteIds.has(note.id);
      const liveHint = liveHintFor(note.sessionId);

      let type: TimelineItemType;
      let secondaryMeta: string | undefined;

      if (phase === 'failed') {
        type = 'failed-note';
        secondaryMeta = failedArtifactSubtitle(note.completionReason, 'note', {
          errorMessage: note.sessionErrorMessage,
          rateLimitResetsAt: note.rateLimitResetsAt,
          rateLimitKind: note.rateLimitKind,
          isPollingForNote: note.isPollingForNote,
        });
      } else if (phase === 'queued') {
        type = 'queued-note';
        secondaryMeta = queuedMeta;
      } else if (phase === 'running') {
        type = 'generating-note';
        secondaryMeta = isDisconnected
          ? disconnectedLabel(disconnectedSessionsStore.getReconcileState(note.sessionId))
          : (liveHint ?? 'Generating note');
      } else {
        type = 'note';
        secondaryMeta = formatNoteTimestamp(note, nowMs);
      }

      all.push({
        key: `note-${note.id}`,
        type,
        // Session labels can contain the full prompt, even when resuming a saved note.
        title: sessionRowTitle('note', note.title, undefined),
        secondaryMeta: isDeleting ? 'Deleting...' : secondaryMeta,
        deleting: isDeleting,
        phase,
        // Sort by when the content was last written, not queue time
        timestamp: Math.floor(noteLastWrittenAt(note) / 1000),
        order: 0,
        sessionId: note.sessionId ?? undefined,
        noteId: note.id,
        noteTitle: stripXmlTags(note.title),
        noteContent: note.content,
        noteUpdatedAt: note.updatedAt,
        noteSubtype: note.subtype,
        chatState: type === 'note' ? noteChatState(note) : 'none',
        noteReadState: type === 'note' ? (noteReadState(note) ?? undefined) : undefined,
        deleteDisabledReason: isDeleting ? 'Deleting...' : undefined,
        completionReason: note.completionReason,
        disconnected: type === 'generating-note' && isDisconnected,
        rateLimitResetsAt: note.rateLimitResetsAt,
        rateLimitKind: note.rateLimitKind,
        willAutoResume: note.willAutoResume,
        hashtagRef: type === 'note' ? `#note:${note.id}` : undefined,
      });
    }

    for (const review of timeline.reviews) {
      const totalCount = review.commentCount + review.annotationCount;
      const isRunning = isSessionInFlight(review.sessionStatus);
      const isDisconnected = review.sessionStatus === 'disconnected';
      const isQueued = review.sessionStatus === 'queued';
      const isFailed = isEmptyFailedReview({
        sessionStatus: review.sessionStatus,
        sessionId: review.sessionId,
        title: review.title,
        totalCount,
      });
      const isDeleting = deletingReviewIds.has(review.id);
      const liveHint = liveHintFor(review.sessionId);

      const badges = reviewBadges(review);

      let phase: SessionRowPhase;
      let type: TimelineItemType;
      let meta: string | undefined;

      if (isFailed) {
        phase = 'failed';
        type = 'failed-review';
        meta = failedArtifactSubtitle(review.completionReason, 'review', {
          errorMessage: review.sessionErrorMessage,
          rateLimitResetsAt: review.rateLimitResetsAt,
          rateLimitKind: review.rateLimitKind,
        });
      } else if (isQueued) {
        phase = 'queued';
        type = 'queued-review';
        meta = queuedMeta;
      } else if (isRunning) {
        phase = 'running';
        type = 'generating-review';
        meta = isDisconnected
          ? disconnectedLabel(disconnectedSessionsStore.getReconcileState(review.sessionId))
          : (liveHint ?? 'Generating review');
      } else {
        phase = 'done';
        type = 'review';
        meta = formatRelativeTime(review.completedAt ?? review.createdAt, nowMs);
      }

      const liveTitle = type === 'generating-review' ? liveTitleFor(review.sessionId) : undefined;

      all.push({
        key: `review-${review.id}`,
        type,
        title: sessionRowTitle('review', review.title, liveTitle),
        meta: isDeleting ? 'Deleting...' : meta,
        badges: badges.length > 0 ? badges : undefined,
        deleting: isDeleting,
        phase,
        // Use completedAt so completed reviews sort by completion time, not queue time
        timestamp: Math.floor((review.completedAt ?? review.createdAt) / 1000),
        order: 0,
        sessionId: review.sessionId ?? undefined,
        reviewId: review.id,
        deleteDisabledReason: isDeleting ? 'Deleting...' : undefined,
        completionReason: review.completionReason,
        disconnected: type === 'generating-review' && isDisconnected,
        rateLimitResetsAt: review.rateLimitResetsAt,
        rateLimitKind: review.rateLimitKind,
        willAutoResume: review.willAutoResume,
        hashtagRef: type === 'review' ? `#review:${review.id}` : undefined,
      });
    }

    for (const image of timeline.images) {
      const isDeleting = deletingImageIds.has(image.id);

      all.push({
        key: `image-${image.id}`,
        type: 'image' as TimelineItemType,
        title: image.filename,
        secondaryMeta: isDeleting ? 'Deleting...' : formatRelativeTime(image.createdAt, nowMs),
        deleting: isDeleting,
        timestamp: Math.floor(image.createdAt / 1000),
        order: 0,
        sessionId: image.sessionId ?? undefined,
        imageId: image.id,
        imageFilename: image.filename,
        deleteDisabledReason: isDeleting ? 'Deleting...' : undefined,
      });
    }

    if (timeline.gitState) {
      all.push(...gitStateRows(timeline.gitState, commitAnchors));
    }

    // Outside the git-state block: a queued pull has to stay cancellable even
    // when the timeline came back without a git state to hang it on.
    const queuedPull = queuedPullFooterRow(timeline.gitState?.upstream.relation ?? null);
    if (queuedPull) all.push(queuedPull);
    const deferredPushRow = deferredPushFooterRow();
    if (deferredPushRow) all.push(deferredPushRow);

    // Provisioning row appears at the very start of the timeline
    if (provisioningLabel) {
      all.unshift({
        key: 'provisioning',
        type: 'provisioning',
        title: provisioningLabel,
        secondaryMeta: provisioningDetail ?? undefined,
        timestamp: 0, // only one provisioning item exists, so order is irrelevant
        order: 0,
      });
    }

    // Render hashtag badges in titles that contain #type:id tokens
    if (hashtagItems.length > 0) {
      for (const item of all) {
        if (hasHashtagTokens(item.title)) {
          item.titleHtml = renderHashtagTokens(item.title, hashtagItems, { interactive: false });
        }
      }
    }

    // Sort by timestamp ascending; pending/generating items at bottom, queued after those
    all.sort((a, b) => {
      const isProvisioning = (item: DisplayItem) => item.type === 'provisioning';
      const isTransient = (item: DisplayItem) =>
        item.type === 'pending-commit' ||
        item.type === 'generating-note' ||
        item.type === 'generating-review';
      const isQueued = (item: DisplayItem) => item.type.startsWith('queued-');

      const aIsProvisioning = isProvisioning(a);
      const bIsProvisioning = isProvisioning(b);
      const aIsTransient = isTransient(a);
      const bIsTransient = isTransient(b);
      const aIsQueued = isQueued(a);
      const bIsQueued = isQueued(b);

      // Provisioning < Completed < Active < Queued
      const aOrder = aIsProvisioning ? -1 : aIsQueued ? 2 : aIsTransient ? 1 : 0;
      const bOrder = bIsProvisioning ? -1 : bIsQueued ? 2 : bIsTransient ? 1 : 0;
      if (aOrder !== bOrder) return aOrder - bOrder;
      if (a.timestamp !== b.timestamp) return a.timestamp - b.timestamp;
      return a.order - b.order;
    });

    // Only the latest (HEAD) commit can be deleted via git reset.
    let foundHead = false;
    for (let i = all.length - 1; i >= 0; i--) {
      if (all[i].type === 'commit') {
        if (!foundHead) {
          foundHead = true;
        } else {
          all[i].deleteDisabledReason = 'Only the latest commit can be deleted';
        }
      }
    }

    return all;
  });

  let normalItems = $derived(items.filter((item) => item.placement !== 'git-footer'));
  let gitFooterItems = $derived(items.filter((item) => item.placement === 'git-footer'));
  let timelineContextMenuActions = $derived.by(() => {
    const actions: TimelineContextMenuAction[] = [];
    for (const item of normalItems) {
      const action = contextMenuActionForItem(item);
      if (action) actions.push(action);
    }
    for (const item of gitFooterItems) {
      const action = contextMenuActionForItem(item);
      if (action) actions.push(action);
    }
    return actions;
  });
  let actionFooterVisible = $derived(
    !!onNewNote ||
      !!onNewCommit ||
      !!onNewReview ||
      !!onWriteNote ||
      !!onAddImage ||
      !!footerActions
  );

  /** True when the timeline has no content and action buttons should be enlarged. */
  let actionButtonsEnlarged = $derived(
    items.length === 0 && pendingAdds.length === 0 && pendingItems.length === 0
  );

  // The new-session buttons open their dialogs under a resting file drag
  // (shared/springLoad.ts), but not while they are enlarged. They sit inside
  // the branch card, which takes file drops itself, and on an empty timeline
  // they fill the footer row: that is where a file meant for the card comes to
  // rest, and a pause there would open a dialog and send the drop into a
  // new-session prompt instead of onto the timeline.
  let newSessionSpringLoadOff = $derived(newSessionDisabled || actionButtonsEnlarged);

  // ── Footer overflow ───────────────────────────────────────────────────
  //
  // The label tiers are container queries, but the `…` menu's content is
  // portaled outside the `timeline` container, so which items it lists has to
  // come from a measured width. See `footerOverflow.ts`.

  let timelineEl = $state<HTMLDivElement | null>(null);
  let timelineWidth = $state(0);

  $effect(() => {
    const el = timelineEl;
    if (!el) {
      timelineWidth = 0;
      return;
    }
    const observer = new ResizeObserver((entries) => {
      const entry = entries[entries.length - 1];
      // Entry sizes are in local CSS pixels, so an animating ancestor (card
      // expand, dialog zoom) can't report a transformed width.
      timelineWidth = entry.borderBoxSize?.[0]?.inlineSize ?? entry.contentRect.width;
    });
    observer.observe(el);
    return () => observer.disconnect();
  });

  let footerActionsAvailable = $derived({
    note: !!onNewNote,
    commit: !!onNewCommit,
    review: !!onNewReview,
  });
  // The enlarged empty-timeline state stacks full-width pills and hides the
  // right group, so it has room for all three regardless of card width.
  let footerOverflow = $derived(
    actionButtonsEnlarged
      ? computeFooterOverflow(0, footerActionsAvailable)
      : computeFooterOverflow(timelineWidth, footerActionsAvailable)
  );
  let overflowMenuActions = $derived(overflowedActions(footerOverflow, footerActionsAvailable));

  // ── Handlers ──────────────────────────────────────────────────────────

  /**
   * The row's click handler, or `undefined` when a click has nothing to open
   * (see `itemClickTarget`) or the host passed no handler for what it would
   * open. The row reads as clickable only when it gets one.
   */
  function itemClickHandler(item: DisplayItem): (() => void) | undefined {
    const target = itemClickTarget(item);
    if (!target) return undefined;
    switch (target.kind) {
      case 'commit':
        return onCommitClick && (() => onCommitClick(target.commitSha));
      case 'note':
        return (
          onNoteClick &&
          (() =>
            onNoteClick({
              noteId: target.noteId,
              title: item.noteTitle ?? '',
              content: item.noteContent ?? '',
              sessionId: item.sessionId,
              updatedAt: item.noteUpdatedAt,
              subtype: item.noteSubtype,
            }))
        );
      case 'review':
        return onReviewClick && (() => onReviewClick(target.reviewId));
      case 'image':
        return onImageClick && (() => onImageClick(target.imageId));
      // A queued, running or failed row opens its session, as its chat
      // button does.
      case 'session':
        return onSessionClick && (() => onSessionClick(target.sessionId));
    }
  }

  /**
   * What the row's resume button does, or null when it has none: Resume, or
   * for an independent commit session that has yet to land, "Retry
   * integration" (see `branchRowResumeOffer`).
   */
  function resumeOffer(item: DisplayItem): BranchRowResumeOffer | null {
    // Only artifact rows carry a phase; git, image and provisioning rows
    // have no session to resume.
    if (!item.phase || !onResumeClick) return null;
    return branchRowResumeOffer(
      {
        sessionId: item.sessionId,
        completionReason: item.completionReason,
        deleting: item.deleting,
        phase: item.phase,
        independentPhase: item.independentPhase,
      },
      { worktreeSessionRunning: hasActiveSession, parallelSlotFree: hasParallelSlot }
    );
  }

  function resumeLabel(item: DisplayItem): string {
    if (resumeOffer(item) === 'retry-integration') return RETRY_INTEGRATION_LABEL;
    return resumeButtonLabel(item.willAutoResume);
  }

  /** The kind a queued row would start as, or null when the row isn't queued. */
  function queuedKind(item: DisplayItem): QueuedSessionKind | null {
    if (item.type === 'queued-commit') return queuedCommitKind(item.independentPhase);
    if (item.type === 'queued-note') return 'note';
    if (item.type === 'queued-review') return 'review';
    return null;
  }

  function canStartNow(item: DisplayItem): boolean {
    const kind = queuedKind(item);
    if (!kind || !item.sessionId || item.deleting || !onStartQueuedNow) return false;
    // The worktree is on its way out (or not here yet) while the project
    // moves; the backend refuses the start, and the row goes on its own once
    // the transfer completes.
    if (transferring) return false;
    // A provisioning row means the branch has no worktree yet, so nothing on it
    // can start — see `canStartQueuedSessionNow`.
    return canStartQueuedSessionNow({
      kind,
      commitSessionRunning: hasActiveCommitSession,
      gitActionRunning,
      worktreeOperationRunning: resettingToOrigin || discardingWorktreeChanges,
      provisioning: !!provisioningLabel,
      parallelSlotFree: hasParallelSlot,
    });
  }

  /**
   * How "Start in parallel" appears on a row's menu, or null when it is not
   * on it. Withheld, like "Start now", from a row that is being deleted and
   * while the branch's project is transferred; the rest is
   * `startInParallelOffer`.
   */
  function startInParallel(item: DisplayItem): StartInParallelOffer | null {
    if (!item.queuedCommit || !item.sessionId || item.deleting) return null;
    if (!onStartQueuedInParallel || transferring) return null;
    return startInParallelOffer({
      independentPhase: item.independentPhase,
      ...item.queuedCommit,
      provisioning: !!provisioningLabel,
      parallelSlotFree: hasParallelSlot,
      remote,
      providers: agentState.providers,
      providersLoaded: agentState.loaded,
    });
  }

  function canSetNoteRead(item: DisplayItem): boolean {
    return !!item.noteReadState && !!item.noteId && !item.deleting && !!onSetNoteRead;
  }

  function hasContextMenuAction(item: DisplayItem): boolean {
    return (
      !!item.commitSha ||
      (!!item.hashtagRef && !!onNewSessionReferring) ||
      canStartNow(item) ||
      !!startInParallel(item) ||
      canSetNoteRead(item) ||
      isDeletable(item)
    );
  }

  function contextMenuActionForItem(item: DisplayItem): TimelineContextMenuAction | null {
    if (!hasContextMenuAction(item)) return null;
    const deleteDisabledReason = isDeletable(item) ? item.deleteDisabledReason : undefined;
    const parallelStart = startInParallel(item);

    return {
      key: item.key,
      commitSha: item.commitSha,
      hashtagRef: item.hashtagRef,
      onStartNow: canStartNow(item) ? () => onStartQueuedNow!(item.sessionId!) : undefined,
      startInParallel: parallelStart
        ? {
            onSelect: () => onStartQueuedInParallel!(item.sessionId!),
            unavailableReason: parallelStart.unavailableReason,
          }
        : undefined,
      onMarkRead:
        canSetNoteRead(item) && item.noteReadState === 'unread'
          ? () => onSetNoteRead!(item.noteId!, true)
          : undefined,
      onMarkUnread:
        canSetNoteRead(item) && item.noteReadState === 'read'
          ? () => onSetNoteRead!(item.noteId!, false)
          : undefined,
      onDelete:
        isDeletable(item) && !deleteDisabledReason
          ? (opts) => handleDeleteClick(item, opts)
          : undefined,
    };
  }

  function handleDeleteClick(item: DisplayItem, opts?: { altKey: boolean }) {
    if (item.type === 'commit' && item.commitSha && onDeleteCommit) {
      onDeleteCommit(item.commitSha, item.sessionId, opts);
    } else if (
      (item.type === 'failed-commit' ||
        item.type === 'pending-commit' ||
        item.type === 'queued-commit') &&
      item.commitId &&
      onDeletePendingCommit
    ) {
      onDeletePendingCommit(item.commitId, item.sessionId);
    } else if (
      (item.type === 'note' ||
        item.type === 'failed-note' ||
        item.type === 'generating-note' ||
        item.type === 'queued-note') &&
      item.noteId &&
      onDeleteNote
    ) {
      onDeleteNote(item.noteId, item.sessionId, opts);
    } else if (
      (item.type === 'review' ||
        item.type === 'failed-review' ||
        item.type === 'generating-review' ||
        item.type === 'queued-review') &&
      item.reviewId &&
      onDeleteReview
    ) {
      onDeleteReview(item.reviewId, item.sessionId, opts);
    } else if (item.type === 'image' && item.imageId && onDeleteImage) {
      onDeleteImage(item.imageId, opts);
    }
  }

  function isDeletable(item: DisplayItem): boolean {
    if (item.type === 'commit') return !!item.commitSha && !!onDeleteCommit;
    if (
      item.type === 'failed-commit' ||
      item.type === 'pending-commit' ||
      item.type === 'queued-commit'
    ) {
      return !!item.commitId && !!onDeletePendingCommit;
    }
    if (
      item.type === 'note' ||
      item.type === 'failed-note' ||
      item.type === 'generating-note' ||
      item.type === 'queued-note'
    ) {
      return !!item.noteId && !!onDeleteNote;
    }
    if (
      item.type === 'review' ||
      item.type === 'failed-review' ||
      item.type === 'generating-review' ||
      item.type === 'queued-review'
    ) {
      return !!item.reviewId && !!onDeleteReview;
    }
    if (item.type === 'image') return !!item.imageId && !!onDeleteImage;
    return false;
  }
</script>

{#if items.length === 0 && !actionFooterVisible && pendingAdds.length === 0 && pendingItems.length === 0}
  <p class="no-items">No commits or notes yet</p>
{:else}
  <!-- Unified timeline (vertical) -->
  <TimelineContextMenu actions={timelineContextMenuActions} {onNewSessionReferring}>
    <div class="timeline" bind:this={timelineEl}>
      {#each normalItems as item, index (item.key)}
        <div>
          <TimelineRow
            type={item.type}
            title={item.title}
            titleHtml={item.titleHtml}
            meta={item.meta}
            secondaryMeta={item.secondaryMeta}
            tertiaryMeta={item.tertiaryMeta}
            badges={item.badges}
            onPullClick={item.onPull}
            pullDisabledReason={item.pullDisabledReason}
            onPushClick={item.onPush}
            pushDisabledReason={item.pushDisabledReason}
            onRebaseClick={item.onRebase}
            rebaseDisabledReason={item.rebaseDisabledReason}
            onForcePushClick={item.onForcePush}
            forcePushDisabledReason={item.forcePushDisabledReason}
            forcePushing={item.forcePushing}
            onResetToOriginClick={item.onResetToOrigin}
            resetToOriginDisabledReason={item.resetToOriginDisabledReason}
            resettingToOrigin={item.resettingToOrigin}
            pushing={item.pushing}
            pushQueued={item.pushQueued}
            pushDeferred={item.pushDeferred}
            forcePushQueued={item.forcePushQueued}
            pullQueued={item.pullQueued}
            onViewDiffClick={item.onViewDiff}
            onCommitChangesClick={item.onCommitChanges}
            commitChangesDisabledReason={item.commitChangesDisabledReason}
            onDiscardChangesClick={item.onDiscardChanges}
            discardChangesDisabledReason={item.discardChangesDisabledReason}
            deleting={item.deleting}
            disconnected={item.disconnected}
            isLast={index === normalItems.length - 1 &&
              pendingAdds.length === 0 &&
              pendingItems.length === 0 &&
              gitFooterItems.length === 0 &&
              !error &&
              !actionFooterVisible}
            sessionId={item.sessionId}
            chatState={item.chatState}
            unread={item.noteReadState === 'unread'}
            hasDraft={item.type === 'note' && replyDraftPresence.has(item.sessionId)}
            deleteDisabledReason={isDeletable(item) ? item.deleteDisabledReason : undefined}
            contextMenuKey={hasContextMenuAction(item) ? item.key : undefined}
            showConnector={item.showConnector}
            {onSessionClick}
            onItemClick={itemClickHandler(item)}
            onDeleteClick={!isDeletable(item) || item.deleteDisabledReason
              ? undefined
              : (opts) => handleDeleteClick(item, opts)}
            onResumeClick={resumeOffer(item) ? () => onResumeClick!(item.sessionId!) : undefined}
            resumeLabel={resumeLabel(item)}
          />
        </div>
      {/each}
      {#each pendingAdds as add, index (add.key)}
        <div in:slide={{ duration: 200 }} out:maybeSlideAdd={{ imageId: add.imageId }}>
          <TimelineRow
            type={add.type}
            title={add.title}
            secondaryMeta="adding..."
            isLast={index === pendingAdds.length - 1 &&
              pendingItems.length === 0 &&
              gitFooterItems.length === 0 &&
              !error &&
              !actionFooterVisible}
          />
        </div>
      {/each}
      {#each pendingItems as item, index (item.key)}
        <div in:slide={{ duration: 200 }} out:maybeSlide={{ sessionId: item.sessionId }}>
          <TimelineRow
            type={item.type}
            title={item.title}
            titleHtml={hashtagItems.length > 0 && hasHashtagTokens(item.title)
              ? renderHashtagTokens(item.title, hashtagItems, { interactive: false })
              : undefined}
            secondaryMeta={item.sessionId
              ? (liveHintFor(item.sessionId) ??
                item.secondaryMeta ??
                fallbackHintForPendingType(item.type))
              : item.secondaryMeta}
            sessionId={item.sessionId}
            {onSessionClick}
            onItemClick={item.sessionId && onSessionClick
              ? () => onSessionClick(item.sessionId!)
              : undefined}
            isLast={index === pendingItems.length - 1 &&
              gitFooterItems.length === 0 &&
              !error &&
              !actionFooterVisible}
          />
        </div>
      {/each}
      {#each gitFooterItems as item, index (item.key)}
        <div>
          <TimelineRow
            type={item.type}
            title={item.title}
            titleHtml={item.titleHtml}
            meta={item.meta}
            secondaryMeta={item.secondaryMeta}
            tertiaryMeta={item.tertiaryMeta}
            badges={item.badges}
            onPullClick={item.onPull}
            pullDisabledReason={item.pullDisabledReason}
            onPushClick={item.onPush}
            pushDisabledReason={item.pushDisabledReason}
            onRebaseClick={item.onRebase}
            rebaseDisabledReason={item.rebaseDisabledReason}
            onForcePushClick={item.onForcePush}
            forcePushDisabledReason={item.forcePushDisabledReason}
            forcePushing={item.forcePushing}
            onResetToOriginClick={item.onResetToOrigin}
            resetToOriginDisabledReason={item.resetToOriginDisabledReason}
            resettingToOrigin={item.resettingToOrigin}
            pushing={item.pushing}
            pushQueued={item.pushQueued}
            pushDeferred={item.pushDeferred}
            forcePushQueued={item.forcePushQueued}
            pullQueued={item.pullQueued}
            onViewDiffClick={item.onViewDiff}
            onCommitChangesClick={item.onCommitChanges}
            commitChangesDisabledReason={item.commitChangesDisabledReason}
            onDiscardChangesClick={item.onDiscardChanges}
            discardChangesDisabledReason={item.discardChangesDisabledReason}
            deleting={item.deleting}
            isLast={index === gitFooterItems.length - 1 && !error}
            sessionId={item.sessionId}
            deleteDisabledReason={isDeletable(item) ? item.deleteDisabledReason : undefined}
            contextMenuKey={hasContextMenuAction(item) ? item.key : undefined}
            showConnector={item.showConnector}
            {onSessionClick}
            onItemClick={itemClickHandler(item)}
            onDeleteClick={!isDeletable(item) || item.deleteDisabledReason
              ? undefined
              : (opts) => handleDeleteClick(item, opts)}
            onResumeClick={resumeOffer(item) ? () => onResumeClick!(item.sessionId!) : undefined}
            resumeLabel={resumeLabel(item)}
          />
        </div>
      {/each}
      {#if error}
        <div>
          <TimelineRow
            type="load-error"
            title="Failed to load commits"
            secondaryMeta={error}
            isLast={!actionFooterVisible}
            onRetryClick={onRetry}
          />
        </div>
      {/if}
      {#if actionFooterVisible}
        <div class="footer-row" class:footer-row-enlarged={actionButtonsEnlarged}>
          <div
            class="footer-left-actions"
            class:footer-left-actions-enlarged={actionButtonsEnlarged}
          >
            {#if onNewNote && !footerOverflow.note}
              <span
                class={[
                  'spring-load-note',
                  actionButtonsEnlarged ? 'inline-flex flex-1' : 'inline-flex',
                ]}
                use:springLoadTarget={{
                  open: () => onNewNote?.(),
                  disabled: newSessionSpringLoadOff,
                }}
              >
                <Button
                  variant="ghost"
                  onclick={onNewNote}
                  disabled={newSessionDisabled}
                  aria-label="New note"
                  class={[
                    'inline-flex items-center font-medium transition-[color,background-color,border-color,box-shadow,opacity] duration-300 disabled:opacity-30 disabled:cursor-not-allowed',
                    '[&_svg]:transition-colors [&_svg]:duration-300',
                    actionButtonsEnlarged
                      ? 'flex-1 justify-center gap-2 px-1.5 py-2.5 h-auto rounded-lg border border-solid border-transparent bg-[var(--bg-elevated)] text-sm hover:not-disabled:bg-[var(--note-bg)] hover:not-disabled:text-[var(--note-color)] [&_svg]:!size-[18px] [&_svg]:text-[var(--note-color)]'
                      : 'gap-[5px] px-2.5 h-8 rounded-md border border-dashed border-[var(--border-subtle)] bg-transparent text-xs hover:not-disabled:border-[var(--note-color)] hover:not-disabled:bg-[var(--note-bg)] hover:not-disabled:text-[var(--note-color)] [&_svg]:!size-[13px] [&_svg]:text-[var(--note-color)] @max-[480px]/timeline:gap-0.5 @max-[480px]/timeline:px-1.5',
                  ]}
                >
                  <FileText
                    class={actionButtonsEnlarged
                      ? ''
                      : '@max-3xl/timeline:hidden @max-[480px]/timeline:inline-block'}
                    size={18}
                  />
                  <Plus
                    class={actionButtonsEnlarged
                      ? 'hidden'
                      : 'hidden @max-3xl/timeline:inline-block @max-[480px]/timeline:!size-[10px]'}
                    size={18}
                  />
                  <span class={!actionButtonsEnlarged ? '@max-3xl/timeline:hidden' : ''}
                    >New note</span
                  >
                  <span
                    class={[
                      'hidden',
                      !actionButtonsEnlarged &&
                        '@max-3xl/timeline:inline @max-[480px]/timeline:hidden',
                    ]}>Note</span
                  >
                </Button>
              </span>
            {/if}
            {#if onNewCommit && !footerOverflow.commit}
              <span
                class={[
                  'spring-load-commit',
                  actionButtonsEnlarged ? 'inline-flex flex-1' : 'inline-flex',
                ]}
                use:springLoadTarget={{
                  open: () => onNewCommit?.(),
                  disabled: newSessionSpringLoadOff,
                }}
              >
                <Button
                  variant="ghost"
                  onclick={onNewCommit}
                  disabled={newSessionDisabled}
                  aria-label="New commit"
                  class={[
                    'inline-flex items-center font-medium transition-[color,background-color,border-color,box-shadow,opacity] duration-300 disabled:opacity-30 disabled:cursor-not-allowed',
                    '[&_svg]:transition-colors [&_svg]:duration-300',
                    actionButtonsEnlarged
                      ? 'flex-1 justify-center gap-2 px-1.5 py-2.5 h-auto rounded-lg border border-solid border-transparent bg-[var(--bg-elevated)] text-sm hover:not-disabled:bg-[var(--commit-bg)] hover:not-disabled:text-[var(--commit-color)] [&_svg]:!size-[18px] [&_svg]:text-[var(--commit-color)]'
                      : 'gap-[5px] px-2.5 h-8 rounded-md border border-dashed border-[var(--border-subtle)] bg-transparent text-xs hover:not-disabled:border-[var(--commit-color)] hover:not-disabled:bg-[var(--commit-bg)] hover:not-disabled:text-[var(--commit-color)] [&_svg]:!size-[13px] [&_svg]:text-[var(--commit-color)] @max-[480px]/timeline:gap-0.5 @max-[480px]/timeline:px-1.5',
                  ]}
                >
                  <GitCommitVertical
                    class={actionButtonsEnlarged
                      ? ''
                      : '@max-3xl/timeline:hidden @max-[480px]/timeline:inline-block'}
                    size={18}
                  />
                  <Plus
                    class={actionButtonsEnlarged
                      ? 'hidden'
                      : 'hidden @max-3xl/timeline:inline-block @max-[480px]/timeline:!size-[10px]'}
                    size={18}
                  />
                  <span class={!actionButtonsEnlarged ? '@max-3xl/timeline:hidden' : ''}
                    >New commit</span
                  >
                  <span
                    class={[
                      'hidden',
                      !actionButtonsEnlarged &&
                        '@max-3xl/timeline:inline @max-[480px]/timeline:hidden',
                    ]}>Commit</span
                  >
                </Button>
              </span>
            {/if}
            {#if onNewReview && !footerOverflow.review}
              <span
                class={[
                  'spring-load-review',
                  actionButtonsEnlarged ? 'inline-flex flex-1' : 'inline-flex',
                ]}
                use:springLoadTarget={{
                  open: () => onNewReview?.(),
                  disabled: newSessionSpringLoadOff,
                }}
              >
                <Button
                  variant="ghost"
                  onclick={(e) => onNewReview?.(e)}
                  disabled={newSessionDisabled}
                  aria-label="New code review"
                  class={[
                    'inline-flex items-center font-medium transition-[color,background-color,border-color,box-shadow,opacity] duration-300 disabled:opacity-30 disabled:cursor-not-allowed',
                    '[&_svg]:transition-colors [&_svg]:duration-300',
                    actionButtonsEnlarged
                      ? 'flex-1 justify-center gap-2 px-1.5 py-2.5 h-auto rounded-lg border border-solid border-transparent bg-[var(--bg-elevated)] text-sm hover:not-disabled:bg-[var(--review-bg)] hover:not-disabled:text-[var(--review-color)] [&_svg]:!size-[18px] [&_svg]:text-[var(--review-color)]'
                      : 'gap-[5px] px-2.5 h-8 rounded-md border border-dashed border-[var(--border-subtle)] bg-transparent text-xs hover:not-disabled:border-[var(--review-color)] hover:not-disabled:bg-[var(--review-bg)] hover:not-disabled:text-[var(--review-color)] [&_svg]:!size-[13px] [&_svg]:text-[var(--review-color)] @max-[480px]/timeline:gap-0.5 @max-[480px]/timeline:px-1.5',
                  ]}
                >
                  <FileSearch
                    class={actionButtonsEnlarged
                      ? ''
                      : '@max-3xl/timeline:hidden @max-[480px]/timeline:inline-block'}
                    size={18}
                  />
                  <Plus
                    class={actionButtonsEnlarged
                      ? 'hidden'
                      : 'hidden @max-3xl/timeline:inline-block @max-[480px]/timeline:!size-[10px]'}
                    size={18}
                  />
                  <span class={!actionButtonsEnlarged ? '@max-3xl/timeline:hidden' : ''}
                    >New code review</span
                  >
                  <span
                    class={[
                      'hidden',
                      !actionButtonsEnlarged &&
                        '@max-3xl/timeline:inline @max-[480px]/timeline:hidden',
                    ]}>Review</span
                  >
                </Button>
              </span>
            {/if}
            <!-- The menu is the only way to reach an overflowed button, so it
                 renders whenever something overflowed — not just when there is
                 a manual action to hang off it. -->
            {#if onWriteNote || onAddImage || overflowMenuActions.length > 0}
              <DropdownMenu.Root>
                <DropdownMenu.Trigger
                  class={buttonVariants({ variant: 'outline', size: 'icon-sm' })}
                  aria-label="More timeline actions"
                  title="More actions"
                >
                  <MoreHorizontal size={16} />
                </DropdownMenu.Trigger>
                <DropdownMenu.Content align="start" sideOffset={4} class="min-w-[180px]">
                  <!-- Overflowed buttons lead, in their footer order, so the menu
                       reads as a continuation of the button row; the manual
                       "Write note" and "Add image" actions sit below them. -->
                  {#each overflowMenuActions as action (action)}
                    {#if action === 'note'}
                      <DropdownMenu.Item
                        disabled={newSessionDisabled}
                        onSelect={() => onNewNote?.()}
                      >
                        <FileText size={14} /> New note
                      </DropdownMenu.Item>
                    {:else if action === 'commit'}
                      <DropdownMenu.Item
                        disabled={newSessionDisabled}
                        onSelect={() => onNewCommit?.()}
                      >
                        <GitCommitVertical size={14} /> New commit
                      </DropdownMenu.Item>
                    {:else}
                      <!-- No MouseEvent here, so the alt-click shortcut that skips
                           the prompt dialog is only on the visible button. -->
                      <DropdownMenu.Item
                        disabled={newSessionDisabled}
                        onSelect={() => onNewReview?.()}
                      >
                        <FileSearch size={14} /> New code review
                      </DropdownMenu.Item>
                    {/if}
                  {/each}
                  {#if (onWriteNote || onAddImage) && overflowMenuActions.length > 0}
                    <DropdownMenu.Separator />
                  {/if}
                  {#if onWriteNote}
                    <DropdownMenu.Item onSelect={() => onWriteNote?.()}>
                      <PencilLine size={14} /> Write note
                    </DropdownMenu.Item>
                  {/if}
                  {#if onAddImage}
                    <!-- Called straight from the select so the picker opens
                         inside the tap, as iOS requires. -->
                    <DropdownMenu.Item onSelect={() => onAddImage?.()}>
                      <ImagePlus size={14} /> Add image
                    </DropdownMenu.Item>
                  {/if}
                </DropdownMenu.Content>
              </DropdownMenu.Root>
            {/if}
          </div>
          {#if footerActions && !actionButtonsEnlarged}
            {@render footerActions()}
          {/if}
        </div>
      {/if}
    </div>
  </TimelineContextMenu>
{/if}

<style>
  /* ── Timeline ────────────────────────────────────────────────────────── */

  .timeline {
    display: flex;
    flex-direction: column;
    container-type: inline-size;
    container-name: timeline;
  }

  .no-items {
    margin: 0;
    padding: 8px 0;
    font-size: var(--size-sm);
    color: var(--text-muted);
    font-style: italic;
    text-align: center;
  }

  /* ── Footer row with inline add buttons ─────────────────────────────── */

  .footer-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 6px;
    padding: 6px var(--timeline-row-padding-inline, 12px);
    margin: 0 calc(-1 * var(--timeline-row-bleed, 16px));
    min-width: 0;
    position: relative;
    z-index: 1;
    transition:
      gap 0.3s ease,
      padding 0.3s ease,
      margin 0.3s ease;
  }

  .footer-row-enlarged {
    gap: 10px;
    padding: 4px 0;
    margin: 0;
  }

  .footer-left-actions {
    display: flex;
    align-items: center;
    flex: 1 1 auto;
    flex-wrap: wrap;
    gap: 6px;
    min-width: 0;
    transition: gap 0.3s ease;
  }

  .footer-left-actions > span {
    min-width: 0;
    flex-shrink: 1;
  }

  .footer-left-actions :global([data-slot='button']) {
    min-width: 0;
    max-width: 100%;
    flex-shrink: 1;
  }

  .footer-left-actions-enlarged {
    gap: 10px;
    flex: 1;
  }

  /* A file drag from the OS that rests on a new-session button opens its
     dialog, which takes the drop (shared/springLoad.ts), except while the
     buttons are enlarged (newSessionSpringLoadOff). The wrapper carries
     the attribute, set from script, and the button takes the look of its own
     hover plus a ring, blinked off and on before the dialog opens. */
  .spring-load-note {
    --spring-load-color: var(--note-color);
    --spring-load-bg: var(--note-bg);
  }

  .spring-load-commit {
    --spring-load-color: var(--commit-color);
    --spring-load-bg: var(--commit-bg);
  }

  .spring-load-review {
    --spring-load-color: var(--review-color);
    --spring-load-bg: var(--review-bg);
  }

  .footer-left-actions > :global(span[data-spring-loaded='on'] [data-slot='button']) {
    border-color: var(--spring-load-color);
    background-color: var(--spring-load-bg);
    color: var(--spring-load-color);
    box-shadow: 0 0 0 1px var(--spring-load-color);
  }

  /* Taller footer controls on a touch screen rather than `touch-hit` areas,
     which would spill onto the last timeline row above. */
  @media (pointer: coarse) {
    .footer-left-actions :global(button) {
      min-width: 36px;
      min-height: 36px;
    }
  }
</style>
