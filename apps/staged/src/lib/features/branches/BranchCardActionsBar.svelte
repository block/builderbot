<!--
  BranchCardActionsBar.svelte - Header actions bar for a branch card

  Displays running action pills, a button/pill per pinned action, and the
  "more" dropdown menu with Actions and Open In submenus.

  The action-running machinery (state machine, pills, pinned buttons, Actions
  submenu, output modal plumbing) is the shared ActionRunner from the actions
  feature, scoped here to the branch id.
-->
<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import GitBranchPlus from '@lucide/svelte/icons/git-branch-plus';
  import Layers from '@lucide/svelte/icons/layers';
  import Copy from '@lucide/svelte/icons/copy';
  import FolderInput from '@lucide/svelte/icons/folder-input';
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import MoreVertical from '@lucide/svelte/icons/more-vertical';
  import ActionOutputModal from '../actions/ActionOutputModal.svelte';
  import ActionsSubmenu from '../actions/ActionsSubmenu.svelte';
  import PinnedActionButton from '../actions/PinnedActionButton.svelte';
  import RunningActionPills from '../actions/RunningActionPills.svelte';
  import { ActionRunner } from '../actions/actionRunner.svelte';
  import type { MenuItem } from '../actions/actionMenu';
  import { MERGES_LINEARISED, type RestackAction } from './stackFlags';
  import type { UnlistenFn } from '../../transport';
  import type { Branch, ProjectRepo } from '../../types';
  import * as commands from '../../api/commands';
  import { runBranchAction, listenToRepoActionsDetection } from '../actions/actions';
  import { getAvailableOpeners, openInApp, copyPathToClipboard, type OpenerApp } from './branch';
  import { bloxEnv } from '../../stores/bloxEnv.svelte';
  import { getPreferredAgent } from '../settings/preferences.svelte';
  import { agentState } from '../agents/agent.svelte';
  import * as DropdownMenu from '$lib/components/ui/dropdown-menu';
  import RenameBranchDialog from './RenameBranchDialog.svelte';
  import MoveBranchDialog from './MoveBranchDialog.svelte';
  import { onViewHidden } from '../layout/navigation.svelte';

  interface Props {
    branch: Branch;
    repoLabel?: ProjectRepo | null;
    isLocal: boolean;
    isRemote: boolean;
    isSettingUp: boolean;
    remoteWorkspaceStatus: string | null;
    onDelete?: () => void;
    onRename?: (branchName: string) => void | Promise<void>;
    /** The `origin/…` ref the branch keeps pushing to after a rename, for the
     *  rename dialog's hint; `null` when a rename simply moves the target. */
    renameRemoteRef?: string | null;
    onMove?: (targetProjectId: string) => void | Promise<void>;
    /** Open "Change Base…" for this branch. The menu item is left out when
     *  this is. */
    onChangeBase?: () => void;
    /** Add another branch of this branch's repository to the project. The
     *  menu item is left out when this is. */
    onAddBranch?: () => void;
    /** Add a new branch stacked on this one. The menu item is left out when
     *  this is. */
    onNewBranchOnTop?: () => void;
    /** Why this branch can take no branch on top (see
     *  `newBranchOnTopBlocker`). The menu item is disabled with it. */
    newBranchOnTopBlocker?: string | null;
    onNoteCreated?: () => void;
    onRebaseBranch?: () => void;
    onSquashCommits?: () => void;
    /** Rebase/Squash queue behind running sessions, so this covers only the
     *  cases where they can't run at all (detached HEAD, wrong branch). */
    rebaseSquashDisabled?: boolean;
    /** A rebase is already queued or running, which disables only Rebase: a
     *  second request wouldn't dedupe against a *running* rebase, it would land
     *  a redundant one behind it. Squash still queues normally. */
    rebaseAlreadyInFlight?: boolean;
    /** Set while the branch carries commits of its parent: its rebase is a
     *  restack, and it cannot be squashed until then (see `restackAction`). */
    restack?: RestackAction | null;
    /** Why the branch cannot be squashed yet although its rebase is a plain
     *  one (see `unshownSquashBlock`). Squash is disabled with it. */
    squashBlockedReason?: string | null;
    /** Open "Restack Children…": restack and force-push the branches
     *  stacked on this one. The menu item is left out when this is, which
     *  is when nothing is stacked on the branch. */
    onRestackChildren?: () => void;
    commitCount?: number;
  }

  let {
    branch,
    repoLabel = null,
    isLocal,
    isRemote,
    isSettingUp,
    remoteWorkspaceStatus,
    onDelete,
    onRename,
    renameRemoteRef = null,
    onMove,
    onChangeBase,
    onAddBranch,
    onNewBranchOnTop,
    newBranchOnTopBlocker = null,
    onNoteCreated,
    onRebaseBranch,
    onSquashCommits,
    rebaseSquashDisabled = false,
    rebaseAlreadyInFlight = false,
    restack = null,
    squashBlockedReason = null,
    onRestackChildren,
    commitCount = 0,
  }: Props = $props();

  // =========================================================================
  // Remote endpoint URL rewriting
  // =========================================================================
  let canResolveEndpoint = $derived(!isRemote || !!branch.workstationId);

  function getEndpointCopyUrl(endpoint: string): string {
    if (!isRemote) return endpoint;
    if (!canResolveEndpoint) return endpoint;
    try {
      const parsed = new URL(endpoint);
      const port = parsed.port || (parsed.protocol === 'https:' ? '443' : '80');
      const path = parsed.pathname + parsed.search + parsed.hash;
      const domain =
        bloxEnv.value === 'staging' ? 'blox.stage.blox.sqprod.co' : 'blox.blox.sqprod.co';
      return `https://workstation-${branch.workstationId}-${port}--${domain}${path}`;
    } catch {
      return endpoint;
    }
  }

  // Actions state — the shared runner, scoped to this branch's id
  const runner = new ActionRunner({
    getScopeId: () => branch.id,
    loadActions: () => commands.listProjectActions(branch.projectId, branch.projectRepoId),
    run: (actionId) =>
      runBranchAction(branch.id, actionId, getPreferredAgent(agentState.providers) ?? undefined),
  });

  let renameDialogOpen = $state(false);
  let moveDialogOpen = $state(false);

  // Off screen (home shown over the project, or parked under settings / the
  // diff view), these would stay open on top.
  onViewHidden(() => {
    renameDialogOpen = false;
    moveDialogOpen = false;
    runner.closeOutputModal();
  });

  // More menu state
  let openerApps = $state<OpenerApp[]>([]);

  let unlistenRepoActionsDetection: UnlistenFn | null = null;

  function handleActionsChanged(event: CustomEvent) {
    if (!event.detail?.projectId || event.detail?.projectId === branch.projectId) {
      runner.loadActions();
    }
  }

  $effect(() => runner.subscribe());

  onMount(() => {
    runner.loadActions();
    runner.loadRunningActions();
    getAvailableOpeners().then((apps) => (openerApps = apps));
    window.addEventListener('project-actions-changed', handleActionsChanged as EventListener);

    unlistenRepoActionsDetection = listenToRepoActionsDetection((event) => {
      if (!event.detecting) {
        runner.loadActions();
      }
    });
  });

  onDestroy(() => {
    unlistenRepoActionsDetection?.();
    window.removeEventListener('project-actions-changed', handleActionsChanged as EventListener);
  });

  async function handleOpenInApp(appId: string) {
    if (branch.worktreePath) {
      await openInApp(branch.worktreePath, appId);
    }
  }

  async function handleCopyPath() {
    if (branch.worktreePath) {
      await copyPathToClipboard(branch.worktreePath);
    }
  }

  function handleDeleteFromMenu() {
    onDelete?.();
  }

  function handleRenameFromMenu() {
    renameDialogOpen = true;
  }

  function handleMoveFromMenu() {
    moveDialogOpen = true;
  }

  const terminalAppIds = new Set([
    'terminal',
    'warp',
    'iterm',
    'hyper',
    'kitty',
    'alacritty',
    'ghostty',
  ]);
  const fileBrowserAppIds = new Set(['finder']);

  function buildOpenInMenuItems(): MenuItem[] {
    const terminals: MenuItem[] = [];
    const editors: MenuItem[] = [];
    const fileBrowsers: MenuItem[] = [];

    for (const app of openerApps) {
      const item: MenuItem = {
        type: 'action',
        label: app.name,
        iconSrc: app.icon ?? undefined,
        onSelect: () => handleOpenInApp(app.id),
      };
      if (terminalAppIds.has(app.id)) {
        terminals.push(item);
      } else if (fileBrowserAppIds.has(app.id)) {
        fileBrowsers.push(item);
      } else {
        editors.push(item);
      }
    }

    const sortByLabel = (a: MenuItem, b: MenuItem) =>
      (a.type === 'action' ? a.label : '').localeCompare(b.type === 'action' ? b.label : '');

    const items: MenuItem[] = [];
    if (terminals.length > 0) items.push(...terminals.sort(sortByLabel));
    if (editors.length > 0) {
      if (items.length > 0) items.push({ type: 'separator' });
      items.push(...editors.sort(sortByLabel));
    }
    if (fileBrowsers.length > 0) {
      if (items.length > 0) items.push({ type: 'separator' });
      items.push(...fileBrowsers.sort(sortByLabel));
    }

    if (items.length > 0) items.push({ type: 'separator' });
    items.push({
      type: 'action',
      label: 'Copy Path',
      icon: Copy,
      onSelect: handleCopyPath,
    });

    return items;
  }

  let openInMenuItems = $derived.by(() =>
    isLocal && branch.worktreePath && openerApps.length > 0 ? buildOpenInMenuItems() : []
  );
