<!--
  StackStaleBanner — says, over a branch's timeline, that its diff and commit
  list include commits that are its parent's: a parent that was squash-merged
  before this branch was restacked, or one that was rewritten under it (see
  `stackStaleNotice` in stackFlags.ts).

  With none of those, it says that the branch has a merged pull request's
  commits git could not place: whether the base already has their changes
  could not be shown (`stackUnshownNotice`).
-->
<script lang="ts">
  import Layers from '@lucide/svelte/icons/layers';
  import { stackStaleNotice, stackUnshownNotice } from './stackFlags';
  import type { StackParentCommits } from '../../types';

  interface Props {
    commits: StackParentCommits | null | undefined;
    /** A merged pull request's commits on the branch that git shows nothing
     *  about (`BranchStackGitState.unshownMergedParent`). Read only while
     *  `commits` gives no notice. */
    unshown?: StackParentCommits | null;
    /** The branch's base, as its capsule shows it. */
    baseBranch: string;
  }

  let { commits, unshown = null, baseBranch }: Props = $props();

  const stale = $derived(stackStaleNotice(commits, baseBranch));
  const notice = $derived(stale ?? stackUnshownNotice(unshown, baseBranch));
  const about = $derived(stale ? commits : unshown);
  const named = $derived(about?.mergedPrNumber == null || about.mergedBranchName != null);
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
