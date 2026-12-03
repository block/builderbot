/**
 * The file-drag service, driven as Tauri drives it: `enter`, `over`, `drop`
 * and `leave` payloads through the one webview listener. Covers what the
 * service adds to the dwell tracker (shared/springLoad.test.ts): which drags
 * may spring, which targets a drag can reach, and that spring-load zones and
 * drop subscribers leave each other alone.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  SPRING_LOAD_ATTRIBUTE,
  SPRING_LOAD_DELAY_MS,
  SPRING_LOAD_GRACE_MS,
  SPRING_LOAD_STALE_MS,
  type SpringLoadTarget,
} from '../../shared/springLoad';

type Payload =
  | { type: 'enter'; paths: string[]; position: { x: number; y: number } }
  | { type: 'over'; position: { x: number; y: number } }
  | { type: 'drop'; paths: string[]; position: { x: number; y: number } }
  | { type: 'leave' };

const webview = vi.hoisted(() => ({
  handler: null as ((event: { payload: unknown }) => void) | null,
  listens: 0,
  unlisten: null as unknown as () => void,
}));

vi.mock('../../transport', () => ({ isTauri: true }));
vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: (handler: (event: { payload: unknown }) => void) => {
      webview.handler = handler;
      webview.listens++;
      return Promise.resolve(webview.unlisten);
    },
  }),
}));

type Service = typeof import('./dragDrop');
let service: Service;

const FILES = ['/tmp/screenshot.png'];
/** How often the native handler is taken to repeat `over` under a still drag. */
const REPEAT_MS = 50;

let point: { x: number; y: number };
/** Elements with a place on screen, bottom to top. jsdom lays nothing out. */
let placed: { element: HTMLElement; rect: DOMRect }[];

function place(element: HTMLElement, left: number, top: number, width: number, height: number) {
  const rect = new DOMRect(left, top, width, height);
  element.getBoundingClientRect = () => rect;
  placed = placed.filter((entry) => entry.element !== element);
  placed.push({ element, rect });
  if (!element.isConnected) document.body.append(element);
  return element;
}

function box(className: string, parent?: HTMLElement): HTMLElement {
  const element = document.createElement('div');
  element.className = className;
  (parent ?? document.body).append(element);
  return element;
}

/** The topmost placed element at the point, as `elementFromPoint` answers. */
function elementAt(x: number, y: number): Element | null {
  for (let i = placed.length - 1; i >= 0; i--) {
    const { element, rect } = placed[i];
    if (!element.isConnected) continue;
    if (x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom) return element;
  }
  return null;
}

function send(payload: Payload) {
  expect(webview.handler).not.toBeNull();
  webview.handler!({ payload });
}
function enter(x: number, y: number, paths: string[] = FILES) {
  point = { x, y };
  send({ type: 'enter', paths, position: { ...point } });
}
function over(x = point.x, y = point.y) {
  point = { x, y };
  send({ type: 'over', position: { ...point } });
}
/** The drag rests where it is, reported every REPEAT_MS. */
function hold(ms: number) {
  for (let left = ms; left > 0; left -= REPEAT_MS) {
    vi.advanceTimersByTime(Math.min(left, REPEAT_MS));
    over();
  }
}
function painted(element: HTMLElement): string | null {
  return element.getAttribute(SPRING_LOAD_ATTRIBUTE);
}

/** One element that is one target, as the `springLoadTarget` action registers. */
function button(
  element: HTMLElement,
  extra: Partial<SpringLoadTarget> = {}
): { open: ReturnType<typeof vi.fn<() => void>>; unsubscribe: () => void } {
  const open = vi.fn<() => void>();
  const unsubscribe = service.subscribeSpringLoad({
    element,
    targetAt: () => ({ key: `button:${element.className}`, element, open, ...extra }),
  });
  return { open, unsubscribe };
}

/** The service registers its listener behind a dynamic import. */
async function listening() {
  await vi.waitFor(() => expect(webview.handler).not.toBeNull());
}

