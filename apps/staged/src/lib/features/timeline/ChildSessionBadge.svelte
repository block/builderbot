<!--
  ChildSessionBadge – pill for one in-flight repo session spawned by a project
  session, labelled with the child's own title.

  Shaped like a hashtag badge and coloured the way the branch timeline colours
  that kind of session (note / commit / review), with a spinner where the
  hashtag badge puts its type icon — or a clock while the child is still
  waiting on the branch queue, as the branch timeline's queued rows do, a
  cloud-off icon while a Blox child is disconnected (its agent may still be
  working on the workstation, but nothing is streaming), or a pause icon
  while the child is paused by a rate limit or a lost network.

  With an `onclick` the badge is a button that opens the child's chat, and
  stops the click so the parent row's own click action doesn't fire too. That
  covers queued children as well: their chat is empty until the branch queue
  reaches them, but a plain span would let the click through to the parent row
  and open the parent's dialog instead. Without an `onclick` the badge is a
  plain span.
-->
<script lang="ts">
  import CirclePause from '@lucide/svelte/icons/circle-pause';
  import Clock from '@lucide/svelte/icons/clock';
  import CloudOff from '@lucide/svelte/icons/cloud-off';
  import { disconnectedActivity } from '../../shared/disconnectedSession';
  import Spinner from '../../shared/Spinner.svelte';
  import type { ChildSessionBadgeProps } from './childSessionBadges';
  import type { SessionRowKind } from './sessionRowTitle';

  interface Props {
    sessionType: SessionRowKind;
    status: ChildSessionBadgeProps['status'];
    /** The clipped label. */
    label: string;
    /** The whole title, shown in the tooltip. */
    title: string;
    onclick?: () => void;
  }

  let { sessionType, status, label, title, onclick }: Props = $props();

  const KIND_LABEL: Record<SessionRowKind, string> = {
    commit: 'Commit',
    note: 'Note',
    review: 'Review',
  };

  const STATUS_SUFFIX: Record<Props['status'], string> = {
    queued: ' (queued)',
    running: '',
    disconnected: ` (${disconnectedActivity(null)})`,
    paused: ' (paused)',
  };

  let tooltip = $derived(`${KIND_LABEL[sessionType]}${STATUS_SUFFIX[status]}: ${title}`);
  let clickable = $derived(!!onclick);

  function handleClick(e: MouseEvent) {
    e.stopPropagation();
    onclick?.();
  }
</script>

{#snippet body()}
  {#if status === 'queued'}
    <Clock size={12} />
  {:else if status === 'disconnected'}
    <CloudOff size={12} />
  {:else if status === 'paused'}
    <CirclePause size={12} />
  {:else}
    <Spinner size={12} />
  {/if}
  <span class="child-session-badge-label">{label}</span>
{/snippet}

{#if clickable}
  <button
    type="button"
    class="child-session-badge type-{sessionType} stable-raster"
    class:queued={status === 'queued'}
    title={tooltip}
    aria-label={`Open chat — ${tooltip}`}
    onclick={handleClick}
  >
    {@render body()}
  </button>
{:else}
  <span
    class="child-session-badge type-{sessionType} stable-raster"
    class:queued={status === 'queued'}
    title={tooltip}
  >
    {@render body()}
  </span>
{/if}

<style>
  /* Matches .hashtag-badge in app.css, as an inline-flex so the spinner and
     label share a baseline the way that badge's icon and text do. */
  .child-session-badge {
    display: inline-flex;
    align-items: center;
    flex: 0 1 auto;
    min-width: 0;
    max-width: 100%;
    gap: 3px;
    padding: 3px 6px;
    border: 0;
    border-radius: 4px;
    font: inherit;
    font-size: 0.85em;
    font-weight: 500;
    line-height: 1.35;
    white-space: nowrap;
    text-align: left;
    cursor: default;
  }

  button.child-session-badge {
    cursor: pointer;
  }

  /* A touch browser keeps :hover on the badge after a tap. */
  @media (hover: hover) {
    button.child-session-badge:hover {
      filter: brightness(1.1);
    }
  }

  button.child-session-badge:focus-visible {
    outline: 2px solid var(--ui-accent);
    outline-offset: 1px;
  }

  .child-session-badge-label {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  /* The branch timeline's per-kind colours, the same variables its icons and
     the hashtag badges use. */
  .child-session-badge.type-commit {
    background: var(--commit-bg);
    color: var(--commit-color);
  }

  .child-session-badge.type-note {
    background: var(--note-bg);
    color: var(--note-color);
  }

  .child-session-badge.type-review {
    background: var(--review-bg);
    color: var(--review-color);
  }

  /* Waiting on the branch queue: dimmed, like a queued timeline row. */
  .child-session-badge.queued {
    opacity: 0.7;
  }
</style>
