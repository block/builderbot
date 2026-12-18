// A `lazy` ContextMenu.Root leaves its content, and the nodes bits-ui's
// portal parks for it, out of the document until the menu first opens. The
// project grid, sidebar and board mount one menu per project, so those
// parked nodes are what made a long list slow to build and tear down. The
// menu must still open from the very event that first asks for it.
import { flushSync, mount, tick, unmount } from 'svelte';
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import TriggerWithMenu from './testStubs/TriggerWithMenu.svelte';
import { LONG_PRESS_DELAY_MS } from './longPress';
import { viewport } from '$lib/shared/viewport.svelte';
import { reactiveProps } from '$lib/features/sessions/testStubs/reactiveProps.svelte';

let component: ReturnType<typeof mount> | null = null;
let target: HTMLElement | null = null;
/** Whether the stubbed media queries answer as a phone does (sheet menus). */
let phone = false;

async function settle() {
  for (let i = 0; i < 3; i++) {
    // Long enough for the animation frame bits-ui ends a presence on.
    await new Promise((resolve) => setTimeout(resolve, 20));
    await tick();
    flushSync();
  }
}

type Extra = { lazy?: boolean; onCloseAutoFocus?: (event: Event) => void };

async function render(extra: Extra = {}) {
  const props = reactiveProps({ open: false, ...extra });
  target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(TriggerWithMenu, { target, props });
  await settle();
  const row = target.querySelector<HTMLElement>('[data-testid="row"]');
  if (!row) throw new Error('row not rendered');
  return { props, row };
}

/**
 * What the menu keeps in the portal target (`body` here, `#portal-root` in
 * the app) besides the test's own mount point.
 */
function parkedNodes(): number {
  return [...document.body.childNodes].filter((node) => node !== target).length;
}

function rightClick(el: Element) {
  el.dispatchEvent(
    new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 40, clientY: 40 })
  );
}

function menu(): HTMLElement | null {
  return document.querySelector<HTMLElement>('[data-slot="context-menu-content"]');
}

function itemNames(): string[] {
  return [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].map(
    (el) => el.textContent?.trim() ?? ''
  );
}

beforeAll(() => {
  // The content watches the viewport as it mounts, so the answer has to come
  // from the queries: a `viewport.sheetMenus` set by hand would be read over.
  window.matchMedia = ((query: string) => ({
    matches: phone,
    media: query,
    addEventListener: () => {},
    removeEventListener: () => {},
  })) as unknown as typeof window.matchMedia;
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
});

afterAll(() => {
  delete (window as Partial<Window>).matchMedia;
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
});

afterEach(async () => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  phone = false;
  if (component) await unmount(component);
  component = null;
  target?.remove();
  target = null;
  await settle();
});

describe('a lazy ContextMenu.Root', () => {
  it('parks nothing in the portal target until the menu opens', async () => {
    await render({ lazy: true });
    expect(parkedNodes()).toBe(0);
    expect(menu()).toBeNull();
  });

  it('differs from a menu that is not lazy, which parks its portal while closed', async () => {
    await render();
    expect(parkedNodes()).toBeGreaterThan(0);
    expect(menu()).toBeNull();
  });

  it('opens on the right-click that first mounts it', async () => {
    const { props, row } = await render({ lazy: true });

    rightClick(row);
    await settle();

    expect(props.open).toBe(true);
    expect(menu()?.getAttribute('data-state')).toBe('open');
    expect(itemNames()).toEqual(['Remove']);
  });

  it('takes focus when it opens, as a menu mounted all along does', async () => {
    const { row } = await render({ lazy: true });

    rightClick(row);
    await settle();

    expect(menu()?.contains(document.activeElement)).toBe(true);
  });

  it('opens on the long press that first mounts it', async () => {
    const { props, row } = await render({ lazy: true });
    // The trigger's synthetic `contextmenu` passes `view: window`, and
    // vitest's `window` is not the jsdom Window that MouseEvent insists on.
    const RealMouseEvent = MouseEvent;
    vi.stubGlobal(
      'MouseEvent',
      class extends RealMouseEvent {
        constructor(type: string, init: MouseEventInit = {}) {
          const { view: _view, ...rest } = init;
          super(type, rest);
        }
      }
    );
    vi.useFakeTimers();

    const touchstart = new Event('touchstart', { bubbles: true, cancelable: true });
    Object.defineProperty(touchstart, 'touches', {
      value: [{ target: row, clientX: 40, clientY: 40 }],
    });
    row.dispatchEvent(touchstart);
    vi.advanceTimersByTime(LONG_PRESS_DELAY_MS);
    vi.useRealTimers();
    await settle();

    expect(props.open).toBe(true);
    expect(itemNames()).toEqual(['Remove']);
  });

  it('opens as a sheet on a phone, from the press that first mounts it', async () => {
    phone = true;
    const { row } = await render({ lazy: true });
    expect(viewport.sheetMenus).toBe(true);
    expect(parkedNodes()).toBe(0);

    rightClick(row);
    await settle();

    expect(menu()?.hasAttribute('data-menu-sheet')).toBe(true);
    expect(itemNames()).toEqual(['Remove', 'Cancel']);
  });

  it('hands focus back on close and stays mounted for the next open', async () => {
    const onCloseAutoFocus = vi.fn();
    const { props, row } = await render({ lazy: true, onCloseAutoFocus });

    rightClick(row);
    await settle();
    menu()!.dispatchEvent(
      new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
    );
    await settle();

    expect(props.open).toBe(false);
    expect(menu()).toBeNull();
    expect(onCloseAutoFocus).toHaveBeenCalledTimes(1);
    // Mounted now, as a menu that was never lazy is while closed.
    expect(parkedNodes()).toBeGreaterThan(0);

    rightClick(row);
    await settle();
    expect(props.open).toBe(true);
    expect(itemNames()).toEqual(['Remove']);
  });

  it('mounts when its owner opens it, and closes through its exit when the owner closes it', async () => {
    const onCloseAutoFocus = vi.fn();
    const { props } = await render({ lazy: true, onCloseAutoFocus });

    props.open = true;
    await settle();
    expect(itemNames()).toEqual(['Remove']);

    props.open = false;
    await settle();
    expect(menu()).toBeNull();
    // Not torn down with the flag: the content was there to give focus back.
    expect(onCloseAutoFocus).toHaveBeenCalledTimes(1);
    expect(parkedNodes()).toBeGreaterThan(0);
  });
});