beforeEach(async () => {
  vi.useFakeTimers({
    toFake: ['setTimeout', 'clearTimeout', 'Date', 'requestAnimationFrame', 'cancelAnimationFrame'],
  });
  vi.resetModules();
  webview.handler = null;
  webview.listens = 0;
  webview.unlisten = vi.fn(() => {
    webview.handler = null;
  });
  placed = [];
  point = { x: 0, y: 0 };
  document.body.replaceChildren();
  document.elementFromPoint = elementAt;
  service = await import('./dragDrop');
});

afterEach(() => {
  delete (document as Partial<Document>).elementFromPoint;
  vi.useRealTimers();
});

describe('which drags spring', () => {
  it('opens a target a file drag rests on, through the highlight and the blink', async () => {
    const row = place(box('row'), 0, 0, 200, 40);
    const { open } = button(row);
    await listening();

    enter(10, 10);
    expect(painted(row)).toBeNull();
    hold(SPRING_LOAD_GRACE_MS);
    expect(painted(row)).toBe('on');
    hold(SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS - REPEAT_MS);
    expect(open).not.toHaveBeenCalled();
    hold(REPEAT_MS);
    expect(open).toHaveBeenCalledTimes(1);
    expect(painted(row)).toBeNull();
  });

  it('ignores a drag that carries no files', async () => {
    // The native handler reports every drag: a text selection, an in-page drag.
    const row = place(box('row'), 0, 0, 200, 40);
    const { open } = button(row);
    await listening();

    enter(10, 10, []);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(painted(row)).toBeNull();
    expect(open).not.toHaveBeenCalled();
  });

  it('ignores a drag it never saw enter', async () => {
    // `over` carries no paths, so nothing says this drag has files.
    const row = place(box('row'), 0, 0, 200, 40);
    const { open } = button(row);
    await listening();

    over(10, 10);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(open).not.toHaveBeenCalled();
  });

  it.each(['leave', 'drop'] as const)(
    'forgets the files once the drag ends in a %s',
    async (how) => {
      const row = place(box('row'), 0, 0, 200, 40);
      const { open } = button(row);
      await listening();

      enter(10, 10);
      hold(SPRING_LOAD_DELAY_MS - 100);
      send(how === 'leave' ? { type: 'leave' } : { type: 'drop', paths: FILES, position: point });
      expect(painted(row)).toBeNull();
      vi.advanceTimersByTime(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS);
      expect(open).not.toHaveBeenCalled();

      // The next drag is a text selection.
      enter(10, 10, []);
      hold(2 * SPRING_LOAD_DELAY_MS);
      expect(open).not.toHaveBeenCalled();
    }
  );

  it('opens nothing for a drag that stops being reported', async () => {
    const row = place(box('row'), 0, 0, 200, 40);
    const { open } = button(row);
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_DELAY_MS - 100);
    vi.advanceTimersByTime(100);
    expect(painted(row)).toBe('on');
    vi.advanceTimersByTime(SPRING_LOAD_STALE_MS);
    expect(painted(row)).toBeNull();
    expect(open).not.toHaveBeenCalled();
  });
});

