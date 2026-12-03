/**
 * A file drag from the OS, for component tests that mount a spring-load
 * surface over the real file-drag service (dragDrop.ts) and dwell tracker
 * (shared/springLoad.ts). Only the native event source is stood in for: the
 * test's webview mock hands the service's listener to `webview`, and the
 * drag feeds it the `enter` / `over` / `drop` / `leave` payloads Tauri
 * delivers. jsdom lays nothing out, so the test says what is under the drag.
 *
 * The test file mocks the two modules itself, since `vi.mock` is hoisted:
 *
 *   const webview = vi.hoisted(() => ({ handler: null }));
 *   vi.mock('../../transport', async (importOriginal) => ({
 *     ...(await importOriginal()),
 *     isTauri: true, // the service listens only in the desktop app
 *   }));
 *   vi.mock('@tauri-apps/api/webview', async () =>
 *     (await import('../branches/testStubs/nativeFileDrag')).webviewModuleMock(webview)
 *   );
 */
import { flushSync } from 'svelte';
import { expect, vi } from 'vitest';
import { SPRING_LOAD_ATTRIBUTE } from '../../../shared/springLoad';

export type NativeWebview = {
  /** The service's listener, while it has one registered. */
  handler: ((event: { payload: unknown }) => void) | null;
};

/** What `@tauri-apps/api/webview` exports, as far as the service uses it. */
export function webviewModuleMock(webview: NativeWebview) {
  return {
    getCurrentWebview: () => ({
      onDragDropEvent: (handler: (event: { payload: unknown }) => void) => {
        webview.handler = handler;
        return Promise.resolve(() => {
          webview.handler = null;
        });
      },
    }),
  };
}

export const DRAGGED_FILES = ['/tmp/screenshot.png'];
/** How often the native handler is taken to repeat `over` under a still drag. */
const REPEAT_MS = 50;

/** The spring-load highlight on `element`: "on", "off", or null for none. */
export function springLoadHighlight(element: Element): string | null {
  return element.getAttribute(SPRING_LOAD_ATTRIBUTE);
}

export function nativeFileDrag(webview: NativeWebview) {
  /** What the drag is over, as `document.elementFromPoint` answers. */
  let under: Element | null = null;
  let point = { x: 40, y: 40 };

  function send(payload: unknown) {
    expect(webview.handler).not.toBeNull();
    webview.handler!({ payload });
    flushSync();
  }

  return {
    /** Call from `beforeEach`, with the timers the dwell runs on faked. */
    install() {
      under = null;
      point = { x: 40, y: 40 };
      document.elementFromPoint = () => under;
    },
    /** Call from `afterEach`, before the timers are restored. */
    uninstall() {
      // End the drag, so the service starts the next test with none in progress.
      webview.handler?.({ payload: { type: 'leave' } });
      delete (document as Partial<Document>).elementFromPoint;
    },
    /** The service registers its listener behind a dynamic import. */
    async listening() {
      await vi.waitFor(() => expect(webview.handler).not.toBeNull());
    },
    /** A drag enters the window over `element`. */
    enterOver(element: Element | null, paths: string[] = DRAGGED_FILES) {
      under = element;
      send({ type: 'enter', paths, position: point });
    },
    /** The drag is carried on to `element`, well clear of where it was. */
    carryOver(element: Element | null) {
      under = element;
      point = { x: point.x + 20, y: point.y };
      send({ type: 'over', position: point });
    },
    /** The drag rests where it is, reported every REPEAT_MS. */
    hold(ms: number) {
      for (let left = ms; left > 0; left -= REPEAT_MS) {
        vi.advanceTimersByTime(Math.min(left, REPEAT_MS));
        send({ type: 'over', position: point });
      }
    },
    leave() {
      send({ type: 'leave' });
    },
  };
}
