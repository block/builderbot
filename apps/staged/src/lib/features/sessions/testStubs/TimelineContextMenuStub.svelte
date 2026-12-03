<!--
  Test stub for TimelineContextMenu: renders its children plus a button that
  fires `onNewSessionReferring` with the first action's hashtag ref, so
  component tests can drive the "new session referring" path without the
  real context-menu gestures. Each action is also recorded by its key, with
  the hashtag ref it offers and its "Mark as read" and "Mark as unread"
  callbacks as plain buttons, so a test can assert on what one row's menu
  holds.
-->
<script lang="ts">
  import type { Snippet } from 'svelte';

  let {
    actions = [],
    onNewSessionReferring,
    children,
  }: {
    actions?: {
      key?: string;
      hashtagRef?: string;
      onMarkRead?: () => void;
      onMarkUnread?: () => void;
    }[];
    onNewSessionReferring?: (hashtagRef: string) => void;
    children?: Snippet;
  } = $props();

  let ref = $derived(actions.find((action) => action.hashtagRef)?.hashtagRef);
</script>

{#if ref && onNewSessionReferring}
  <button
    type="button"
    data-testid="new-session-referring"
    onclick={() => onNewSessionReferring(ref)}
  >
    New session referring
  </button>
{/if}
{#each actions as action}
  <div
    data-testid="context-menu-action"
    data-key={action.key ?? ''}
    data-hashtag-ref={action.hashtagRef ?? ''}
  >
    {#if action.onMarkRead}
      <button type="button" data-testid="menu-mark-read" onclick={() => action.onMarkRead?.()}>
        Mark as read
      </button>
    {/if}
    {#if action.onMarkUnread}
      <button type="button" data-testid="menu-mark-unread" onclick={() => action.onMarkUnread?.()}>
        Mark as unread
      </button>
    {/if}
  </div>
{/each}
{@render children?.()}
