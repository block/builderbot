<!--
  StackStaleBanner — says, over a branch's timeline, that its diff and commit
  list include commits that are its parent's: a parent that was squash-merged
  before this branch was restacked, or one that was rewritten under it (see
  `stackStaleNotice` in stackFlags.ts).
-->
<script lang="ts">
  import Layers from '@lucide/svelte/icons/layers';
  import { stackStaleNotice } from './stackFlags';
  import type { StackParentCommits } from '../../types';

  interface Props {
    commits: StackParentCommits | null | undefined;
    /** The branch's base, as its capsule shows it. */
    baseBranch: string;
  }

  let { commits, baseBranch }: Props = $props();

  const notice = $derived(stackStaleNotice(commits, baseBranch));
  const named = $derived(commits?.mergedPrNumber == null || commits.mergedBranchName != null);
</script>

{#if notice}
  <div class="stack-stale-banner" role="note">
    <Layers size={13} />
    <p>
      {notice.lead}
      {#if named}<code>{notice.source}</code>{:else}{notice.source}{/if}{notice.tail}
    </p>
  </div>
{/if}

<style>
  .stack-stale-banner {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    margin-bottom: 12px;
    padding: 8px 10px;
    border: 1px solid color-mix(in srgb, var(--ui-warning, var(--status-modified)) 35%, transparent);
    border-radius: 6px;
    background: color-mix(in srgb, var(--ui-warning, var(--status-modified)) 8%, transparent);
    color: var(--text-secondary);
    font-size: var(--size-xs);
    line-height: 1.45;
  }

  .stack-stale-banner :global(svg) {
    flex-shrink: 0;
    margin-top: 2px;
    color: var(--ui-warning, var(--status-modified));
  }

  p {
    margin: 0;
    min-width: 0;
    overflow-wrap: anywhere;
  }

  code {
    font-size: inherit;
    color: var(--text-primary);
  }
</style>
