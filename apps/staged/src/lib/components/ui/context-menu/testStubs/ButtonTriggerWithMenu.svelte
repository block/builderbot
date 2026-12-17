<!-- A context menu whose trigger is the row itself: a button given the
     trigger's props through `child`, with no element round it, as a sidebar
     project row is. The field beside it is somewhere else for focus to be. -->
<script lang="ts">
  import * as ContextMenu from '$lib/components/ui/context-menu';

  let {
    focusOnClose,
    onCloseAutoFocus,
  }: {
    focusOnClose?: 'default' | 'previous';
    onCloseAutoFocus?: (event: Event) => void;
  } = $props();
</script>

<input data-testid="field" />
<ContextMenu.Root lazy>
  <ContextMenu.Trigger>
    {#snippet child({ props })}
      <button {...props} tabindex={null} data-testid="row">Row</button>
    {/snippet}
  </ContextMenu.Trigger>
  <ContextMenu.Content {focusOnClose} {onCloseAutoFocus}>
    <ContextMenu.Item>Remove</ContextMenu.Item>
  </ContextMenu.Content>
</ContextMenu.Root>
