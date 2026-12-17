// Where focus goes when a context menu closes, for a trigger that is itself
// a Tab stop. A trigger renders a `display: contents` wrapper unless it is
// given `child`, and bits-ui only focuses a trigger on close when the
// trigger can be tabbed to, which that wrapper cannot. So with the wrapper,
// focus goes back to whatever had it when the menu opened. A button made the
// trigger through `child` is a Tab stop, and bits-ui focuses it instead.
// `focusOnClose="previous"` on the content keeps such a menu closing the way
// one with the wrapper does. The sidebar's project rows are the case.
import { flushSync, mount, tick, unmount } from 'svelte';
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import ButtonTriggerWithMenu from './testStubs/ButtonTriggerWithMenu.svelte';

let component: ReturnType<typeof mount> | null = null;
let target: HTMLElement | null = null;

async function settle() {
  for (let i = 0; i < 3; i++) {
    // Long enough for the animation frame bits-ui ends a presence on.
    await new Promise((resolve) => setTimeout(resolve, 20));
    await tick();
    flushSync();
  }
}

async function render(props: {
  focusOnClose?: 'default' | 'previous';
  onCloseAutoFocus?: (event: Event) => void;
}) {
  target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(ButtonTriggerWithMenu, { target, props });
  await settle();
  const row = target.querySelector<HTMLElement>('[data-testid="row"]')!;
  const field = target.querySelector<HTMLElement>('[data-testid="field"]')!;
  return { row, field };
}

const menu = () => document.querySelector<HTMLElement>('[data-slot="context-menu-content"]');

async function openThenEscape(row: HTMLElement) {
  row.dispatchEvent(
    new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 40, clientY: 40 })
  );
  await settle();
  expect(menu()?.contains(document.activeElement)).toBe(true);
  menu()!.dispatchEvent(
    new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
  );
  await settle();
  expect(menu()).toBeNull();
}

beforeAll(() => {
  window.matchMedia = ((query: string) => ({
    matches: false,
    media: query,
    addEventListener: () => {},
    removeEventListener: () => {},
  })) as unknown as typeof window.matchMedia;
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  // jsdom lays nothing out, and an element with no box is no Tab stop to
  // bits-ui's check. Give every element one, as a browser does, so the row
  // is the Tab stop here that it is on screen.
  vi.spyOn(HTMLElement.prototype, 'getClientRects').mockImplementation(
    () => [new DOMRect(0, 0, 10, 10)] as unknown as DOMRectList
  );
});

afterAll(() => {
  vi.restoreAllMocks();
  delete (window as Partial<Window>).matchMedia;
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
});

afterEach(async () => {
  if (component) await unmount(component);
  component = null;
  target?.remove();
  target = null;
  await settle();
});

describe('a context menu whose trigger is a Tab stop', () => {
  it('is closed onto its trigger by bits-ui, which is what focusOnClose is for', async () => {
    const { row, field } = await render({});
    field.focus();

    await openThenEscape(row);

    // Not what a menu with the wrapper does: this is the difference.
    expect(document.activeElement).toBe(row);
  });

  it('gives focus back to what had it when focusOnClose is "previous"', async () => {
    const { row, field } = await render({ focusOnClose: 'previous' });
    field.focus();

    await openThenEscape(row);

    expect(document.activeElement).toBe(field);
  });

  it('gives focus back to its trigger when the trigger is what had it', async () => {
    const { row } = await render({ focusOnClose: 'previous' });
    row.focus();

    await openThenEscape(row);

    expect(document.activeElement).toBe(row);
  });

  it('leaves focus on nothing when nothing had it', async () => {
    const { row } = await render({ focusOnClose: 'previous' });
    expect(document.activeElement).toBe(document.body);

    await openThenEscape(row);

    expect(document.activeElement).toBe(document.body);
  });

  it('goes back to where focus was at each open, not at the first', async () => {
    const { row, field } = await render({ focusOnClose: 'previous' });
    field.focus();
    await openThenEscape(row);
    expect(document.activeElement).toBe(field);

    field.blur();
    await openThenEscape(row);

    expect(document.activeElement).toBe(document.body);
  });

  it('does not reach for what had focus once that has left the document', async () => {
    const { row, field } = await render({ focusOnClose: 'previous' });
    field.focus();
    row.dispatchEvent(
      new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 40, clientY: 40 })
    );
    await settle();
    field.remove();

    menu()!.dispatchEvent(
      new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
    );
    await settle();

    expect(menu()).toBeNull();
    expect(document.activeElement).toBe(document.body);
  });

  it('leaves focus to a caller that prevents the return', async () => {
    const onCloseAutoFocus = vi.fn((event: Event) => event.preventDefault());
    const { row, field } = await render({ focusOnClose: 'previous', onCloseAutoFocus });
    field.focus();

    await openThenEscape(row);

    expect(onCloseAutoFocus).toHaveBeenCalledTimes(1);
    expect(document.activeElement).toBe(document.body);
  });
});
