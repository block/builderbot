import { getContext, setContext } from 'svelte';

/**
 * Whether a context menu's content is mounted yet. A `lazy` Root (see
 * context-menu.svelte) answers false until the menu first opens; the Content
 * wrapper reads it to decide whether to render its portal at all.
 */
export interface ContextMenuMount {
  readonly mounted: boolean;
}

const KEY = Symbol('context-menu-mount');

export function setContextMenuMount(mount: ContextMenuMount): void {
  setContext(KEY, mount);
}

/** Undefined outside a `ContextMenu.Root`. */
export function getContextMenuMount(): ContextMenuMount | undefined {
  return getContext<ContextMenuMount | undefined>(KEY);
}
