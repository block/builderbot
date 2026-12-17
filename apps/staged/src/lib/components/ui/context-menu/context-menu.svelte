<script lang="ts">
  import { ContextMenu as ContextMenuPrimitive } from 'bits-ui';
  import { setMenuRoot } from '$lib/components/ui/menu-sheet/menu-close-context.js';
  import { setContextMenuMount } from './lazy-mount-context.js';

  let {
    open = $bindable(false),
    onOpenChange,
    lazy = false,
    ...restProps
  }: ContextMenuPrimitive.RootProps & {
    /**
     * Leave the content unmounted until the menu first opens. For a menu
     * repeated per row of a long list: bits-ui's portal keeps about 13 anchor
     * nodes in `#portal-root` for every closed menu, and WebKit's cost to add
     * or remove a node there grows with the number already in it, so mounting
     * and tearing down the list turns quadratic.
     *
     * The content mounts in the same update that opens the menu, so the
     * right-click, long press or menu key that first asks for it also shows
     * it. Once mounted it stays, as a menu that was never lazy does: closing
     * needs the content for its exit animation and to hand focus back.
     */
    lazy?: boolean;
  } = $props();

  // The sheet-mode content's scrim closes the menu through here; mirror
  // bits-ui's own close so a consumer's onOpenChange still fires.
  setMenuRoot({
    close() {
      if (!open) return;
      open = false;
      onOpenChange?.(false);
    },
  });

  // Latched, not read off `open` alone: the content has to outlive the close
  // (see `lazy`). An effect, so a menu its owner opens through `bind:open`
  // is latched like one opened from the trigger.
  let opened = $state(false);
  $effect.pre(() => {
    if (open) opened = true;
  });
  setContextMenuMount({
    get mounted() {
      return !lazy || open || opened;
    },
  });
</script>

<ContextMenuPrimitive.Root bind:open {onOpenChange} {...restProps} />
