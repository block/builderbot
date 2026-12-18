<!--
  A project card's status indicator inside a workspace layer the test
  controls, with a status the test can change in place, as a card's does.
-->
<script lang="ts">
  import { createWorkspaceLayerState, setWorkspaceLayer } from '../../layout/workspaceLayer';
  import ProjectCardStatusIndicator from '../ProjectCardStatusIndicator.svelte';
  import type { ProjectStatus } from '../projectStatus';

  let { status: initialStatus }: { status: ProjectStatus } = $props();

  // svelte-ignore state_referenced_locally
  let status = $state.raw(initialStatus);
  let active = $state(true);

  setWorkspaceLayer(
    createWorkspaceLayerState({
      active: () => active,
      parked: () => false,
      activations: () => 0,
    })
  );

  export function setStatus(next: ProjectStatus): void {
    status = next;
  }

  export function setLayerActive(next: boolean): void {
    active = next;
  }
</script>

<div class="card">
  <ProjectCardStatusIndicator projectId="p1" {status} />
</div>
