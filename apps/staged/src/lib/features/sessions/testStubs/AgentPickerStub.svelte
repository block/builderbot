<!--
  Test stub for AcpConfigPicker: a button per agent id that reports it as the
  selection, the way the picker does when the user chooses an agent.
-->
<script lang="ts">
  let {
    onSelectionChange,
  }: {
    onSelectionChange?: (selection: { providerId: string; acpConfigSelection: null }) => void;
  } = $props();

  const agentIds = ['claude', 'amp'];
</script>

{#each agentIds as id (id)}
  <button
    type="button"
    data-testid="pick-agent-{id}"
    onclick={() => onSelectionChange?.({ providerId: id, acpConfigSelection: null })}>{id}</button
  >
{/each}
