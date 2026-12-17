<script lang="ts">
  import { ContextMenu as ContextMenuPrimitive } from 'bits-ui';
  import { onMount } from 'svelte';
  import { cn } from '$lib/components/utils.js';
  import ContextMenuPortal from './context-menu-portal.svelte';
  import MenuSheet from '$lib/components/ui/menu-sheet/menu-sheet.svelte';
  import { getMenuRoot } from '$lib/components/ui/menu-sheet/menu-close-context.js';
  import { getContextMenuMount } from './lazy-mount-context.js';
  import { viewport, watchViewport } from '$lib/shared/viewport.svelte';
  import type { ComponentProps } from 'svelte';
  import type { WithoutChildrenOrChild } from '$lib/components/utils.js';

  let {
    ref = $bindable(null),
    portalProps,
    class: className,
    children,
    focusOnClose = 'default',
    onOpenAutoFocus,
    onCloseAutoFocus,
    // Floating-only props, meaningless for the sheet's static content.
    side,
    sideOffset,
    align,
    alignOffset,
    arrowPadding,
    avoidCollisions,
    collisionBoundary,
    collisionPadding,
    customAnchor,
    hideWhenDetached,
    sticky,
    strategy,
    updatePositionStrategy,
    ...restProps
  }: ContextMenuPrimitive.ContentProps & {
    portalProps?: WithoutChildrenOrChild<ComponentProps<typeof ContextMenuPortal>>;
    /**
     * Where focus goes when the menu closes.
     *
     * `'previous'` sends it back to whatever had it when the menu opened, and
     * never to the trigger. It is for a trigger that is itself a Tab stop,
     * which a trigger rendered through `child` onto a button is: bits-ui
     * focuses such a trigger when its menu closes. The `display: contents`
     * wrapper a trigger renders otherwise is no Tab stop, so there bits-ui
     * already leaves focus to go back where it was, and `'previous'` makes a
     * menu without the wrapper close like one with it.
     */
    focusOnClose?: 'default' | 'previous';
  } = $props();

  // What had focus when the menu opened. Read in `onOpenAutoFocus`, which
  // bits-ui's focus scope calls straight after noting the same element for
  // its own return of focus, and under the same rule: the body is nothing to
  // return to.
  let focusedBefore: HTMLElement | SVGElement | null = null;
  const openAutoFocus: typeof onOpenAutoFocus = (event) => {
    const active = document.activeElement;
    focusedBefore =
      (active instanceof HTMLElement || active instanceof SVGElement) && active !== document.body
        ? active
        : null;
    onOpenAutoFocus?.(event);
  };
  // The caller's handler first, as bits-ui runs it. Left alone, bits-ui
  // would go on to focus a trigger that is a Tab stop; a prevented event
  // stops that, and stops the focus scope's own return with it, so the
  // return is made here, as the scope makes it.
  const closeAutoFocus: typeof onCloseAutoFocus = (event) => {
    onCloseAutoFocus?.(event);
    const before = focusedBefore;
    focusedBefore = null;
    if (focusOnClose !== 'previous' || event.defaultPrevented) return;
    event.preventDefault();
    if (before?.isConnected) before.focus({ preventScroll: true });
  };

  // Keep `viewport.sheetMenus` live even when the host screen never subscribed.
  onMount(() => watchViewport());

  const root = getMenuRoot();
  // A lazy Root keeps the portal, and the nodes it parks in `#portal-root`,
  // out of the document until the menu first opens.
  const menuMount = getContextMenuMount();
</script>

{#if menuMount?.mounted ?? true}
  <ContextMenuPortal {...portalProps}>
    {#if viewport.sheetMenus}
      <ContextMenuPrimitive.ContentStatic
        bind:ref
        data-slot="context-menu-content"
        onOpenAutoFocus={openAutoFocus}
        onCloseAutoFocus={closeAutoFocus}
        {...restProps}
      >
        {#snippet child({ props })}
          <MenuSheet {props} class={className} onDismiss={() => root?.close()}>
            {@render children?.()}
            {#snippet cancel()}
              <ContextMenuPrimitive.Item
                data-slot="context-menu-item"
                class="menu-sheet-cancel focus:bg-accent focus:text-accent-foreground relative flex cursor-default items-center outline-hidden select-none"
              >
                Cancel
              </ContextMenuPrimitive.Item>
            {/snippet}
          </MenuSheet>
        {/snippet}
      </ContextMenuPrimitive.ContentStatic>
    {:else}
      <ContextMenuPrimitive.Content
        bind:ref
        data-slot="context-menu-content"
        {side}
        {sideOffset}
        {align}
        {alignOffset}
        {arrowPadding}
        {avoidCollisions}
        {collisionBoundary}
        {collisionPadding}
        {customAnchor}
        {hideWhenDetached}
        {sticky}
        {strategy}
        {updatePositionStrategy}
        onOpenAutoFocus={openAutoFocus}
        onCloseAutoFocus={closeAutoFocus}
        class={cn(
          'data-open:animate-in data-closed:animate-out data-closed:fade-out-0 data-open:fade-in-0 data-closed:zoom-out-95 data-open:zoom-in-95 data-[side=bottom]:slide-in-from-top-2 data-[side=left]:slide-in-from-right-2 data-[side=right]:slide-in-from-left-2 data-[side=top]:slide-in-from-bottom-2 ring-foreground/10 bg-popover text-popover-foreground min-w-36 rounded-md p-1 shadow-md ring-1 duration-100 z-(--z-index-floating) overflow-x-hidden overflow-y-auto outline-none',
          className
        )}
        {...restProps}
      >
        {@render children?.()}
      </ContextMenuPrimitive.Content>
    {/if}
  </ContextMenuPortal>
{/if}
