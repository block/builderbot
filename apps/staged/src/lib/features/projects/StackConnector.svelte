<!--
  StackConnector.svelte — the lines in the gutter of an indented branch card.

  A branch stacked on another branch of the project is listed under it, one
  indent step in. This draws the steps: a rail that runs down from the
  parent's card, with an elbow into this row's card. One column per step, as
  `stackRows` works them out (stackOrder.ts), which also caps how many there
  are. It only draws; the relation is said in words by the card's base
  capsule, so the lines are hidden from assistive technology.

  The row's own height is the card's. Each line also covers the gap above
  the row (`--stack-row-gap`, set by the list), so a rail is unbroken from
  the parent's bottom edge to its last child.
-->
<script lang="ts">
  import type { StackRail } from './stackOrder';

  interface Props {
    /** The columns, left to right. The last is the elbow into the card. */
    rails: readonly StackRail[];
  }

  let { rails }: Props = $props();
</script>

<span class="stack-connector" aria-hidden="true">
  {#each rails as rail, step (step)}
    <span class="rail" data-rail={rail}></span>
  {/each}
</span>

<style>
  .stack-connector {
    display: flex;
    flex: none;
    align-self: stretch;
  }

  .rail {
    position: relative;
    flex: none;
    width: var(--stack-step, 22px);
  }

  .rail::before,
  .rail::after {
    position: absolute;
    left: var(--stack-rail-inset, 9px);
    border: 0 solid var(--border-subtle);
    pointer-events: none;
  }

  /* A rail passing this row: the gap above it and the whole of its height. */
  .rail[data-rail='through']::before {
    content: '';
    top: calc(-1 * var(--stack-row-gap, 12px));
    bottom: 0;
    border-left-width: 1px;
  }

  /* The turn into the card: down from the row above to the card's header
     line, then across to the card's edge. */
  .rail[data-rail='elbow']::before,
  .rail[data-rail='tee']::before {
    content: '';
    top: calc(-1 * var(--stack-row-gap, 12px));
    right: 0;
    height: calc(var(--stack-row-gap, 12px) + var(--stack-elbow, 24px));
    border-left-width: 1px;
    border-bottom-width: 1px;
    border-bottom-left-radius: var(--stack-elbow-radius, 6px);
  }

  /* The rail carrying on past the turn, to a later row. It starts where the
     turn's corner leaves the vertical. */
  .rail[data-rail='tee']::after {
    content: '';
    top: calc(var(--stack-elbow, 24px) - var(--stack-elbow-radius, 6px));
    bottom: 0;
    border-left-width: 1px;
  }
</style>
