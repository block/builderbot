<!-- A context menu with one item, opened from a trigger wrapping one row, as
     the project card, sidebar row and board card are. -->
<script lang="ts">
  import * as ContextMenu from '$lib/components/ui/context-menu';

  let {
    open = $bindable(false),
    disabled = false,
    lazy = false,
    onpointerdown,
    onCloseAutoFocus,
  }: {
    open?: boolean;
    disabled?: boolean;
    lazy?: boolean;
    onpointerdown?: (event: PointerEvent) => void;
    onCloseAutoFocus?: (event: Event) => void;
  } = $props();
</script>

<ContextMenu.Root bind:open {lazy}>
  <ContextMenu.Trigger {disabled} {onpointerdown}>
    <div data-testid="row"><span data-testid="label">Row</span></div>
  </ContextMenu.Trigger>
  <ContextMenu.Content {onCloseAutoFocus}>
    <ContextMenu.Item>Remove</ContextMenu.Item>
  </ContextMenu.Content>
</ContextMenu.Root>