</script>

<!-- Running actions (excluding pinned ones), then a button per pinned action -->
{#if isLocal || (isRemote && remoteWorkspaceStatus === 'running')}
  <RunningActionPills {runner} />
  {#each runner.pinnedActions as action (action.id)}
    <PinnedActionButton
      {runner}
      {action}
      show={!isSettingUp}
      {canResolveEndpoint}
      {getEndpointCopyUrl}
    />
  {/each}
{/if}
{#snippet renderSubItems(items: MenuItem[])}
  {#each items as item, i (i)}
    {#if item.type === 'separator'}
      <DropdownMenu.Separator />
    {:else if item.type === 'action'}
      <DropdownMenu.Item disabled={item.disabled} onSelect={item.onSelect}>
        {#if item.icon}
          {@const Icon = item.icon}
          <Icon size={14} />
        {:else if item.iconSrc}
          <img src={item.iconSrc} alt="" width="14" height="14" class="shrink-0 rounded-[3px]" />
        {/if}
        {item.label}
      </DropdownMenu.Item>
    {/if}
  {/each}
{/snippet}

<DropdownMenu.Root>
  <DropdownMenu.Trigger
    class="touch-hit inline-flex h-7 w-7 items-center justify-center rounded-md text-[var(--text-faint)] transition-colors hover:bg-[var(--bg-hover)] hover:text-foreground focus-visible:bg-[var(--bg-hover)] focus-visible:text-foreground focus-visible:outline-none data-[state=open]:bg-[var(--bg-hover)] data-[state=open]:text-foreground disabled:cursor-not-allowed disabled:opacity-45"
    aria-label="More options"
    title="More options"
  >
    <MoreVertical size={16} />
  </DropdownMenu.Trigger>
  <DropdownMenu.Content align="end" sideOffset={4} class="min-w-[160px]">
    {#if !isSettingUp}
      {#if isRemote && branch.workspaceName}
        <DropdownMenu.Item
          onSelect={() => {
            navigator.clipboard.writeText(branch.workspaceName!);
          }}
        >
          <Copy size={14} /> Copy Workspace Name
        </DropdownMenu.Item>
      {/if}
      <ActionsSubmenu {runner} />
      {#if isLocal && branch.worktreePath && openerApps.length > 0}
        <DropdownMenu.Separator />
        <DropdownMenu.Sub>
          <DropdownMenu.SubTrigger>
            <ExternalLink size={14} /> Open In
          </DropdownMenu.SubTrigger>
          <DropdownMenu.SubContent class="min-w-[160px]">
            {@render renderSubItems(openInMenuItems)}
          </DropdownMenu.SubContent>
        </DropdownMenu.Sub>
      {:else if isLocal && branch.worktreePath}
        <DropdownMenu.Separator />
        <DropdownMenu.Item onSelect={handleCopyPath}>
          <Copy size={14} /> Copy Worktree Path
        </DropdownMenu.Item>
      {/if}
      <DropdownMenu.Separator />
      <DropdownMenu.Item onSelect={handleRenameFromMenu}>
        <GitBranch size={14} /> Rename Branch
      </DropdownMenu.Item>
      {#if isLocal}
        <DropdownMenu.Item onSelect={handleMoveFromMenu}>
          <FolderInput size={14} /> Move to Project…
        </DropdownMenu.Item>
      {/if}
      {#if onChangeBase}
        <DropdownMenu.Item
          title="Base this branch on another branch. Its open pull request is retargeted on GitHub first."
          onSelect={() => onChangeBase()}
        >
          <GitBranch size={14} /> Change Base…
        </DropdownMenu.Item>
      {/if}
      {#if onAddBranch}
        <DropdownMenu.Item
          title="Add another branch of this repository to the project, in its own worktree."
          onSelect={() => onAddBranch()}
        >
          <GitBranchPlus size={14} /> Add Branch…
        </DropdownMenu.Item>
      {/if}
      {#if onNewBranchOnTop}
        <DropdownMenu.Item
          disabled={newBranchOnTopBlocker !== null}
          title={newBranchOnTopBlocker ??
            'Add a branch stacked on this one: it starts from this branch on origin, in its own worktree.'}
          onSelect={() => onNewBranchOnTop()}
        >
          <Layers size={14} /> New Branch on Top…
        </DropdownMenu.Item>
      {/if}
      <DropdownMenu.Item
        disabled={rebaseSquashDisabled || rebaseAlreadyInFlight}
        title={restack?.title ?? `Rebase onto the base branch. ${MERGES_LINEARISED}`}
        onSelect={() => onRebaseBranch?.()}
      >
        <GitBranch size={14} />
        {restack ? 'Restack Branch' : 'Rebase Branch'}
      </DropdownMenu.Item>
      {#if onRestackChildren}
        <DropdownMenu.Item
          title="Restack and force-push the branches stacked on this one, each once the branch under it has been pushed. Nothing is queued until you confirm."
          onSelect={() => onRestackChildren()}
        >
          <Layers size={14} /> Restack Children…
        </DropdownMenu.Item>
      {/if}
      {#if commitCount >= 2}
        <DropdownMenu.Item
          disabled={rebaseSquashDisabled || !!restack || !!squashBlockedReason}
          title={restack?.squashBlockedReason ?? squashBlockedReason ?? undefined}
          onSelect={() => onSquashCommits?.()}
        >
          <GitBranch size={14} /> Squash Commits
        </DropdownMenu.Item>
      {/if}
      <DropdownMenu.Separator />
    {/if}
    <DropdownMenu.Item variant="destructive" onSelect={handleDeleteFromMenu}>
      <Trash2 size={14} /> Delete Branch
    </DropdownMenu.Item>
  </DropdownMenu.Content>
</DropdownMenu.Root>

<RenameBranchDialog
  bind:open={renameDialogOpen}
  branchName={branch.branchName}
  remoteRef={renameRemoteRef}
  {onRename}
/>

<MoveBranchDialog bind:open={moveDialogOpen} {branch} {repoLabel} {onMove} />

<ActionOutputModal
  open={runner.outputModal !== null}
  executionId={runner.outputModal?.executionId ?? ''}
  branchId={branch.id}
  actionName={runner.outputModal?.actionName ?? ''}
  isStopping={runner.outputModal?.isStopping}
  onClose={() => runner.closeOutputModal()}
  onRunAgain={() => runner.runAgain()}
  {onNoteCreated}
/>
