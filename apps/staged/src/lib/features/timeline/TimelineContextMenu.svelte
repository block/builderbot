<script lang="ts">
  import type { Snippet } from 'svelte';
  import Copy from '@lucide/svelte/icons/copy';
  import Mail from '@lucide/svelte/icons/mail';
  import MailOpen from '@lucide/svelte/icons/mail-open';
  import MessageSquarePlus from '@lucide/svelte/icons/message-square-plus';
  import Play from '@lucide/svelte/icons/play';
  import Split from '@lucide/svelte/icons/split';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import * as ContextMenu from '$lib/components/ui/context-menu';
  import { START_IN_PARALLEL_LABEL } from './queuedSessionStart';

  export type TimelineContextMenuAction = {
    key: string;
    commitSha?: string;
    hashtagRef?: string;
    /** Start this queued session ahead of the branch queue. */
    onStartNow?: () => void;
    /**
     * Start this queued commit session in a worktree of its own, beside the
     * branch's other work. With an `unavailableReason` the item is shown
     * disabled and says why (see `startInParallelOffer`).
     */
    startInParallel?: { onSelect: () => void; unavailableReason?: string | null };
    /** Mark this unread note read. */
    onMarkRead?: () => void;
    /** Mark this read note unread. */
    onMarkUnread?: () => void;
    onDelete?: (opts?: { altKey: boolean }) => void;
  };

  interface Props {
    actions?: TimelineContextMenuAction[];
    onNewSessionReferring?: (hashtagRef: string) => void;
    children?: Snippet;
  }

  let { actions = [], onNewSessionReferring, children }: Props = $props();

  let open = $state(false);
  let activeActionKey = $state<string | null>(null);

  function hasVisibleAction(action: TimelineContextMenuAction): boolean {
    return (
      !!action.commitSha ||
      (!!action.hashtagRef && !!onNewSessionReferring) ||
      !!action.onStartNow ||
      !!action.startInParallel ||
      !!action.onMarkRead ||
      !!action.onMarkUnread ||
      !!action.onDelete
    );
  }

  let actionByKey = $derived.by(() => {
    const map = new Map<string, TimelineContextMenuAction>();
    for (const action of actions) {
      if (hasVisibleAction(action)) {
        map.set(action.key, action);
      }
    }
    return map;
  });
  let hasActions = $derived(actionByKey.size > 0);
  let activeAction = $derived(activeActionKey ? (actionByKey.get(activeActionKey) ?? null) : null);

  function actionForEvent(event: Event): TimelineContextMenuAction | null {
    const currentTarget = event.currentTarget;
    const target = event.target;
    if (!(currentTarget instanceof Element) || !(target instanceof Element)) return null;

    const row = target.closest('[data-timeline-context-menu-key]');
    if (!(row instanceof HTMLElement) || !currentTarget.contains(row)) return null;

    const key = row.dataset.timelineContextMenuKey;
    if (!key) return null;
    return actionByKey.get(key) ?? null;
  }

  /**
   * The action for a `contextmenu` that arrives at the trigger itself. That
   * is a touch long press whose touched element was replaced during the hold
   * (a live title re-rendered, say; see longPress.ts), so there is no row to
   * find from the event. It belongs to the row its `pointerdown` resolved,
   * if that row is still under the finger. The key alone does not say so: a
   * row with no menu stops its `pointerdown` before it gets here, which
   * leaves an earlier touch's key, and a row can be removed or shifted
   * during the hold.
   */
  function actionForHeldRow(event: MouseEvent): TimelineContextMenuAction | null {
    const trigger = event.currentTarget;
    if (!activeActionKey || !(trigger instanceof Element)) return null;
    const { clientX: x, clientY: y } = event;
    for (const row of trigger.querySelectorAll<HTMLElement>('[data-timeline-context-menu-key]')) {
      if (row.dataset.timelineContextMenuKey !== activeActionKey) continue;
      const box = row.getBoundingClientRect();
      if (x >= box.left && x <= box.right && y >= box.top && y <= box.bottom) {
        return actionByKey.get(activeActionKey) ?? null;
      }
    }
    return null;
  }

  function handleContextMenu(event: MouseEvent) {
    const action =
      event.target === event.currentTarget ? actionForHeldRow(event) : actionForEvent(event);
    if (!action) {
      activeActionKey = null;
      open = false;
      event.preventDefault();
      return;
    }

    activeActionKey = action.key;
  }

  function handlePointerDown(event: PointerEvent) {
    if (event.pointerType === 'mouse') return;

    const action = actionForEvent(event);
    if (!action) {
      activeActionKey = null;
      open = false;
      event.preventDefault();
      return;
    }

    activeActionKey = action.key;
  }

  function handleOpenChange(nextOpen: boolean) {
    if (!nextOpen) {
      activeActionKey = null;
    }
  }

  function handleCopySha() {
    const sha = activeAction?.commitSha;
    if (sha) {
      navigator.clipboard.writeText(sha).catch(() => {});
    }
  }

  function handleNewSessionReferring() {
    const ref = activeAction?.hashtagRef;
    if (ref) {
      onNewSessionReferring?.(ref);
    }
  }

  function handleStartNow() {
    activeAction?.onStartNow?.();
  }

  function handleStartInParallel() {
    const start = activeAction?.startInParallel;
    if (start && !start.unavailableReason) start.onSelect();
  }

  function handleMarkRead() {
    activeAction?.onMarkRead?.();
  }

  function handleMarkUnread() {
    activeAction?.onMarkUnread?.();
  }

  function handleDelete() {
    activeAction?.onDelete?.({ altKey: false });
  }

  $effect(() => {
    if (activeActionKey && !actionByKey.has(activeActionKey)) {
      activeActionKey = null;
      open = false;
    }
  });
