<!--
  StackChips — the state chips of a stacked branch, in the card header's
  meta line (see `stackChips` in stackFlags.ts). A chip that offers an
  action is a button while the card gives it something to call.
-->
<script lang="ts">
  import type { StackChip } from './stackFlags';

  interface Props {
    chips: StackChip[];
    /** Run the action a chip offers. Left out, every chip is plain text. */
    onAction?: (chip: StackChip) => void;
  }

  let { chips, onAction }: Props = $props();
</script>

{#each chips as chip (chip.kind)}
  {#if chip.action && onAction}
    <button
      type="button"
      class="stack-chip stack-chip-button"
      data-stack-chip={chip.kind}
      title={chip.action.title}
      aria-label={chip.action.title}
      onclick={() => onAction(chip)}
    >
      {chip.label}<span class="stack-chip-action">{chip.action.label}</span>
    </button>
  {:else}
    <span class="stack-chip" data-stack-chip={chip.kind} title={chip.title}>{chip.label}</span>
  {/if}
{/each}

<style>
  /* A chip keeps its width; the base capsule and the repo label beside it
     give way first. */
  .stack-chip {
    flex: 0 0 auto;
    padding: 2px 8px;
    border-radius: 999px;
    border: 1px solid color-mix(in srgb, var(--ui-warning, var(--status-modified)) 45%, transparent);
    color: var(--ui-warning, var(--status-modified));
    font-size: var(--size-xs);
    white-space: nowrap;
  }

  .stack-chip-button {
    display: inline-flex;
    align-items: baseline;
    gap: 6px;
    background: none;
    font-family: inherit;
    line-height: inherit;
    cursor: pointer;
  }

  .stack-chip-button:hover,
  .stack-chip-button:focus-visible {
    background: color-mix(in srgb, var(--ui-warning, var(--status-modified)) 12%, transparent);
  }

  .stack-chip-button:focus-visible {
    outline: 1px solid var(--ui-warning, var(--status-modified));
    outline-offset: 1px;
  }

  /* What the click does, set off from the state the chip names. */
  .stack-chip-action {
    padding-left: 6px;
    border-left: 1px solid
      color-mix(in srgb, var(--ui-warning, var(--status-modified)) 45%, transparent);
    font-weight: 600;
  }
</style>
