<!--
  TimelineRow.svelte - Renders a single timeline item (commit, note, or review)

  Icon + title + meta. Compact. The whole row is clickable to view the item.
  Hover reveals session and delete actions on the right; a note's chat button
  stays visible while its chat has replies since the note. An unread note
  carries a dot on its icon, and a note whose chat holds an unsent reply
  draft a pencil on the opposite corner.
-->
<script lang="ts">
  import GitCommitVertical from '@lucide/svelte/icons/git-commit-vertical';
  import FileDiff from '@lucide/svelte/icons/file-diff';
  import FileText from '@lucide/svelte/icons/file-text';
  import FileSearch from '@lucide/svelte/icons/file-search';
  import ImageLucide from '@lucide/svelte/icons/image';
  import MessageSquare from '@lucide/svelte/icons/message-square';
  import MessageSquareText from '@lucide/svelte/icons/message-square-text';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import AlertTriangle from '@lucide/svelte/icons/alert-triangle';
  import Clock from '@lucide/svelte/icons/clock';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import Hourglass from '@lucide/svelte/icons/hourglass';
  import GitMerge from '@lucide/svelte/icons/git-merge';
  import ChevronsDown from '@lucide/svelte/icons/chevrons-down';
  import CloudOff from '@lucide/svelte/icons/cloud-off';
  import PencilLine from '@lucide/svelte/icons/pencil-line';
  import Spinner from '../../shared/Spinner.svelte';
  import ChildSessionBadge from './ChildSessionBadge.svelte';
  import type { ChildSessionBadgeProps } from './childSessionBadges';
  import { Button } from '$lib/components/ui/button';
  import type { NoteChatState } from '../sessions/noteFreshness';

  export type TimelineItemType =
    | 'commit'
    | 'pending-commit'
    | 'queued-commit'
    | 'failed-commit'
    | 'note'
    | 'generating-note'
    | 'queued-note'
    | 'waiting-note'
    | 'failed-note'
    | 'review'
    | 'generating-review'
    | 'queued-review'
    | 'failed-review'
    | 'image'
    | 'pending-image'
    | 'git-info'
    | 'git-warning'
    | 'git-merge'
    | 'git-merge-warning'
    | 'git-pull'
    | 'git-push'
    | 'git-diff'
    | 'provisioning'
    | 'load-error';

  export type TimelineBadge = {
    icon: 'comment' | 'warning';
    count: number;
  };

  interface Props {
    type: TimelineItemType;
    title: string;
    /** Pre-rendered HTML title with hashtag badges. When set, takes precedence over `title`. */
    titleHtml?: string;
    meta?: string;
    secondaryMeta?: string;
    /** Tertiary metadata shown after the secondary meta (e.g. commit author). */
    tertiaryMeta?: string;
    badges?: TimelineBadge[];
    /**
     * In-flight repo sessions this row's session spawned. Rendered after
     * `secondaryMeta`, which a running row leaves empty for them and a
     * finished row uses to say what they are to it — distinct from `badges`,
     * which counts comments/warnings on a finished artifact.
     */
    childSessionBadges?: ChildSessionBadgeProps[];
    /** Opens a child's chat; receives the child's session id. */
    onChildSessionClick?: (sessionId: string) => void;
    deleting?: boolean;
    /**
     * A pending row whose session is `disconnected`: its agent may still be
     * working on the Blox workstation, but nothing is streaming, so it shows
     * a cloud-off icon instead of the spinner.
     */
    disconnected?: boolean;
    isLast?: boolean;
    sessionId?: string;
    /** Whether a note's chat has read or unread replies since the note. */
    chatState?: NoteChatState;
    /** The note landed and the user hasn't opened it since (see `isNoteUnread`). */
    unread?: boolean;
    /** The note's chat has an unsent reply draft (see `replyDraftPresence`). */
    hasDraft?: boolean;
    onItemClick?: () => void;
    onSessionClick?: (sessionId: string) => void;
    onDeleteClick?: (opts?: { altKey: boolean }) => void;
    /** When set, the delete button is shown but disabled with this tooltip. */
    deleteDisabledReason?: string;
    onRetryClick?: () => void;
    onResumeClick?: () => void;
    resumeLabel?: string;
    onPullClick?: () => void;
    pullDisabledReason?: string;
    onPushClick?: () => void;
    pushDisabledReason?: string;
    onRebaseClick?: () => void;
    rebaseDisabledReason?: string;
    onForcePushClick?: () => void;
    forcePushDisabledReason?: string;
    forcePushing?: boolean;
    onResetToOriginClick?: () => void;
    resetToOriginDisabledReason?: string;
    resettingToOrigin?: boolean;
    pushing?: boolean;
    /** Push is waiting on the branch queue, so its button cancels instead. */
    pushQueued?: boolean;
    /** A deferred push is armed (set with `pushQueued`); the button cancels it. */
    pushDeferred?: boolean;
    /** Force push is waiting on the branch queue, so its button cancels instead. */
    forcePushQueued?: boolean;
    /** Pull is waiting on the branch queue, so its button cancels instead. */
    pullQueued?: boolean;
    onViewDiffClick?: () => void;
    onCommitChangesClick?: () => void;
    commitChangesDisabledReason?: string;
    onDiscardChangesClick?: () => void;
    discardChangesDisabledReason?: string;
    showConnector?: boolean;
    /** Key used by the parent timeline context menu to look up row actions. */
    contextMenuKey?: string;
  }

  let {
    type,
    title,
    titleHtml,
    meta,
    secondaryMeta,
    tertiaryMeta,
    badges,
    childSessionBadges,
    onChildSessionClick,
    deleting = false,
    disconnected = false,
    isLast = false,
    sessionId,
    chatState = 'none',
    unread = false,
    hasDraft = false,
    onItemClick,
    onSessionClick,
    onDeleteClick,
    deleteDisabledReason,
    onRetryClick,
    onResumeClick,
    resumeLabel = 'Resume',
    onPullClick,
    pullDisabledReason,
    onPushClick,
    pushDisabledReason,
    onRebaseClick,
    rebaseDisabledReason,
    onForcePushClick,
    forcePushDisabledReason,
    forcePushing = false,
    onResetToOriginClick,
    resetToOriginDisabledReason,
    resettingToOrigin = false,
    pushing = false,
    pushQueued = false,
    pushDeferred = false,
    forcePushQueued = false,
    pullQueued = false,
    onViewDiffClick,
    onCommitChangesClick,
    commitChangesDisabledReason,
    onDiscardChangesClick,
    discardChangesDisabledReason,
    showConnector = true,
    contextMenuKey,
  }: Props = $props();

  let isNote = $derived(
    type === 'note' ||
      type === 'generating-note' ||
      type === 'queued-note' ||
      type === 'waiting-note' ||
      type === 'failed-note'
  );
  // A project session that ended its turn to wait on repo sessions before it
  // wrote its note. Nothing is running in it and nothing failed: it is not
  // pending (no spinner, no dimming) and there is no note to open yet.
  let isWaiting = $derived(type === 'waiting-note');
  let isReview = $derived(
    type === 'review' ||
      type === 'generating-review' ||
      type === 'queued-review' ||
      type === 'failed-review'
  );
  let isImage = $derived(type === 'image' || type === 'pending-image');
  let isGitState = $derived(
    type === 'git-info' ||
      type === 'git-warning' ||
      type === 'git-merge' ||
      type === 'git-merge-warning' ||
      type === 'git-pull' ||
      type === 'git-push' ||
      type === 'git-diff'
  );
  let isQueued = $derived(
    type === 'queued-commit' || type === 'queued-note' || type === 'queued-review'
  );
  let isPending = $derived(
    deleting ||
      isQueued ||
      type === 'pending-commit' ||
      type === 'generating-note' ||
      type === 'generating-review' ||
      type === 'pending-image' ||
      type === 'provisioning'
  );
  let isFailed = $derived(
    !deleting &&
      (type === 'failed-commit' ||
        type === 'failed-note' ||
        type === 'failed-review' ||
        type === 'load-error')
  );
  // The parent decides what a click opens by passing `onItemClick` or not: a
  // queued, running or failed row opens its session's chat. Only a row on its
  // way out ignores the handler.
  let isClickable = $derived(!!onItemClick && !deleting);
  let hasSession = $derived(!!sessionId && !deleting);
  let sessionTitle = $derived(
    chatState === 'unread'
      ? 'View chat — unread replies'
      : chatState === 'read'
        ? 'View chat — replies since this note'
        : 'View session'
  );
  let pullTitle = $derived(pullDisabledReason ?? (pullQueued ? 'Cancel queued pull' : 'Pull'));
  let pushTitle = $derived(
    pushDisabledReason ??
      (pushDeferred
        ? 'Cancel deferred push'
        : pushQueued
          ? 'Cancel queued push'
          : pushing
            ? 'View push session'
            : 'Push')
  );
  let forcePushTitle = $derived(
    forcePushDisabledReason ??
      (forcePushQueued
        ? 'Cancel queued push'
        : forcePushing
          ? 'View push session'
          : 'Force push local branch to origin')
  );
  let resetToOriginTitle = $derived(
    resetToOriginDisabledReason ??
      (resettingToOrigin ? 'Resetting to origin' : 'Reset local branch to origin')
  );
  let rebaseTitle = $derived(rebaseDisabledReason ?? 'Rebase');
  let commitChangesTitle = $derived(commitChangesDisabledReason ?? 'Commit changes');
  let discardChangesTitle = $derived(discardChangesDisabledReason ?? 'Discard changes');
  let deleteTitle = $derived(deleteDisabledReason ?? 'Delete');

  function handleRowClick() {
    if (isClickable) {
      onItemClick?.();
    }
  }

  function handleSessionClick(e: MouseEvent) {
    e.stopPropagation();
    if (sessionId && onSessionClick) {
      onSessionClick(sessionId);
    }
  }

  function handleDeleteClick(e: MouseEvent) {
    e.stopPropagation();
    onDeleteClick?.({ altKey: e.altKey });
  }

  function handleRetryClick(e: MouseEvent) {
    e.stopPropagation();
    onRetryClick?.();
  }

  function handleResumeClick(e: MouseEvent) {
    e.stopPropagation();
    onResumeClick?.();
  }

  function handlePullClick(e: MouseEvent) {
    e.stopPropagation();
    onPullClick?.();
  }

  function handlePushClick(e: MouseEvent) {
    e.stopPropagation();
    onPushClick?.();
  }

  function handleRebaseClick(e: MouseEvent) {
    e.stopPropagation();
    onRebaseClick?.();
  }

  function handleForcePushClick(e: MouseEvent) {
    e.stopPropagation();
    onForcePushClick?.();
  }

  function handleResetToOriginClick(e: MouseEvent) {
    e.stopPropagation();
    onResetToOriginClick?.();
  }

  function handleViewDiffClick(e: MouseEvent) {
    e.stopPropagation();
    onViewDiffClick?.();
  }

  function handleCommitChangesClick(e: MouseEvent) {
    e.stopPropagation();
    onCommitChangesClick?.();
  }

  function handleDiscardChangesClick(e: MouseEvent) {
    e.stopPropagation();
    onDiscardChangesClick?.();
  }

  function handleRowContextMenu(e: MouseEvent) {
    if (!contextMenuKey) e.stopPropagation();
  }

  function handleRowPointerDown(e: PointerEvent) {
    if (!contextMenuKey && e.pointerType !== 'mouse') e.stopPropagation();
  }
