import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import RowsWithMenu from './testStubs/RowsWithMenu.svelte';
import type { TimelineContextMenuAction } from './TimelineContextMenu.svelte';
import { START_IN_PARALLEL_LABEL } from './queuedSessionStart';

// "Start in parallel" on a row's context menu: there when the row's action
// carries it, disabled with its reason when the session cannot run in
// parallel here, and wired to the row it was opened on.

let component: ReturnType<typeof mount> | null = null;

function render(actions: TimelineContextMenuAction[]) {
  component = mount(RowsWithMenu, { target: document.body, props: { actions } });
  flushSync();
}

/** Right-clicks the row with `key` and returns the menu's items by their text. */
function openMenu(key: string): Map<string, HTMLElement> {
  const row = document.querySelector<HTMLElement>(`[data-timeline-context-menu-key="${key}"]`);
  if (!row) throw new Error(`row ${key} not rendered`);
  row.dispatchEvent(
    new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 10, clientY: 10 })
  );
  flushSync();
  const content = document.querySelector<HTMLElement>('[data-slot="context-menu-content"]');
  if (!content) throw new Error('menu not open');
  const items = new Map<string, HTMLElement>();
  for (const item of content.querySelectorAll<HTMLElement>('[role="menuitem"]')) {
    items.set(item.textContent?.replace(/\s+/g, ' ').trim() ?? '', item);
  }
  return items;
}

function select(item: HTMLElement) {
  item.click();
  flushSync();
}

beforeEach(() => {
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      disconnect() {}
      unobserve() {}
    }
  );
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

describe('TimelineContextMenu "Start in parallel"', () => {
  it('sits after "Start now" and starts the row it was opened on', () => {
    const started: string[] = [];
    render([
      {
        key: 'a',
        onStartNow: () => {},
        startInParallel: { onSelect: () => started.push('a') },
        onDelete: () => {},
      },
      {
        key: 'b',
        onStartNow: () => {},
        startInParallel: { onSelect: () => started.push('b'), unavailableReason: null },
        onDelete: () => {},
      },
    ]);

    const items = openMenu('b');

    expect([...items.keys()]).toEqual(['Start now', START_IN_PARALLEL_LABEL, 'Delete']);
    const item = items.get(START_IN_PARALLEL_LABEL)!;
    expect(item.hasAttribute('data-disabled')).toBe(false);
    select(item);
    expect(started).toEqual(['b']);
  });

  it('is not on the menu of a row whose action does not carry it', () => {
    render([
      { key: 'queued-note', onStartNow: () => {}, onDelete: () => {} },
      { key: 'queued-commit', startInParallel: { onSelect: () => {} }, onDelete: () => {} },
    ]);

    expect([...openMenu('queued-note').keys()]).toEqual(['Start now', 'Delete']);
  });

  it('is shown disabled with the reason, and does nothing when picked', () => {
    const onSelect = vi.fn();
    render([
      {
        key: 'a',
        startInParallel: { onSelect, unavailableReason: 'Not available on a remote branch.' },
        onDelete: () => {},
      },
    ]);

    const items = openMenu('a');
    const item = [...items].find(([text]) => text.startsWith(START_IN_PARALLEL_LABEL))?.[1];
    if (!item) throw new Error('Start in parallel not in the menu');

    expect(item.getAttribute('aria-disabled')).toBe('true');
    expect(item.hasAttribute('data-disabled')).toBe(true);
    expect(item.textContent).toContain('Not available on a remote branch.');
    select(item);
    expect(onSelect).not.toHaveBeenCalled();
  });

  it('gives a row a menu when it is the only action the row has', () => {
    const onSelect = vi.fn();
    render([{ key: 'a', startInParallel: { onSelect } }]);

    const items = openMenu('a');

    expect([...items.keys()]).toEqual([START_IN_PARALLEL_LABEL]);
    select(items.get(START_IN_PARALLEL_LABEL)!);
    expect(onSelect).toHaveBeenCalledTimes(1);
  });
});