describe('which targets a drag can reach', () => {
  it('resolves rows by key from the element under the drag', async () => {
    const list = place(box('list'), 0, 0, 200, 400);
    const a = place(box('row', list), 0, 0, 200, 40);
    const b = place(box('row', list), 0, 40, 200, 40);
    a.dataset.id = 'a';
    b.dataset.id = 'b';
    const opened: string[] = [];
    service.subscribeSpringLoad({
      element: list,
      targetAt: (hit) => {
        const row = hit.closest<HTMLElement>('.row');
        const id = row?.dataset.id;
        return row && id
          ? { key: `row:${id}`, element: row, active: id === 'a', open: () => opened.push(id) }
          : null;
      },
    });
    await listening();

    // The row that is already open neither highlights nor opens.
    enter(10, 10);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(painted(a)).toBeNull();
    expect(opened).toEqual([]);

    // The list's own padding is no target.
    over(10, 300);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(opened).toEqual([]);

    over(10, 50);
    hold(SPRING_LOAD_DELAY_MS);
    expect(opened).toEqual(['b']);
  });

  it('follows a row that re-renders under the drag, by its key', async () => {
    const list = place(box('list'), 0, 0, 200, 400);
    let row = place(box('row', list), 0, 0, 200, 40);
    const open = vi.fn();
    service.subscribeSpringLoad({
      element: list,
      targetAt: (hit) => {
        const found = hit.closest<HTMLElement>('.row');
        return found ? { key: 'row:a', element: found, open } : null;
      },
    });
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_DELAY_MS - 200);
    const old = row;
    old.remove();
    row = place(box('row', list), 0, 0, 200, 40);
    hold(200);
    expect(open).toHaveBeenCalledTimes(1);
    expect(painted(old)).toBeNull();
    expect(painted(row)).toBeNull();
  });

  it('keeps a target that is not the topmost element at the point shut', async () => {
    // Rectangles ignore stacking: a row scrolled out under the top bar, a card
    // on the home layer under the project layer, anything behind a dialog.
    const row = place(box('row'), 0, 0, 200, 40);
    const { open } = button(row);
    place(box('cover'), 0, 0, 800, 600);
    await listening();

    enter(10, 10);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(painted(row)).toBeNull();
    expect(open).not.toHaveBeenCalled();
  });

  it('keeps a target under a blocking subscriber shut, and one inside it live', async () => {
    const row = place(box('row'), 0, 0, 200, 40);
    const { open: openRow } = button(row);
    // A modal subscribes after the row. Its backdrop is not placed, so only
    // the service's own blocking rule stands between the drag and the row.
    const modal = box('modal');
    modal.getBoundingClientRect = () => new DOMRect(300, 100, 300, 300);
    service.subscribeDragDrop({
      element: modal,
      blocking: true,
      onDragOver: () => {},
      onDrop: () => {},
    });
    const inside = place(box('inside', modal), 320, 120, 100, 30);
    const { open: openInside } = button(inside);
    await listening();

    enter(10, 10);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(painted(row)).toBeNull();
    expect(openRow).not.toHaveBeenCalled();

    over(330, 130);
    hold(SPRING_LOAD_DELAY_MS);
    expect(openInside).toHaveBeenCalledTimes(1);
  });

  it('springs again once the blocking subscriber has gone', async () => {
    const row = place(box('row'), 0, 0, 200, 40);
    const { open } = button(row);
    const modal = box('modal');
    modal.getBoundingClientRect = () => new DOMRect(300, 100, 300, 300);
    const close = service.subscribeDragDrop({
      element: modal,
      blocking: true,
      onDragOver: () => {},
      onDrop: () => {},
    });
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_DELAY_MS);
    expect(open).not.toHaveBeenCalled();
    // The hover starts with the first `over` after the modal closed.
    close();
    hold(REPEAT_MS + SPRING_LOAD_DELAY_MS);
    expect(open).toHaveBeenCalledTimes(1);
  });

  it('keeps a target inside the covered element shut, and drops one that gets covered', async () => {
    const workspace = box('workspace');
    const row = place(box('row', workspace), 0, 0, 200, 40);
    const { open } = button(row);
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_GRACE_MS);
    expect(painted(row)).toBe('on');

    // Settings opens over the workspace mid-hover.
    service.setDragDropCoveredElement(workspace);
    expect(painted(row)).toBeNull();
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(open).not.toHaveBeenCalled();

    // Uncovered: the hover starts over with the next `over`.
    service.setDragDropCoveredElement(null);
    hold(REPEAT_MS + SPRING_LOAD_DELAY_MS);
    expect(open).toHaveBeenCalledTimes(1);
  });

  it('gives the drag to the innermost zone', async () => {
    const list = place(box('list'), 0, 0, 200, 400);
    const openList = vi.fn();
    service.subscribeSpringLoad({
      element: list,
      targetAt: () => ({ key: 'list', element: list, open: openList }),
    });
    const inner = place(box('inner', list), 0, 0, 100, 30);
    const { open: openInner } = button(inner);
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_DELAY_MS);
    expect(openInner).toHaveBeenCalledTimes(1);
    expect(openList).not.toHaveBeenCalled();
  });

  it('keeps a target that slides under a resting drag shut until the drag has been elsewhere', async () => {
    const list = place(box('list'), 0, 0, 200, 400);
    let under: string | null = 'a';
    const opened: string[] = [];
    service.subscribeSpringLoad({
      element: list,
      targetAt: () => {
        const id = under;
        if (id === null) return null;
        return { key: `row:${id}`, element: list, open: () => opened.push(id) };
      },
    });
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_DELAY_MS);
    expect(opened).toEqual(['a']);

    // Opening scrolled the sidebar: another row is under the same point.
    under = 'b';
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(opened).toEqual(['a']);

    // Neither the drift of a still hand nor a move along the row arms it.
    over(11, 10);
    hold(SPRING_LOAD_DELAY_MS);
    over(60, 12);
    hold(SPRING_LOAD_DELAY_MS);
    expect(opened).toEqual(['a']);
    expect(painted(list)).toBeNull();

    // Off the rows and back: now the drag chose it.
    under = null;
    over(60, 300);
    under = 'b';
    over(60, 12);
    hold(SPRING_LOAD_DELAY_MS);
    expect(opened).toEqual(['a', 'b']);
  });
});

