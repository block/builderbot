<script lang="ts">
  import { fade, slide } from 'svelte/transition';
  import AlertTriangle from '@lucide/svelte/icons/alert-triangle';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Layers from '@lucide/svelte/icons/layers';
  import Spinner from '../../shared/Spinner.svelte';
  import RepoLabel from '../../shared/RepoLabel.svelte';
  import ParentBranchCommitsHover from './ParentBranchCommitsHover.svelte';
  import StackChips from './StackChips.svelte';
  import { Button, buttonVariants } from '$lib/components/ui/button';
  import * as DropdownMenu from '$lib/components/ui/dropdown-menu';
  import { cn } from '$lib/components/utils';
  import { headerBranchLabel, headerBranchTitle, type StackBaseCapsule } from './branchCardHelpers';
  import { MERGES_LINEARISED, type RestackAction, type StackChip } from './stackFlags';
  import type { BranchRepoLabel } from '../../types';

  interface Props {
    branchId?: string;
    branchName: string;
    /** The `origin/…` ref this branch pushes to, when it is not simply
     *  `origin/<branchName>` (a de-duplicated PR import). The header then
     *  shows the remote branch's name in place of the local one, which is a
     *  Staged implementation detail; the tooltip keeps the full mapping. */
    remoteRef?: string | null;
    repoLabel?: BranchRepoLabel | null;
    /** The project has other branches of this repository. Their cards carry
     *  the same repo label, so the branch name takes the title line and the
     *  repo label moves to the line under it. */
    leadWithBranch?: boolean;
    baseBranch?: string | null;
    /** The branch is stacked on another branch: what the base capsule says
     *  in place of the plain base name (see `stackBaseCapsule`). */
    stackBase?: StackBaseCapsule | null;
    /** Bring the card of the branch this one is stacked on into view. Given
     *  only when that branch is in the project's list; the base capsule is
     *  then a button. */
    onShowStackParent?: () => void;
    /** What is out of step between the branch and the branch it is stacked
     *  on, shown after the base capsule (see `stackChips`). */
    stackChips?: StackChip[];
    /** Run the action a stack chip offers ("Retarget and restack" on
     *  "parent merged"). Left out, the chips are plain text. */
    onStackChipAction?: (chip: StackChip) => void;
    parentAheadCount?: number;
    onRebase?: () => void;
    /** Rebase, then force push once the rebase succeeds. Offered from the menu
     *  joined to the Rebase button; shares its disabled state. */
    onRebaseAndForcePush?: () => void;
    /** Why the visible Rebase button can't run right now, shown as its tooltip.
     *  Callers withhold `onRebase` instead when the button shouldn't be offered
     *  at all. */
    rebaseDisabledReason?: string | null;
    /** Set while the branch carries commits of its parent: the button reads
     *  "Restack" and says what stays behind (see `restackAction`). */
    restack?: RestackAction | null;
    warning?: string | null;
    refreshingGitState?: boolean;
    fetchError?: string | null;
  }

  let {
    branchId,
    branchName,
    remoteRef = null,
    repoLabel = null,
    leadWithBranch = false,
    baseBranch = null,
    stackBase = null,
    onShowStackParent,
    stackChips = [],
    onStackChipAction,
    parentAheadCount = 0,
    onRebase,
    onRebaseAndForcePush,
    rebaseDisabledReason = null,
    restack = null,
    warning = null,
    refreshingGitState = false,
    fetchError = null,
  }: Props = $props();

  const branchLabel = $derived(headerBranchLabel(branchName, remoteRef));
  const branchTitle = $derived(headerBranchTitle(branchName, remoteRef));

  const capsuleLabel = $derived(stackBase?.label ?? baseBranch);
  const capsuleTitle = $derived.by(() => {
    const base = stackBase?.title ?? baseBranch;
    if (!base || parentAheadCount <= 0) return base ?? undefined;
    const behind = `${parentAheadCount} commit${parentAheadCount === 1 ? '' : 's'} behind`;
    return refreshingGitState
      ? `${base} · ${behind} (checking for updates…)`
      : `${base} · ${behind}`;
  });

  // A touch on a capsule that is behind its base opens the list of the
  // base's new commits (ParentBranchCommitsHover takes the tap), so that tap
  // does not also move the page to the parent's card. A click does not say
  // what made it, hence the pointer noted on the way down.
  let capsulePointerType: string | null = null;
  const commitsHoverShown = $derived(parentAheadCount > 0 && !!branchId);

  function showStackParent() {
    if (capsulePointerType === 'touch' && commitsHoverShown) return;
    onShowStackParent?.();
  }
