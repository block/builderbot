<!--
  DeleteBranchStackNotice — in DeleteBranchDialog, the branches stacked on
  the branch being deleted and what becomes of them (see
  `deletedParentImpact` in stackChildren.ts).

  They keep their base, which then names a branch the project does not have.
  When the deleted branch's pull request is merged, they can be retargeted
  onto its own base from here first. Each one's result is shown beside it.
-->
<script lang="ts">
  import Layers from '@lucide/svelte/icons/layers';
  import { Button } from '$lib/components/ui/button';
  import Spinner from '../../shared/Spinner.svelte';
  import {
    deletedParentCopy,
    type ChildRetargetOutcome,
    type DeletedParentImpact,
  } from './stackChildren';

  interface Props {
    impact: DeletedParentImpact;
    /** How the retarget of each stacked branch ended, by branch id. */
    outcomes?: ReadonlyMap<string, ChildRetargetOutcome>;
    retargeting?: boolean;
    /** Retarget the stacked branches. Left out, the retarget is not offered. */
    onRetarget?: () => void;
  }

  let { impact, outcomes = new Map(), retargeting = false, onRetarget }: Props = $props();

  const copy = $derived(deletedParentCopy(impact, outcomes));
</script>

<div class="stack-notice" role="note" data-delete-stack-notice>
  <p class="stack-notice-heading">
    <Layers size={13} />
    <span>{copy.heading}</span>
  </p>
  <ul>
    {#each impact.children as child (child.id)}
      {@const outcome = outcomes.get(child.id)}
      <li data-stacked-child={child.id}>
        <code>{child.branchName}</code>
        {#if child.prNumber != null}
          <span class="child-pr">PR #{child.prNumber}</span>
        {/if}
        {#if outcome?.ok}
          <span class="child-retargeted">now based on {impact.retarget?.base}</span>
        {:else if outcome}
          <span class="child-error" role="alert">{outcome.error}</span>
        {/if}
      </li>
    {/each}
  </ul>
  {#each copy.consequences as consequence (consequence)}
    <p>{consequence}</p>
  {/each}
  {#if copy.retargetLabel && onRetarget}
    {#if copy.hint}
      <p class="stack-notice-hint">{copy.hint}</p>
    {/if}
    <div class="stack-notice-actions">
      <Button
        type="button"
        variant="outline"
        size="sm"
        disabled={retargeting}
        onclick={() => onRetarget()}
      >
        {#if retargeting}
          <Spinner size={12} />
          <span>Retargeting...</span>
        {:else}
          {copy.retargetLabel}
        {/if}
      </Button>
    </div>
  {/if}
</div>

<style>
  .stack-notice {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 8px 10px;
    border: 1px solid color-mix(in srgb, var(--ui-warning, var(--status-modified)) 35%, transparent);
    border-radius: 6px;
    background: color-mix(in srgb, var(--ui-warning, var(--status-modified)) 8%, transparent);
    color: var(--text-secondary);
    font-size: var(--size-xs);
    line-height: 1.45;
    text-align: left;
  }

  p,
  ul {
    margin: 0;
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .stack-notice-heading {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    color: var(--text-primary);
  }

  .stack-notice-heading :global(svg) {
    flex-shrink: 0;
    margin-top: 2px;
    color: var(--ui-warning, var(--status-modified));
  }

  ul {
    display: flex;
    flex-direction: column;
    gap: 2px;
    /* Under the heading's text, clear of its icon. */
    padding: 0 0 0 21px;
    list-style: none;
    /* A long stack scrolls here and leaves the buttons on screen. */
    max-height: 132px;
    overflow-y: auto;
  }

  li {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    column-gap: 8px;
  }

  code {
    font-size: inherit;
    color: var(--text-primary);
  }

  .child-pr,
  .stack-notice-hint {
    color: var(--text-muted);
  }

  .child-error {
    flex-basis: 100%;
    color: var(--ui-danger);
  }

  .stack-notice-actions {
    display: flex;
    justify-content: flex-start;
  }
</style>
