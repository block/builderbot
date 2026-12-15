<!--
  StackChips — the state chips of a stacked branch, in the card header's
  meta line (see `stackChips` in stackFlags.ts).
-->
<script lang="ts">
  import type { StackChip } from './stackFlags';

  interface Props {
    chips: StackChip[];
  }

  let { chips }: Props = $props();
</script>

{#each chips as chip (chip.kind)}
  <span class="stack-chip" data-stack-chip={chip.kind} title={chip.title}>{chip.label}</span>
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
</style>