</script>

{#snippet capsuleText()}
  {#if stackBase}<Layers
      size={11}
      class="stack-icon"
    />{/if}{capsuleLabel}{#if parentAheadCount > 0}<span
      class="ahead-count"
      class:provisional={refreshingGitState}
      transition:fade={{ duration: 150 }}
    >
      +{parentAheadCount}</span
    >{/if}
{/snippet}

{#snippet capsule()}
  {#if stackBase && onShowStackParent}
    <button
      type="button"
      class="branch-capsule stack-parent-link"
      title={capsuleTitle}
      aria-label={capsuleTitle}
      onpointerdown={(event) => (capsulePointerType = event.pointerType)}
      onclick={showStackParent}
    >
      {@render capsuleText()}
    </button>
  {:else}
    <span class="branch-capsule" title={capsuleTitle}>
      {@render capsuleText()}
    </span>
  {/if}
{/snippet}

{#snippet parentPill()}
  {#if baseBranch}
    {#if parentAheadCount > 0 && branchId}
      <ParentBranchCommitsHover {branchId} {baseBranch} count={parentAheadCount}>
        {@render capsule()}
      </ParentBranchCommitsHover>
    {:else}
      {@render capsule()}
    {/if}
    {#if parentAheadCount > 0 && onRebase}
      <span class="inline-flex touch-hit-group" transition:slide={{ axis: 'x', duration: 150 }}>
        <span
          class="inline-flex"
          title={rebaseDisabledReason ??
            restack?.title ??
            `Rebase onto parent. ${MERGES_LINEARISED}`}
        >
          <Button
            variant="outline"
            size="xs"
            disabled={!!rebaseDisabledReason}
            onclick={onRebase}
            class={cn('touch-hit h-[22px]', onRebaseAndForcePush && 'rounded-r-none')}
            >{restack ? 'Restack' : 'Rebase'}</Button
          >
        </span>
        {#if onRebaseAndForcePush}
          <!-- Joined to the Rebase button: the chevron shares its outline and
               height, with the touching corners squared and the border
               overlapped so the pair reads as one control. The title sits on
               a wrapping span, as on the Rebase button, because browsers
               don't reliably show tooltips on a disabled element. -->
          <DropdownMenu.Root>
            <span class="inline-flex -ml-px" title={rebaseDisabledReason ?? 'More rebase options'}>
              <DropdownMenu.Trigger
                class={cn(
                  buttonVariants({ variant: 'outline', size: 'xs' }),
                  'touch-hit h-[22px] w-[18px] rounded-l-none px-0'
                )}
                disabled={!!rebaseDisabledReason}
                aria-label="More rebase options"
              >
                <ChevronDown size={12} />
              </DropdownMenu.Trigger>
            </span>
            <DropdownMenu.Content align="end" sideOffset={4} class="min-w-[200px]">
              <DropdownMenu.Item
                title={`${restack ? 'Restack' : 'Rebase'} onto parent, then force push the rewritten branch to origin once the rebase succeeds.`}
                onSelect={() => onRebaseAndForcePush()}
              >
                {restack ? 'Restack and force push' : 'Rebase and force push'}
              </DropdownMenu.Item>
            </DropdownMenu.Content>
          </DropdownMenu.Root>
        {/if}
      </span>
    {/if}
    <StackChips chips={stackChips} onAction={onStackChipAction} />
  {/if}
{/snippet}

{#snippet refreshStatus()}
  {#if refreshingGitState}
    <Spinner size={10} />
  {:else if fetchError}
    <span class="fetch-error" title={fetchError} transition:slide={{ axis: 'x', duration: 150 }}>
      <AlertTriangle size={12} />
    </span>
  {/if}
{/snippet}

<div class="header-left">
  {#if repoLabel && leadWithBranch}
    <span class="repo-name" title={branchTitle}>{branchLabel}</span>
    <div class="header-meta">
      <span class="repo-context"
        ><RepoLabel
          githubRepo={repoLabel.headRepo ?? repoLabel.githubRepo}
          subpath={repoLabel.subpath}
        /></span
      >
      {@render parentPill()}
      {#if warning}
        <span class="branch-warning" title={warning}>
          <AlertTriangle size={12} />
          <span>{warning}</span>
        </span>
      {/if}
      {@render refreshStatus()}
    </div>
  {:else if repoLabel}
    <span class="repo-name"
      ><RepoLabel
        githubRepo={repoLabel.headRepo ?? repoLabel.githubRepo}
        subpath={repoLabel.subpath}
      /></span
    >
    <div class="header-meta">
      <span class="branch-capsule" title={branchTitle}>{branchLabel}</span>
      {#if baseBranch}
        <ChevronRight size={12} />
      {/if}
      {@render parentPill()}
      {#if warning}
        <span class="branch-warning" title={warning}>
          <AlertTriangle size={12} />
          <span>{warning}</span>
        </span>
      {/if}
      {@render refreshStatus()}
    </div>
  {:else}
    <span class="repo-name" title={branchTitle}>{branchLabel}</span>
    {#if baseBranch || warning || refreshingGitState || fetchError}
      <div class="header-meta">
        {@render parentPill()}
        {#if warning}
          <span class="branch-warning" title={warning}>
            <AlertTriangle size={12} />
            <span>{warning}</span>
          </span>
        {/if}
        {@render refreshStatus()}
      </div>
    {/if}
  {/if}
</div>

<style>
  .header-left {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
    flex: 1 1 240px;
  }

  .repo-name {
    display: block;
    font-size: var(--size-md);
    font-weight: 600;
    color: var(--text-primary);
    letter-spacing: -0.01em;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .header-meta {
    display: flex;
    align-items: center;
    gap: 5px;
    min-width: 0;
    overflow: hidden;
    font-size: var(--size-xs);
  }

  .header-meta :global(svg) {
    flex-shrink: 0;
    color: var(--text-faint);
  }

  /* The repo under a branch-led title: it gives way before the base capsule
     and the Rebase button do. */
  .repo-context {
    flex: 0 1 auto;
    min-width: 0;
    color: var(--text-muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .repo-context :global(.repo-label-emphasis) {
    color: var(--text-secondary);
  }

  .branch-capsule {
    display: inline-block;
    padding: 2px 8px;
    border-radius: 999px;
    background: none;
    border: 1px solid var(--border-subtle);
    color: var(--text-muted);
    font-size: var(--size-xs);
    max-width: 240px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  /* The stack icon sits in the capsule's text line, so the capsule keeps
     its height and its ellipsis. */
  .branch-capsule :global(.stack-icon) {
    display: inline-block;
    margin-right: 4px;
    vertical-align: -1px;
  }

  /* The base capsule of a branch stacked on a project branch: a button that
     brings the parent's card into view. */
  .stack-parent-link {
    font-family: inherit;
    line-height: inherit;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      color 0.12s ease;
  }

  @media (hover: hover) {
    .stack-parent-link:hover {
      border-color: var(--border-emphasis);
      color: var(--text-secondary);
    }
  }

  /* Drawn inside the capsule: the meta line clips what overflows it. */
  .stack-parent-link:focus-visible {
    outline: 2px solid var(--ui-accent);
    outline-offset: -2px;
  }

  .ahead-count {
    font-weight: 600;
    color: var(--ui-accent);
  }

  .ahead-count.provisional {
    opacity: 0.6;
  }

  .branch-warning {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    min-width: 0;
    max-width: 180px;
    color: var(--ui-warning, var(--status-modified));
    overflow: hidden;
    white-space: nowrap;
  }

  .branch-warning span {
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .fetch-error {
    display: inline-flex;
    align-items: center;
    color: var(--ui-warning, var(--status-modified));
  }
</style>