</script>

{#snippet rowBody()}
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="timeline-row"
    class:pending={isPending}
    class:failed={isFailed}
    class:clickable={isClickable}
    class:git-state={isGitState}
    class:compact={type === 'load-error'}
    onclick={handleRowClick}
    oncontextmenu={handleRowContextMenu}
    onpointerdown={handleRowPointerDown}
    data-timeline-context-menu-key={contextMenuKey}
  >
    <div class="timeline-marker">
      <div
        class="timeline-icon stable-raster"
        class:commit-icon={type === 'commit' ||
          type === 'pending-commit' ||
          type === 'queued-commit'}
        class:note-icon={type === 'note' ||
          type === 'generating-note' ||
          type === 'queued-note' ||
          type === 'waiting-note'}
        class:review-icon={type === 'review' ||
          type === 'generating-review' ||
          type === 'queued-review'}
        class:image-icon={isImage}
        class:branch-icon={isGitState}
        class:warning-icon={type === 'git-warning' || type === 'git-merge-warning'}
        class:failed-icon={isFailed}
      >
        {#if isQueued}
          <Clock size={12} />
        {:else if disconnected && !deleting}
          <CloudOff size={12} />
        {:else if isPending}
          <Spinner size={12} />
        {:else if isWaiting}
          <Hourglass size={12} />
        {:else if isFailed}
          <AlertTriangle size={12} />
        {:else if type === 'git-warning'}
          <AlertTriangle size={12} />
        {:else if type === 'git-merge' || type === 'git-merge-warning'}
          <GitMerge size={12} />
        {:else if type === 'git-pull'}
          <ChevronsDown size={12} />
        {:else if type === 'git-push'}
          <ChevronsDown size={12} />
        {:else if type === 'git-diff'}
          <FileDiff size={12} />
        {:else if type === 'commit'}
          <GitCommitVertical size={12} />
        {:else if isNote}
          <FileText size={12} />
        {:else if isReview}
          <FileSearch size={12} />
        {:else if isImage}
          <ImageLucide size={12} />
        {:else if isGitState}
          <GitBranch size={12} />
        {/if}
        {#if unread}
          <span class="unread-dot" role="img" aria-label="Unread" title="Unread"></span>
        {/if}
        {#if hasDraft}
          <span
            class="draft-badge"
            role="img"
            aria-label="Unsent reply draft"
            title="Unsent reply draft"
          >
            <PencilLine size={7} strokeWidth={3} aria-hidden="true" />
          </span>
        {/if}
      </div>
      {#if showConnector && !isLast}
        <div class="timeline-line"></div>
      {/if}
    </div>
    <div class="timeline-content">
      <div class="timeline-info">
        {#if titleHtml}
          <span
            class="timeline-title"
            class:skeleton-title={isPending}
            class:failed-title={isFailed}>{@html titleHtml}</span
          >
        {:else}
          <span
            class="timeline-title"
            class:skeleton-title={isPending || isWaiting}
            class:failed-title={isFailed}>{title}</span
          >
        {/if}
        {#if meta || secondaryMeta || tertiaryMeta || (badges && badges.length > 0) || (childSessionBadges && childSessionBadges.length > 0)}
          <div
            class="timeline-meta"
            class:has-child-badges={childSessionBadges && childSessionBadges.length > 0}
          >
            {#if meta}
              <span class="meta-item">{meta}</span>
            {/if}
            {#if secondaryMeta}
              <span class="meta-item meta-sha" class:failed-meta={isFailed}>{secondaryMeta}</span>
            {/if}
            {#if childSessionBadges}
              {#each childSessionBadges as childBadge (childBadge.key)}
                <ChildSessionBadge
                  sessionType={childBadge.sessionType}
                  status={childBadge.status}
                  label={childBadge.label}
                  title={childBadge.title}
                  onclick={onChildSessionClick
                    ? () => onChildSessionClick(childBadge.key)
                    : undefined}
                />
              {/each}
            {/if}
            {#if tertiaryMeta}
              <span class="meta-item">{tertiaryMeta}</span>
            {/if}
            {#if badges}
              {#each badges as badge}
                <span class="meta-badge stable-raster">
                  {#if badge.icon === 'warning'}
                    <AlertTriangle size={10} />
                  {:else}
                    <MessageSquare size={10} />
                  {/if}
                  <span>{badge.count}</span>
                </span>
              {/each}
            {/if}
          </div>
        {/if}
      </div>
      <div
        class="timeline-actions"
        class:always-visible={!!onRetryClick ||
          !!onResumeClick ||
          !!onPullClick ||
          !!pullDisabledReason ||
          !!onPushClick ||
          !!pushDisabledReason ||
          !!onRebaseClick ||
          !!rebaseDisabledReason ||
          !!onForcePushClick ||
          !!forcePushDisabledReason ||
          !!onResetToOriginClick ||
          !!resetToOriginDisabledReason ||
          !!onViewDiffClick ||
          !!onCommitChangesClick ||
          !!commitChangesDisabledReason ||
          !!onDiscardChangesClick ||
          !!discardChangesDisabledReason}
      >
        {#if onRetryClick}
          <Button
            variant="ghost"
            size="xs"
            onclick={handleRetryClick}
            title="Retry"
            aria-label="Retry"
            class="h-[22px] text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground"
          >
            Retry
          </Button>
        {/if}
        {#if onResumeClick}
          <Button
            variant="outline"
            size="xs"
            onclick={handleResumeClick}
            title={resumeLabel}
            aria-label={resumeLabel}
            class="h-[22px] rounded-md border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] shadow-none hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground"
          >
            {resumeLabel}
          </Button>
        {/if}
        {#if onPullClick || pullDisabledReason}
          <span class="inline-flex" title={pullTitle}>
            <Button
              variant="outline"
              size="xs"
              onclick={handlePullClick}
              disabled={!!pullDisabledReason}
              title={pullTitle}
              aria-label={pullTitle}
              class="h-[22px] rounded-md border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] shadow-none hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground"
            >
              {pullQueued ? 'Cancel' : 'Pull'}
            </Button>
          </span>
        {/if}
        {#if onPushClick || pushDisabledReason}
          <span class="inline-flex" title={pushTitle}>
            <Button
              variant="outline"
              size="xs"
              onclick={handlePushClick}
              disabled={!!pushDisabledReason}
              title={pushTitle}
              aria-label={pushTitle}
              class="h-[22px] rounded-md border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] shadow-none hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground"
            >
              {pushQueued ? 'Cancel' : pushing ? 'Pushing\u2026' : 'Push'}
            </Button>
          </span>
        {/if}
        {#if onResetToOriginClick || resetToOriginDisabledReason}
          <span class="inline-flex" title={resetToOriginTitle}>
            <Button
              variant="outline"
              size="xs"
              onclick={handleResetToOriginClick}
              disabled={!!resetToOriginDisabledReason}
              title={resetToOriginTitle}
              aria-label={resetToOriginTitle}
              class={[
                'h-[22px] rounded-md bg-transparent shadow-none',
                resettingToOrigin
                  ? 'border-[var(--border-subtle)] text-[var(--text-muted)] hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground'
                  : 'border-[var(--ui-danger-bg)] font-medium text-[var(--ui-danger)] hover:border-[var(--ui-danger)] hover:bg-[var(--ui-danger-bg)] hover:text-[var(--ui-danger)]',
              ]}
            >
              {resettingToOrigin ? 'Resetting\u2026' : 'Reset to Origin'}
            </Button>
          </span>
        {/if}
        {#if onForcePushClick || forcePushDisabledReason}
          <span class="inline-flex" title={forcePushTitle}>
            <Button
              variant="outline"
              size="xs"
              onclick={handleForcePushClick}
              disabled={!!forcePushDisabledReason}
              title={forcePushTitle}
              aria-label={forcePushTitle}
              class={[
                'h-[22px] rounded-md bg-transparent shadow-none',
                forcePushing || forcePushQueued
                  ? 'border-[var(--border-subtle)] text-[var(--text-muted)] hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground'
                  : 'border-[var(--ui-danger-bg)] font-medium text-[var(--ui-danger)] hover:border-[var(--ui-danger)] hover:bg-[var(--ui-danger-bg)] hover:text-[var(--ui-danger)]',
              ]}
            >
              {forcePushQueued ? 'Cancel' : forcePushing ? 'Pushing\u2026' : 'Force Push'}
            </Button>
          </span>
        {/if}
        {#if onRebaseClick || rebaseDisabledReason}
          <span class="inline-flex" title={rebaseTitle}>
            <Button
              variant="outline"
              size="xs"
              onclick={handleRebaseClick}
              disabled={!!rebaseDisabledReason}
              title={rebaseTitle}
              aria-label={rebaseTitle}
              class="h-[22px] rounded-md border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] shadow-none hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground"
            >
              Rebase
            </Button>
          </span>
        {/if}
        {#if onViewDiffClick}
          <Button
            variant="outline"
            size="xs"
            onclick={handleViewDiffClick}
            title="View diff"
            aria-label="View diff"
            class="h-[22px] rounded-md border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] shadow-none hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground"
          >
            Diff
          </Button>
        {/if}
        {#if onCommitChangesClick || commitChangesDisabledReason}
          <span class="inline-flex" title={commitChangesTitle}>
            <Button
              variant="outline"
              size="xs"
              onclick={handleCommitChangesClick}
              disabled={!!commitChangesDisabledReason}
              title={commitChangesTitle}
              aria-label={commitChangesTitle}
              class="h-[22px] rounded-md border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] shadow-none hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground"
            >
              Commit
            </Button>
          </span>
        {/if}
        {#if onDiscardChangesClick || discardChangesDisabledReason}
          <span class="inline-flex" title={discardChangesTitle}>
            <Button
              variant="outline"
              size="xs"
              onclick={handleDiscardChangesClick}
              disabled={!!discardChangesDisabledReason}
              title={discardChangesTitle}
              aria-label={discardChangesTitle}
              class="h-[22px] rounded-md border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] shadow-none hover:border-[var(--border-muted)] hover:bg-[var(--bg-hover)] hover:text-foreground"
            >
              Discard
            </Button>
          </span>
        {/if}
        {#if hasSession && !isQueued}
          <Button
            variant="ghost"
            size="icon-xs"
            onclick={handleSessionClick}
            title={sessionTitle}
            aria-label={sessionTitle}
            class={[
              'session-action relative size-[22px] hover:bg-[var(--bg-hover)] hover:text-[var(--ui-accent)] [&_svg]:!size-3',
              chatState === 'none'
                ? 'text-[var(--text-faint)]'
                : 'has-chat-activity text-[var(--text-muted)]',
            ]}
          >
            {#if chatState === 'none'}
              <MessageSquare size={12} />
            {:else}
              <MessageSquareText size={12} />
              {#if chatState === 'unread'}
                <span class="chat-unread-dot"></span>
              {/if}
            {/if}
          </Button>
        {/if}
        {#if onDeleteClick || deleteDisabledReason}
          <span
            class="inline-flex delete-action"
            class:context-menu-only={!!contextMenuKey}
            title={deleteTitle}
          >
            <Button
              variant="ghost"
              size="icon-xs"
              onclick={handleDeleteClick}
              disabled={!!deleteDisabledReason}
              title={deleteTitle}
              aria-label={deleteTitle}
              class="size-[22px] text-[var(--text-faint)] hover:bg-[var(--bg-hover)] hover:text-destructive [&_svg]:!size-3"
            >
              <Trash2 size={12} />
            </Button>
          </span>
        {/if}
      </div>
    </div>
  </div>
{/snippet}

{@render rowBody()}

<style>
  .timeline-row {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    padding: 8px var(--timeline-row-padding-inline, 12px);
    margin: 0 calc(-1 * var(--timeline-row-bleed, 16px));
    border-radius: 0;
    position: relative;
    transition: background-color 0.15s ease;
  }

  /* Only where a pointer hovers. A touch browser leaves :hover on whatever
     was under the last tap, so the row under a dialog's Start button stayed
     highlighted once the dialog closed. Tailwind's hover: utilities are
     gated the same way. */
  @media (hover: hover) {
    .timeline-row:hover {
      background-color: var(--bg-hover);
    }
  }

  .timeline-row.clickable {
    cursor: pointer;
  }

  /* A pending or failed row with nothing to open. One that opens its
     session's chat keeps the pointer from `.clickable`. */
  .timeline-row.pending:not(.clickable) {
    cursor: default;
  }

  .timeline-row.compact {
    padding: 6px var(--timeline-row-padding-inline, 12px);
  }

  .timeline-row.failed:not(.clickable) {
    cursor: default;
  }

  .timeline-marker {
    display: flex;
    flex-direction: column;
    align-items: center;
    width: 20px;
    flex-shrink: 0;
  }

  .timeline-line {
    flex: 1;
    width: 2px;
    min-height: 20px;
    background-color: var(--border-subtle);
    margin-top: 6px;
  }

  .timeline-row.git-state .timeline-line {
    flex: none;
    height: 6px;
    min-height: 0;
    margin-top: 6px;
  }

  .timeline-content {
    flex: 1;
    display: flex;
    align-items: flex-start;
    gap: 8px;
    min-width: 0;
  }

  .timeline-icon {
    display: flex;
    align-items: center;
    justify-content: center;
    width: 20px;
    height: 20px;
    border-radius: 4px;
    flex-shrink: 0;
    background-color: var(--bg-elevated);
    border: 1px solid var(--border-subtle);
    position: relative;
  }

  /* The project list's unread dot, on the note icon's top-right corner. */
  .unread-dot {
    position: absolute;
    top: -3px;
    right: -3px;
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background-color: var(--ui-accent);
    pointer-events: none;
  }

  /* An unsent reply in the note's chat: a pencil in the unread dot's colour,
     on the icon's bottom-right corner so the two can show together. Unlike
     the dot, a 7px pencil doesn't explain itself, so the badge takes the
     pointer for its tooltip (a click on it still reaches the row), over a
     hit area a little larger than it is drawn. */
  .draft-badge {
    position: absolute;
    right: -4px;
    bottom: -4px;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 11px;
    height: 11px;
    border-radius: 50%;
    background-color: var(--ui-accent);
    color: var(--primary-foreground);
  }

  .draft-badge::after {
    content: '';
    position: absolute;
    inset: -3px;
  }

  .timeline-icon.commit-icon {
    color: var(--commit-color);
    background-color: var(--commit-bg);
    border-color: transparent;
  }

  .timeline-icon.note-icon {
    color: var(--note-color);
    background-color: var(--note-bg);
    border-color: transparent;
  }

  .timeline-icon.review-icon {
    color: var(--review-color);
    background-color: var(--review-bg);
    border-color: transparent;
  }

  .timeline-icon.image-icon {
    color: var(--image-color);
    background-color: var(--image-bg);
    border-color: transparent;
  }

  .timeline-icon.branch-icon {
    color: var(--text-muted);
    background-color: var(--bg-hover);
    border-color: transparent;
  }

  .timeline-icon.warning-icon {
    color: var(--ui-danger);
    background-color: var(--ui-danger-bg);
    border-color: transparent;
  }

  .timeline-row.pending .timeline-icon.commit-icon {
    background-color: var(--commit-bg);
    border-color: transparent;
  }

  .timeline-row.pending .timeline-icon.commit-icon :global(.spinner) {
    color: var(--commit-color);
  }

  .timeline-row.pending .timeline-icon.note-icon {
    background-color: var(--note-bg);
    border-color: transparent;
  }

  .timeline-row.pending .timeline-icon.note-icon :global(.spinner) {
    color: var(--note-color);
  }

  .timeline-row.pending .timeline-icon.review-icon {
    background-color: var(--review-bg);
    border-color: transparent;
  }

  .timeline-row.pending .timeline-icon.review-icon :global(.spinner) {
    color: var(--review-color);
  }

  .timeline-row.compact .timeline-icon {
    background-color: var(--bg-hover);
    border-color: var(--bg-hover);
  }

  .timeline-row.compact .timeline-icon :global(.spinner) {
    color: var(--text-faint);
  }

  .timeline-row.compact .timeline-title {
    color: var(--text-faint);
    font-weight: normal;
  }

  .timeline-icon.failed-icon {
    color: var(--text-muted);
    border-color: var(--border-muted);
  }

  .timeline-info {
    flex: 1;
    min-width: 0;
  }

  .timeline-title {
    display: block;
    font-size: var(--size-sm);
    font-weight: 500;
    color: var(--text-primary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    line-height: 1.4;
  }

  .timeline-row.git-state .timeline-title {
    color: var(--text-muted);
    font-weight: 400;
  }

  .timeline-title :global(.git-ref-badge) {
    display: inline;
    padding: 1px 6px;
    border: 1px solid var(--border-subtle);
    border-radius: 999px;
    background: var(--bg-hover);
    color: var(--text-primary);
    font: inherit;
    font-weight: 600;
    line-height: inherit;
    vertical-align: baseline;
  }

  .timeline-title :global(.hashtag-badge) {
    line-height: 1;
  }

  .timeline-row.git-state .timeline-title :global(.git-ref-badge) {
    color: var(--text-muted);
    font-weight: inherit;
  }

  .skeleton-title {
    color: var(--text-muted);
  }

  .failed-title {
    color: var(--text-muted);
    font-style: italic;
    font-weight: normal;
  }

  .failed-meta {
    color: var(--text-muted);
  }

  .timeline-meta {
    display: flex;
    align-items: baseline;
    gap: 8px;
    margin-top: 3px;
    min-width: 0;
    max-width: 100%;
  }

  /* Child-session badges are fixed-width pills (`flex: 0 0 auto; nowrap`),
     so several concurrent children would run past the row's right edge in a
     narrow project column. Let them wrap onto further lines instead. Only
     when badges are present: the single-line hint still ellipsizes. Extra
     lines grow the row downwards, so the title row and the marker's icon
     keep their top alignment. */
  .timeline-meta.has-child-badges {
    flex-wrap: wrap;
    row-gap: 4px;
  }

  .meta-item {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: var(--size-xs);
    color: var(--text-faint);
  }

  .meta-sha {
    font-family: 'SF Mono', 'Menlo', 'Monaco', 'Courier New', monospace;
  }

  .meta-badge {
    display: inline-flex;
    align-items: center;
    flex: 0 0 auto;
    gap: 3px;
    padding: 2px 7px;
    border-radius: 8px;
    background: none;
    border: 1px solid var(--border-subtle);
    color: var(--text-muted);
    font-size: calc(var(--size-xs) - 1px);
    font-weight: 600;
    line-height: 1;
  }

  .timeline-actions {
    display: flex;
    align-items: center;
    gap: 2px;
    flex-shrink: 0;
  }

  /* Actions - visible on row hover/focus, always available on touch. Revealed
     per child rather than on the container, so a chat button with replies
     since its note can stay visible while the rest wait for hover. */
  .timeline-actions > :global(*) {
    opacity: 0;
  }

  /* Buttons already transition opacity; their span wrappers need their own. */
  .timeline-actions > :global(span) {
    transition: opacity 0.1s;
  }

  .timeline-row:hover .timeline-actions > :global(*),
  .timeline-row:focus-within .timeline-actions > :global(*),
  .timeline-actions.always-visible > :global(*),
  .timeline-actions > :global(.session-action.has-chat-activity) {
    opacity: 1;
  }

  /* The project unread dot, smaller, on the chat icon's corner. Anchored to
     the centre the icon sits on, not the button edge, so it stays on the
     corner when touch widens the button to 44px. */
  .chat-unread-dot {
    position: absolute;
    top: 2px;
    left: calc(50% + 3px);
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background-color: var(--ui-accent);
    pointer-events: none;
  }

  @media (hover: none), (pointer: coarse) {
    .timeline-actions > :global(*) {
      opacity: 1;
    }

    /* Taller boxes rather than `touch-hit` areas: rows stack, and an
       invisible 44px area would spill onto the rows above and below. */
    .timeline-actions :global([data-slot='button']) {
      min-width: 32px;
      min-height: 32px;
    }

    .timeline-actions :global(.session-action) {
      width: 44px;
      min-width: 44px;
    }

    .delete-action.context-menu-only {
      display: none;
    }
  }

  @keyframes pulse {
    0%,
    100% {
      opacity: 1;
    }
    50% {
      opacity: 0.5;
    }
  }
</style>