</script>

{#if hasActions}
  <ContextMenu.Root bind:open onOpenChange={handleOpenChange}>
    <ContextMenu.Trigger
      class="contents"
      oncontextmenu={handleContextMenu}
      onpointerdown={handlePointerDown}
    >
      {@render children?.()}
    </ContextMenu.Trigger>
    <ContextMenu.Content class="min-w-[180px]">
      {#if activeAction}
        {#if activeAction.onMarkUnread}
          <ContextMenu.Item onSelect={handleMarkUnread}>
            <Mail size={14} /> Mark as unread
          </ContextMenu.Item>
        {/if}
        {#if activeAction.onMarkRead}
          <ContextMenu.Item onSelect={handleMarkRead}>
            <MailOpen size={14} /> Mark as read
          </ContextMenu.Item>
        {/if}
        {#if activeAction.onStartNow}
          <ContextMenu.Item onSelect={handleStartNow}>
            <Play size={14} /> Start now
          </ContextMenu.Item>
        {/if}
        {#if activeAction.startInParallel}
          {@const unavailableReason = activeAction.startInParallel.unavailableReason}
          <ContextMenu.Item disabled={!!unavailableReason} onSelect={handleStartInParallel}>
            <Split size={14} />
            <span class="start-in-parallel">
              {START_IN_PARALLEL_LABEL}
              {#if unavailableReason}
                <span class="start-in-parallel-reason">{unavailableReason}</span>
              {/if}
            </span>
          </ContextMenu.Item>
        {/if}
        {#if activeAction.commitSha}
          <ContextMenu.Item onSelect={handleCopySha}>
            <Copy size={14} /> Copy SHA
          </ContextMenu.Item>
        {/if}
        {#if activeAction.hashtagRef && onNewSessionReferring}
          <ContextMenu.Item onSelect={handleNewSessionReferring}>
            <MessageSquarePlus size={14} /> New session referring to this
          </ContextMenu.Item>
        {/if}
        {#if activeAction.onDelete}
          <ContextMenu.Item variant="destructive" onSelect={handleDelete}>
            <Trash2 size={14} /> Delete
          </ContextMenu.Item>
        {/if}
      {/if}
    </ContextMenu.Content>
  </ContextMenu.Root>
{:else}
  {@render children?.()}
{/if}

<style>
  .start-in-parallel {
    display: flex;
    flex-direction: column;
    min-width: 0;
  }

  /* Why the action cannot be taken, under its label: the item is disabled,
     so the reason is all it has to say. */
  .start-in-parallel-reason {
    font-size: var(--size-xs);
    line-height: 1.3;
  }
</style>
