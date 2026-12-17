<!--
  Spinners inside a workspace layer the test controls, the way
  WorkspaceLayer.svelte provides one: `active` and `parked` are the layer's
  two sources, `shown` mounts and unmounts the spinners themselves and
  `size` is theirs.
-->
<script lang="ts">
  import {
    createWorkspaceLayerState,
    setWorkspaceLayer,
  } from '../../features/layout/workspaceLayer';
  import Spinner from '../Spinner.svelte';

  let { count = 1, size: initialSize = 14 }: { count?: number; size?: number } = $props();

  // svelte-ignore state_referenced_locally
  let size = $state(initialSize);

  let active = $state(true);
  let parked = $state(false);
  let shown = $state(true);

  setWorkspaceLayer(
    createWorkspaceLayerState({
      active: () => active,
      parked: () => parked,
      activations: () => 0,
    })
  );

  export function setLayer(next: { active?: boolean; parked?: boolean }): void {
    active = next.active ?? active;
    parked = next.parked ?? parked;
  }

  export function setShown(next: boolean): void {
    shown = next;
  }

  export function setSize(next: number): void {
    size = next;
  }
</script>

{#if shown}
  {#each { length: count }, index (index)}
    <Spinner {size} />
  {/each}
{/if}