describe('what an opening puts under the drag, and the drag after it', () => {
  /** A list whose row under the drag is whichever the test says. */
  function rows() {
    const list = place(box('list'), 0, 0, 200, 400);
    const state = { under: 'a' as string | null, opened: [] as string[], list };
    service.subscribeSpringLoad({
      element: list,
      targetAt: () => {
        const id = state.under;
        if (id === null) return null;
        return { key: `row:${id}`, element: list, open: () => state.opened.push(id) };
      },
    });
    return state;
  }
  /** Longer than the stale window: a stalled main thread, or a slow source. */
  function silence() {
    vi.advanceTimersByTime(SPRING_LOAD_STALE_MS + 500);
  }

  it('keeps the row shut that a drag still moving as another opened is next reported over', async () => {
    const list = rows();
    await listening();

    enter(100, 100);
    hold(SPRING_LOAD_DELAY_MS);
    expect(list.opened).toEqual(['a']);

    // Opening stalled the page, and the drag was not resting: its next report
    // is past the slop, over the row the new layout has there.
    list.under = 'b';
    over(106, 100);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(list.opened).toEqual(['a']);
    expect(painted(list.list)).toBeNull();

    // On along that row: still not one the drag came to.
    over(150, 104);
    hold(SPRING_LOAD_DELAY_MS);
    expect(list.opened).toEqual(['a']);
  });

  it('keeps that row shut through a silence, once the drag has moved along it', async () => {
    const list = rows();
    await listening();

    enter(100, 100);
    hold(SPRING_LOAD_DELAY_MS);
    list.under = 'b';
    over(100, 100);
    over(150, 104);

    silence();
    over();
    hold(SPRING_LOAD_DELAY_MS);
    silence();
    over(170, 104);
    hold(SPRING_LOAD_DELAY_MS);
    expect(list.opened).toEqual(['a']);
    expect(painted(list.list)).toBeNull();
  });

  it.each(['off the rows', 'another row'] as const)(
    'opens that row once the drag has been to %s and come back',
    async (way) => {
      const list = rows();
      await listening();

      enter(100, 100);
      hold(SPRING_LOAD_DELAY_MS);
      list.under = 'b';
      over(106, 100);
      hold(SPRING_LOAD_DELAY_MS);
      expect(list.opened).toEqual(['a']);

      list.under = way === 'off the rows' ? null : 'c';
      over(106, 300);
      list.under = 'b';
      over(106, 100);
      hold(SPRING_LOAD_DELAY_MS - REPEAT_MS);
      expect(list.opened).toEqual(['a']);
      hold(REPEAT_MS);
      expect(list.opened).toEqual(['a', 'b']);
    }
  );

  it.each(['at once', 'after a silence'] as const)(
    'starts afresh %s for a drag that enters after one whose leave never came',
    async (when) => {
      const list = rows();
      await listening();

      enter(100, 100);
      hold(SPRING_LOAD_DELAY_MS);
      list.under = 'b';
      hold(SPRING_LOAD_DELAY_MS);
      expect(list.opened).toEqual(['a']);

      // Escape. No `leave` arrives, and the next thing heard is a new drag
      // entering at the same point, over the row that slid there.
      if (when === 'after a silence') silence();
      enter(100, 100);
      hold(SPRING_LOAD_DELAY_MS - REPEAT_MS);
      expect(list.opened).toEqual(['a']);
      hold(REPEAT_MS);
      expect(list.opened).toEqual(['a', 'b']);

      // And once more, on the row that drag opened itself.
      enter(100, 100);
      hold(SPRING_LOAD_DELAY_MS);
      expect(list.opened).toEqual(['a', 'b', 'b']);
    }
  );

  it('does not open, as the next drag enters, a row the last one left about to open', async () => {
    const list = rows();
    await listening();

    enter(100, 100);
    hold(SPRING_LOAD_DELAY_MS - 100);
    // Escape, with the delay nearly over. It runs out unreported.
    vi.advanceTimersByTime(100);
    expect(painted(list.list)).toBe('on');

    // Inside the stale window, so the highlight is still up when a new drag
    // enters on the same row: it gets a full delay of its own.
    enter(100, 100);
    expect(painted(list.list)).toBeNull();
    expect(list.opened).toEqual([]);
    hold(SPRING_LOAD_DELAY_MS - REPEAT_MS);
    expect(list.opened).toEqual([]);
    hold(REPEAT_MS);
    expect(list.opened).toEqual(['a']);
  });

  it('drops what a file drag left when the next drag carries none', async () => {
    const list = rows();
    await listening();

    enter(100, 100);
    hold(SPRING_LOAD_DELAY_MS - 100);
    vi.advanceTimersByTime(100);
    expect(painted(list.list)).toBe('on');

    // A text selection dragged across the same row.
    enter(100, 100, []);
    expect(painted(list.list)).toBeNull();
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(list.opened).toEqual([]);
  });
});

