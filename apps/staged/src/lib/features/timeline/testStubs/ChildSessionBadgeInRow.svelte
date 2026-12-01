<!-- A ChildSessionBadge inside a clickable element, as TimelineRow holds it:
     the row body's own click handler sits above the badge. Svelte delegates
     click handlers to the mount root, so only another Svelte handler shows
     whether the badge kept its click to itself. -->
<script lang="ts">
  import type { ComponentProps } from 'svelte';
  import ChildSessionBadge from '../ChildSessionBadge.svelte';

  let {
    onRowClick,
    ...badge
  }: ComponentProps<typeof ChildSessionBadge> & { onRowClick: () => void } = $props();
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div data-testid="row" onclick={onRowClick}>
  <ChildSessionBadge {...badge} />
</div>
