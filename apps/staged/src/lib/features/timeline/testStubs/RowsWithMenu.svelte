<!-- Plain rows inside one TimelineContextMenu, each with the action a test
     gives it: for what the menu shows for a row, without the real rows. -->
<script lang="ts">
  import TimelineContextMenu, {
    type TimelineContextMenuAction,
  } from '../TimelineContextMenu.svelte';

  let { actions }: { actions: TimelineContextMenuAction[] } = $props();
</script>

<TimelineContextMenu {actions}>
  <div class="timeline">
    {#each actions as action (action.key)}
      <div data-timeline-context-menu-key={action.key}>{action.key}</div>
    {/each}
  </div>
</TimelineContextMenu>
