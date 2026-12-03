// A file drag from the OS that rests on one of the footer's new-session
// buttons opens that session's dialog, as a click on the button would, so
// the drag can carry on and drop into the dialog. Mounts the real timeline
// over the real file-drag service and dwell tracker; only the native event
// source is stood in for, by feeding the service the `enter` / `over` /
// `drop` / `leave` payloads Tauri's webview listener delivers. jsdom lays
// nothing out, so the test says what is under the drag (`under`).
//
// Not on an empty timeline, though: there the buttons are enlarged to fill
// the footer of a card that takes file drops itself, and stay shut.
import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  SPRING_LOAD_ATTRIBUTE,
  SPRING_LOAD_DELAY_MS,
  SPRING_LOAD_GRACE_MS,
  SPRING_LOAD_STALE_MS,
} from '../../shared/springLoad';

const webview = vi.hoisted(() => ({
  handler: null as ((event: { payload: unknown }) => void) | null,
}));

// The service listens only in the desktop app.
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  isTauri: true,
}));
vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: (handler: (event: { payload: unknown }) => void) => {
      webview.handler = handler;
      return Promise.resolve(() => {
        webview.handler = null;
      });
    },
  }),
}));
vi.mock('../../stores/sessionStream.svelte', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../stores/sessionStream.svelte')>()),
  sessionStream: {
    consume: () => ({ sync: () => {}, release: () => {} }),
    onAvailability: () => () => {},
    status: () => undefined,
    hintDerived: () => false,
    hint: () => undefined,
    title: () => undefined,
  },
}));

import BranchTimeline from './BranchTimeline.svelte';
import type { CommitTimelineItem } from '../../types';
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';

type TimelineProps = ComponentProps<typeof BranchTimeline>;

const FILES = ['/tmp/screenshot.png'];
const POINT = { x: 40, y: 40 };
/** How often the native handler is taken to repeat `over` under a still drag. */
const REPEAT_MS = 50;

let component: ReturnType<typeof mount> | null = null;
let host: HTMLElement;
/** What the drag is over, as `document.elementFromPoint` answers. */
let under: Element | null;

const handlers = {
  onNewNote: vi.fn<() => void>(),
  onNewCommit: vi.fn<() => void>(),
  onNewReview: vi.fn<(e?: MouseEvent) => void>(),
};

/** A landed commit: with a row on the timeline the buttons are their usual size. */
const COMMIT = {
  id: null,
  sha: 'efcfa533cc5699a61d8c5755ed024b46dfeaa7c5',
  shortSha: 'efcfa53',
  subject: 'Fix the flake',
  author: 'A. Committer',
  authorEmail: 'committer@example.com',
  timestamp: 1_000,
  sortTimestamp: 1_000,
  order: 0,
  sessionId: null,
  sessionStatus: null,
  completionReason: null,
} as CommitTimelineItem;
const EMPTY_TIMELINE = { commits: [], notes: [], reviews: [], images: [] };

async function render(props: Partial<TimelineProps> = {}) {
  component = mount(BranchTimeline, {
    target: host,
    props: {
      timeline: { ...EMPTY_TIMELINE, commits: [COMMIT] },
      ...handlers,
      ...props,
    },
  });
  flushSync();
  // The service registers its listener behind a dynamic import.
  await vi.waitFor(() => expect(webview.handler).not.toBeNull());
}