describe('spring-load zones beside drop subscribers', () => {
  function card(left: number, top: number, width: number, height: number) {
    const element = place(box('card'), left, top, width, height);
    const onDragOver = vi.fn<(over: boolean) => void>();
    const onDrop = vi.fn<(paths: string[]) => void>();
    const unsubscribe = service.subscribeDragDrop({ element, onDragOver, onDrop });
    return { element, onDragOver, onDrop, unsubscribe };
  }

  it('leaves the hover and the drop to the subscriber a target sits in', async () => {
    const around = card(0, 0, 400, 300);
    const newNote = place(box('new-note', around.element), 10, 250, 100, 30);
    const { open } = button(newNote);
    await listening();

    enter(20, 260);
    expect(around.onDragOver).toHaveBeenLastCalledWith(true);
    hold(SPRING_LOAD_GRACE_MS);
    expect(painted(newNote)).toBe('on');

    // Dropped on the button before it opened: the card takes the files.
    send({ type: 'drop', paths: FILES, position: point });
    expect(around.onDrop).toHaveBeenCalledWith(FILES);
    expect(around.onDragOver).toHaveBeenLastCalledWith(false);
    expect(painted(newNote)).toBeNull();
    vi.advanceTimersByTime(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS);
    expect(open).not.toHaveBeenCalled();
  });

  it('takes no drop on a target outside every subscriber', async () => {
    const around = card(300, 0, 400, 300);
    const row = place(box('row'), 0, 0, 200, 40);
    const { open } = button(row);
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_DELAY_MS - 100);
    send({ type: 'drop', paths: FILES, position: point });
    expect(around.onDrop).not.toHaveBeenCalled();
    expect(open).not.toHaveBeenCalled();
    expect(painted(row)).toBeNull();
  });

  it('hovers a subscriber that mounts under the drag a target just opened', async () => {
    const row = place(box('row'), 0, 0, 200, 40);
    let dialog: ReturnType<typeof card> | undefined;
    service.subscribeSpringLoad({
      element: row,
      targetAt: () => ({
        key: 'row',
        element: row,
        // Opening mounts a dialog under the drag, as a new-session button does.
        open: () => (dialog = card(0, 0, 800, 600)),
      }),
    });
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_DELAY_MS);
    expect(dialog).toBeDefined();
    expect(dialog!.onDragOver).not.toHaveBeenCalled();

    // No further event from the drag: the service looks again by itself.
    vi.advanceTimersByTime(20);
    expect(dialog!.onDragOver).toHaveBeenCalledExactlyOnceWith(true);
  });

  it('takes the hover off a card when a blocking subscriber mounts away from the drag', async () => {
    const behind = card(0, 0, 400, 300);
    await listening();

    enter(10, 10);
    expect(behind.onDragOver).toHaveBeenLastCalledWith(true);

    // A modal opens over the page. Its dialog is nowhere near the drag, but
    // its backdrop covers the card: the card can no longer take the drop.
    const dialog = place(box('dialog'), 500, 300, 200, 200);
    const onDragOver = vi.fn<(over: boolean) => void>();
    const onDrop = vi.fn<(paths: string[]) => void>();
    service.subscribeDragDrop({ element: dialog, onDragOver, onDrop, blocking: true });
    expect(behind.onDragOver).toHaveBeenLastCalledWith(true);

    // No further event from the drag: the service looks again by itself.
    vi.advanceTimersByTime(20);
    expect(behind.onDragOver).toHaveBeenLastCalledWith(false);
    expect(behind.onDragOver).toHaveBeenCalledTimes(2);
    expect(onDragOver).not.toHaveBeenCalled();

    send({ type: 'drop', paths: FILES, position: point });
    expect(behind.onDrop).not.toHaveBeenCalled();
    expect(onDrop).not.toHaveBeenCalled();
  });

  it('does not hover a subscriber that mounts where a long-silent drag was', async () => {
    card(500, 500, 10, 10);
    await listening();

    // A drag that ended without a `leave`.
    enter(10, 10);
    vi.advanceTimersByTime(SPRING_LOAD_STALE_MS + 1);
    const late = card(0, 0, 800, 600);
    vi.advanceTimersByTime(20);
    expect(late.onDragOver).not.toHaveBeenCalled();
  });

  it('drops the delay when the hovered zone unsubscribes, not when another does', async () => {
    const a = place(box('a'), 0, 0, 200, 40);
    const b = place(box('b'), 0, 40, 200, 40);
    const first = button(a);
    const second = button(b);
    await listening();

    enter(10, 10);
    hold(SPRING_LOAD_GRACE_MS);
    expect(painted(a)).toBe('on');
    second.unsubscribe();
    expect(painted(a)).toBe('on');

    first.unsubscribe();
    expect(painted(a)).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
    expect(first.open).not.toHaveBeenCalled();
  });
});

