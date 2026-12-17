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

  A column mounts only the cards near the part of it in view (boardWindow),
  so a card comes and goes as the page scrolls. While it is mounted the
  board keeps its height, which is the room the column leaves for it while
  it is not.

  The card is a plain box on purpose: not positioned, and with no containment
  or `content-visibility`. WebKit paints a strip of the page past each edge
  of the view ahead of time, and a scroll brings it in before the page has
  drawn its next frame. A card with either of those was left out of that
  strip, and came in as bare column for the few frames a fast scroll ran
  ahead of the page (boardCardPaint.test.ts has what was measured). The
  status indicator needs a positioned box, and has one of no height
  (`.board-card-corner`).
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
    /** An action for the card's button: the board keeps its height (boardWindow). */
    sized(node: HTMLElement, projectId: string): { destroy(): void };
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
    handlers: BoardCardHandlers;
  }

  let { project, group, handlers }: Props = $props();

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

<div class="board-card-wrapper">
  <ContextMenu.Root lazy>
    <ContextMenu.Trigger class="contents">
      <button
        type="button"
        class="board-card"
        class:dragging={handlers.draggingId === project.id}
        data-board-card={project.id}
        use:handlers.sized={project.id}
        onpointerdown={(event) => handlers.press(project.id, event)}
        ondragstart={(event) => event.preventDefault()}
        onclick={() => handlers.open(project.id)}
      >
        <div class="board-card-corner">
          <ProjectCardStatusIndicator projectId={project.id} {status} />
        </div>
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

  /* No `position`, containment or `content-visibility` here: see the top of
     the file. */
  .board-card {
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
  }

  /* The positioned box the status indicator needs, in the card's top right
     corner: as wide as the card inside its padding, no height, and the
     margin takes back the gap a row of the card would get, so the card is
     laid out as if it weren't there. A stacking context, so the indicator's
     z-index stays the card's business. */
  .board-card-corner {
    position: relative;
    z-index: 0;
    height: 0;
    margin-bottom: -6px;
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

  /* 12px down and 10px in from the card's corner, from a box that starts
     inside the card's padding (10px 12px). */
  .board-card :global(.status-indicator) {
    top: 2px;
    right: -2px;
  }
</style>