function newSessionButton(label: string): HTMLButtonElement {
  const button = host.querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`);
  if (!button) throw new Error(`no "${label}" button`);
  return button;
}

/** The element the highlight is painted on: the button's wrapper. */
function highlightOf(button: HTMLElement): string | null {
  const wrapper = button.closest(`[${SPRING_LOAD_ATTRIBUTE}]`);
  return wrapper ? wrapper.getAttribute(SPRING_LOAD_ATTRIBUTE) : null;
}

function send(payload: unknown) {
  expect(webview.handler).not.toBeNull();
  webview.handler!({ payload });
  flushSync();
}
/** A drag enters the window over `element`, or over nothing of the timeline's. */
function dragOnto(element: Element | null, paths: string[] = FILES) {
  under = element;
  send({ type: 'enter', paths, position: POINT });
}
/** The drag rests where it is, reported every REPEAT_MS. */
function hold(ms: number) {
  for (let left = ms; left > 0; left -= REPEAT_MS) {
    vi.advanceTimersByTime(Math.min(left, REPEAT_MS));
    send({ type: 'over', position: POINT });
  }
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] });
  // jsdom has none; the timeline watches its footer's width with one.
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  under = null;
  document.elementFromPoint = () => under;
  host = document.createElement('div');
  document.body.appendChild(host);
  for (const handler of Object.values(handlers)) handler.mockClear();
});

afterEach(() => {
  // End the drag, so the service starts the next test with none in progress.
  webview.handler?.({ payload: { type: 'leave' } });
  if (component) unmount(component);
  component = null;
  host.remove();
  delete (document as Partial<Document>).elementFromPoint;
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
  vi.useRealTimers();
});

describe('BranchTimeline new-session buttons under a file drag', () => {
  it.each([
    ['New note', 'onNewNote'],
    ['New commit', 'onNewCommit'],
    ['New code review', 'onNewReview'],
  ] as const)(
    'opens the dialog of "%s" once a file drag has rested on it',
    async (label, opens) => {
      await render();
      const button = newSessionButton(label);

      // The drag is over the button's label, a child of the registered wrapper.
      dragOnto(button.querySelector('span') ?? button);
      expect(highlightOf(button)).toBeNull();
      hold(SPRING_LOAD_GRACE_MS);
      expect(highlightOf(button)).toBe('on');
      hold(SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS - REPEAT_MS);
      expect(handlers[opens]).not.toHaveBeenCalled();

      hold(REPEAT_MS);
      expect(handlers[opens]).toHaveBeenCalledTimes(1);
      expect(highlightOf(button)).toBeNull();
      // As the click's handler, but with no click: a review's Option-click
      // shortcut, which skips the dialog, cannot be sprung.
      expect(handlers[opens].mock.calls[0]).toEqual([]);

      // Still resting there: it opened once, and only its own dialog.
      hold(2 * SPRING_LOAD_DELAY_MS);
      for (const [name, handler] of Object.entries(handlers)) {
        expect(handler).toHaveBeenCalledTimes(name === opens ? 1 : 0);
      }
    }
  );

  it('opens nothing for a drag that leaves the button before the delay is over', async () => {
    await render();
    const button = newSessionButton('New note');

    dragOnto(button);
    hold(SPRING_LOAD_DELAY_MS - 100);
    expect(highlightOf(button)).not.toBeNull();

    // On to the timeline around the button, which is no target.
    under = host;
    hold(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS);
    expect(highlightOf(button)).toBeNull();
    expect(handlers.onNewNote).not.toHaveBeenCalled();
  });

  it('opens nothing when the files are dropped on the button', async () => {
    await render();
    const button = newSessionButton('New commit');

    dragOnto(button);
    hold(SPRING_LOAD_DELAY_MS - 100);
    send({ type: 'drop', paths: FILES, position: POINT });
    expect(highlightOf(button)).toBeNull();
    vi.advanceTimersByTime(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS);
    expect(handlers.onNewCommit).not.toHaveBeenCalled();
  });

  it('ignores a drag that carries no files', async () => {
    // The native handler reports text selections and in-page drags as well.
    await render();
    const button = newSessionButton('New note');

    dragOnto(button, []);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(highlightOf(button)).toBeNull();
    expect(handlers.onNewNote).not.toHaveBeenCalled();
  });

  it('leaves a disabled button shut', async () => {
    await render({ newSessionDisabled: true });
    const button = newSessionButton('New note');
    expect(button.disabled).toBe(true);

    dragOnto(button);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(highlightOf(button)).toBeNull();
    expect(handlers.onNewNote).not.toHaveBeenCalled();
  });

  it.each(['New note', 'New commit', 'New code review'])(
    'leaves the enlarged "%s" of an empty timeline shut',
    async (label) => {
      // The enlarged buttons fill the footer row of a card that takes file
      // drops, so a file meant for the card may well rest on one.
      await render({ timeline: EMPTY_TIMELINE });
      expect(host.querySelector('.footer-row-enlarged')).not.toBeNull();
      const button = newSessionButton(label);
      expect(button.disabled).toBe(false);

      dragOnto(button.querySelector('span') ?? button);
      hold(2 * SPRING_LOAD_DELAY_MS);
      expect(highlightOf(button)).toBeNull();
      for (const handler of Object.values(handlers)) expect(handler).not.toHaveBeenCalled();
    }
  );

  it('springs once the timeline has a row and the buttons are their usual size', async () => {
    const props = reactiveProps({
      timeline: EMPTY_TIMELINE as TimelineProps['timeline'],
      ...handlers,
    });
    component = mount(BranchTimeline, { target: host, props });
    flushSync();
    await vi.waitFor(() => expect(webview.handler).not.toBeNull());

    dragOnto(newSessionButton('New note'));
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(handlers.onNewNote).not.toHaveBeenCalled();
    send({ type: 'leave' });

    props.timeline = { ...EMPTY_TIMELINE, commits: [COMMIT] };
    flushSync();
    expect(host.querySelector('.footer-row-enlarged')).toBeNull();
    // The footer re-rendered its buttons. With nothing else registered here,
    // the service let its listener go and is registering a new one.
    await vi.waitFor(() => expect(webview.handler).not.toBeNull());
    dragOnto(newSessionButton('New note'));
    hold(SPRING_LOAD_DELAY_MS);
    expect(handlers.onNewNote).toHaveBeenCalledTimes(1);
  });

  it('leaves no highlight or timer behind when the timeline unmounts under the drag', async () => {
    await render();
    const button = newSessionButton('New note');
    const wrapper = button.parentElement!;

    dragOnto(button);
    hold(SPRING_LOAD_GRACE_MS);
    expect(wrapper.getAttribute(SPRING_LOAD_ATTRIBUTE)).toBe('on');

    unmount(component!);
    component = null;
    expect(wrapper.hasAttribute(SPRING_LOAD_ATTRIBUTE)).toBe(false);
    expect(vi.getTimerCount()).toBe(0);
    expect(handlers.onNewNote).not.toHaveBeenCalled();
  });
});