describe('the native listener', () => {
  it('is kept by a spring-load zone alone, and released with the last registration', async () => {
    // The home page has spring-load targets and may have no drop subscriber.
    const row = place(box('row'), 0, 0, 200, 40);
    const zone = button(row);
    await listening();
    expect(webview.listens).toBe(1);

    const sub = service.subscribeDragDrop({
      element: place(box('card'), 300, 0, 100, 100),
      onDragOver: () => {},
      onDrop: () => {},
    });
    expect(webview.listens).toBe(1);

    sub();
    expect(webview.unlisten).not.toHaveBeenCalled();
    zone.unsubscribe();
    expect(webview.unlisten).toHaveBeenCalledTimes(1);
  });

  it('forgets the drag it was following when it is released', async () => {
    const first = button(place(box('first'), 0, 0, 200, 40));
    await listening();

    // A file drag is over the window when the last registration goes.
    enter(300, 300);
    first.unsubscribe();
    expect(webview.unlisten).toHaveBeenCalledTimes(1);

    // A subscriber that mounts next does not light up where that drag was:
    // the drag may have ended since, and nobody was listening.
    const onDragOver = vi.fn<(over: boolean) => void>();
    service.subscribeDragDrop({
      element: place(box('card'), 250, 250, 100, 100),
      onDragOver,
      onDrop: () => {},
    });
    vi.advanceTimersByTime(20);
    expect(onDragOver).not.toHaveBeenCalled();

    // The new listener comes in on the middle of another drag, a text
    // selection say, whose `enter` nobody heard. It is not known to carry files.
    const row = place(box('row'), 0, 0, 200, 40);
    const { open } = button(row);
    await listening();
    expect(webview.listens).toBe(2);
    over(10, 10);
    hold(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS);
    expect(painted(row)).toBeNull();
    expect(open).not.toHaveBeenCalled();
  });
});
