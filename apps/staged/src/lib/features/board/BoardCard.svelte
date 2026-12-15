<!--
  BoardCard.svelte — a project on the board: its status icon and name, the
  activity indicator (running, unread, …), and its repos with chips for the
  tags its column and icon don't already show. A column stands for the card's
  tag in the board's group, so that group's chip is the one left out; a card
  under "No ‹group›" has no such tag and shows every chip. Clicking opens the
  project; the context menu is the grid card's, plus "Move to" for the
  board's group.

  With a fine pointer on the desktop layout, a press that travels drags the
  card to another column (boardCardDrag); one that doesn't is still a click.
  A search hides the card rather than unmounting it.
-->
<script module lang="ts">
  import type { Project } from '../../types';

  /** What every card on a board shares, from ProjectsBoard. */
  export interface BoardCardHandlers {
    /** The card being dragged, if any. */
    readonly draggingId: string | null;
    open(projectId: string): void;
    /** A pointer went down on a card: the start of a click, or of a drag. */
    press(projectId: string, event: PointerEvent): void;
    remove(project: Project): void;
    /** A "Move to" pick changed the card's column. */
    moved(projectId: string): void;
    /**
     * A pick in the card's menu is about to change the project's tag in
     * another group than the board's. The card stays in its column, but the
     * sort can move it there and the tag chips can take it off the board.
     */
    groupTagChanging(projectId: string): void;
    /** The card's menu has closed and is handing focus back. */
    menuClosed(): void;
  }
</script>

<script lang="ts">
  import * as ContextMenu from '$lib/components/ui/context-menu';
  import type { TagGroup } from '../../types';
  import { projectsDataStore } from '../../stores/projectsData.svelte';
  import { projectDisplayName } from '../../shared/utils';
  import { getProjectStatus } from '../projects/projectStatus';
  import { workspaceLifecycle } from '../projects/workspaceLifecycle.svelte';
  import ProjectCardMenuContent from '../projects/ProjectCardMenuContent.svelte';
  import ProjectCardStatusIndicator from '../projects/ProjectCardStatusIndicator.svelte';
  import ProjectCardLabels from '../projects/ProjectCardLabels.svelte';
  import ProjectStatusIcon from '../projects/ProjectStatusIcon.svelte';
  import RemoteProjectIcon from '../projects/RemoteProjectIcon.svelte';

  interface Props {
    project: Project;
    group: TagGroup;
    /** False while a search rules the card out. */
    visible: boolean;
    handlers: BoardCardHandlers;
  }

  let { project, group, visible, handlers }: Props = $props();

  let branches = $derived(projectsDataStore.branchesByProject.get(project.id) ?? []);
  let status = $derived(
    getProjectStatus(
      project.id,
      projectsDataStore.deletingProjectNames,
      branches,
      workspaceLifecycle.getWorktreeErrors(),
      projectsDataStore.transferringProjects
    )
  );
</script>

<div class="board-card-wrapper" hidden={!visible}>
  <ContextMenu.Root>
    <ContextMenu.Trigger class="contents">
      <button
        type="button"
        class="board-card"
        class:dragging={handlers.draggingId === project.id}
        data-board-card={project.id}
        onpointerdown={(event) => handlers.press(project.id, event)}
        ondragstart={(event) => event.preventDefault()}
        onclick={() => handlers.open(project.id)}
      >
        <ProjectCardStatusIndicator projectId={project.id} {status} />
        <div class="board-card-header">
          <ProjectStatusIcon
            {project}
            {branches}
            hydrated={projectsDataStore.isProjectHydrated(project.id)}
            size={14}
          />
          <span class="board-card-name">{projectDisplayName(project)}</span>
        </div>
        <div class="board-card-footer">
          {#if project.location === 'remote'}
            <RemoteProjectIcon size={12} />
          {/if}
          <ProjectCardLabels
            {project}
            repos={projectsDataStore.reposByProject.get(project.id) ?? []}
            {branches}
            excludeTagGroupId={group.id}
          />
        </div>
      </button>
    </ContextMenu.Trigger>
    <ProjectCardMenuContent
      {project}
      transferring={status.kind === 'transferring'}
      onRemove={() => handlers.remove(project)}
      moveToGroup={group}
      onMoved={(projectId) => handlers.moved(projectId)}
      onGroupTagChange={(projectId) => handlers.groupTagChanging(projectId)}
      onCloseAutoFocus={() => handlers.menuClosed()}
    />
  </ContextMenu.Root>
</div>

<style>
  .board-card-wrapper {
    display: flex;
    flex-direction: column;
  }

  /* The display above outranks the UA's [hidden] rule. */
  .board-card-wrapper[hidden] {
    display: none;
  }

  .board-card {
    position: relative;
    display: flex;
    flex-direction: column;
    gap: 6px;
    text-align: left;
    background: var(--bg-primary);
    border: none;
    border-radius: 8px;
    padding: 10px 12px;
    color: inherit;
    font-size: var(--size-sm);
    cursor: pointer;
    transition:
      background-color 0.15s ease,
      opacity 0.15s ease;
    /* As the grid's cards: skip style, layout and paint for cards out of
       view (below the fold, or in a column scrolled off to the side). On the
       button, so its paint containment doesn't clip the focus ring. */
    content-visibility: auto;
    contain-intrinsic-size: auto 46px;
  }

  @media (hover: hover) {
    .board-card:hover {
      background-color: var(--bg-hover);
    }
  }

  /* A file drag resting on the card (shared/springLoad.ts; ProjectsBoard
     registers the cards), as on the grid's cards. Set from script. */
  .board-card:global([data-spring-loaded='on']) {
    background-color: var(--bg-hover);
    box-shadow: inset 0 0 0 1px var(--ui-accent);
  }

  /* Left behind while its copy is in hand (BoardDragGhost). */
  .board-card.dragging {
    opacity: 0.4;
  }

  .board-card-header {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    padding-right: 18px;
    color: var(--text-primary);
    font-weight: 600;
  }

  .board-card-header :global(svg) {
    flex-shrink: 0;
  }

  .board-card-name {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .board-card-footer {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    color: var(--text-muted);
    font-size: var(--size-xs);
  }

  .board-card-footer :global(.card-labels) {
    font-size: var(--size-xs);
  }

  .board-card :global(.status-indicator) {
    top: 12px;
    right: 10px;
  }
</style>
