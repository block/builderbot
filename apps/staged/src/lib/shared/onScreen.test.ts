import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { FakeIntersectionObserver } from './testStubs/fakeIntersectionObserver';

// The registry against a hand-driven observer and document: node has neither.

class FakeDocument extends EventTarget {
  visibilityState: DocumentVisibilityState = 'visible';

  show(state: DocumentVisibilityState): void {
    this.visibilityState = state;
    this.dispatchEvent(new Event('visibilitychange'));
  }
}

let doc: FakeDocument;
let watchOnScreen: typeof import('./onScreen').watchOnScreen;
const element = (name: string) => ({ name }) as unknown as Element;

beforeEach(async () => {
  doc = new FakeDocument();
  vi.stubGlobal('document', doc);
  FakeIntersectionObserver.install();
  // The observer and the watch list are module state.
  vi.resetModules();
  ({ watchOnScreen } = await import('./onScreen'));
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('watchOnScreen', () => {
  it('says nothing until the observer reports, then follows it', () => {
    const el = element('a');
    const listener = vi.fn();
    watchOnScreen(el, listener);

    expect(listener).not.toHaveBeenCalled();

    FakeIntersectionObserver.report(true, el);
    expect(listener.mock.calls).toEqual([[true]]);

    FakeIntersectionObserver.report(false, el);
    FakeIntersectionObserver.report(true, el);
    expect(listener.mock.calls).toEqual([[true], [false], [true]]);
  });

  it('stays silent for an element that starts off screen', () => {
    const el = element('a');
    const listener = vi.fn();
    watchOnScreen(el, listener);

    FakeIntersectionObserver.report(false, el);

    expect(listener).not.toHaveBeenCalled();
  });

  it('does not repeat a value the listener already has', () => {
    const el = element('a');
    const listener = vi.fn();
    watchOnScreen(el, listener);

    FakeIntersectionObserver.report(true, el);
    FakeIntersectionObserver.report(true, el);
    doc.show('visible');

    expect(listener.mock.calls).toEqual([[true]]);
  });

  it('takes the last entry when a batch carries several for one element', () => {
    const el = element('a');
    const listener = vi.fn();
    watchOnScreen(el, listener);
    const [observer] = FakeIntersectionObserver.live;

    observer.callback(
      [
        { target: el, isIntersecting: true },
        { target: el, isIntersecting: false },
        { target: el, isIntersecting: true },
      ] as unknown as IntersectionObserverEntry[],
      observer as unknown as IntersectionObserver
    );

    expect(listener.mock.calls).toEqual([[true]]);
  });

  it('is off screen while the document is hidden, whatever intersects', () => {
    const el = element('a');
    const listener = vi.fn();
    watchOnScreen(el, listener);
    FakeIntersectionObserver.report(true, el);

    doc.show('hidden');
    expect(listener.mock.calls).toEqual([[true], [false]]);

    // Scrolled away and back under a hidden document: still nothing to see.
    FakeIntersectionObserver.report(false, el);
    FakeIntersectionObserver.report(true, el);
    expect(listener.mock.calls).toEqual([[true], [false]]);

    doc.show('visible');
    expect(listener.mock.calls).toEqual([[true], [false], [true]]);
  });

  it('waits for the document when it is hidden from the start', () => {
    doc.visibilityState = 'hidden';
    const el = element('a');
    const listener = vi.fn();
    watchOnScreen(el, listener);

    FakeIntersectionObserver.report(true, el);
    expect(listener).not.toHaveBeenCalled();

    doc.show('visible');
    expect(listener.mock.calls).toEqual([[true]]);
  });

  it('shares one observer and one document listener between watchers', () => {
    const add = vi.spyOn(doc, 'addEventListener');
    const a = element('a');
    const b = element('b');
    const c = element('c');
    const heard = { a: vi.fn(), b: vi.fn(), c: vi.fn() };
    watchOnScreen(a, heard.a);
    watchOnScreen(b, heard.b);
    watchOnScreen(c, heard.c);

    expect(FakeIntersectionObserver.instances).toHaveLength(1);
    expect([...FakeIntersectionObserver.live[0].observed]).toEqual([a, b, c]);
    expect(add.mock.calls.filter(([type]) => type === 'visibilitychange')).toHaveLength(1);

    FakeIntersectionObserver.report(true, a, c);
    expect(heard.a.mock.calls).toEqual([[true]]);
    expect(heard.b).not.toHaveBeenCalled();
    expect(heard.c.mock.calls).toEqual([[true]]);

    doc.show('hidden');
    expect(heard.a.mock.calls).toEqual([[true], [false]]);
    expect(heard.b).not.toHaveBeenCalled();
    expect(heard.c.mock.calls).toEqual([[true], [false]]);
  });

  it('stops one watcher without disturbing the others', () => {
    const a = element('a');
    const b = element('b');
    const heardA = vi.fn();
    const heardB = vi.fn();
    const stopA = watchOnScreen(a, heardA);
    watchOnScreen(b, heardB);
    const [observer] = FakeIntersectionObserver.live;

    stopA();
    expect([...observer.observed]).toEqual([b]);
    expect(observer.disconnected).toBe(false);

    // A late entry for the stopped element, as a queued batch can carry.
    observer.callback(
      [{ target: a, isIntersecting: true }] as unknown as IntersectionObserverEntry[],
      observer as unknown as IntersectionObserver
    );
    FakeIntersectionObserver.report(true, b);
    doc.show('hidden');

    expect(heardA).not.toHaveBeenCalled();
    expect(heardB.mock.calls).toEqual([[true], [false]]);
  });

  it('releases the observer and the document listener with the last watcher', () => {
    const remove = vi.spyOn(doc, 'removeEventListener');
    const stopA = watchOnScreen(element('a'), vi.fn());
    const stopB = watchOnScreen(element('b'), vi.fn());
    const [observer] = FakeIntersectionObserver.live;

    stopA();
    expect(observer.disconnected).toBe(false);
    expect(remove).not.toHaveBeenCalled();

    stopB();
    expect(observer.disconnected).toBe(true);
    expect(remove.mock.calls.filter(([type]) => type === 'visibilitychange')).toHaveLength(1);

    // Stopping twice is harmless, and the next watcher starts afresh.
    stopA();
    stopB();
    const el = element('c');
    const listener = vi.fn();
    watchOnScreen(el, listener);
    expect(FakeIntersectionObserver.live).toHaveLength(1);
    expect(FakeIntersectionObserver.live[0]).not.toBe(observer);
    FakeIntersectionObserver.report(true, el);
    expect(listener.mock.calls).toEqual([[true]]);
  });

  it('lets a stale stop function leave a newer watch on the same element alone', () => {
    const el = element('a');
    const stopFirst = watchOnScreen(el, vi.fn());
    const listener = vi.fn();
    watchOnScreen(el, listener);

    stopFirst();
    FakeIntersectionObserver.report(true, el);

    expect(listener.mock.calls).toEqual([[true]]);
  });

  describe('without IntersectionObserver', () => {
    beforeEach(() => {
      vi.stubGlobal('IntersectionObserver', undefined);
    });

    it('counts every element as in view and reports before returning', () => {
      const listener = vi.fn();
      watchOnScreen(element('a'), listener);

      expect(listener.mock.calls).toEqual([[true]]);
    });

    it('still follows the document', () => {
      const listener = vi.fn();
      const stop = watchOnScreen(element('a'), listener);

      doc.show('hidden');
      doc.show('visible');
      expect(listener.mock.calls).toEqual([[true], [false], [true]]);

      stop();
      doc.show('hidden');
      expect(listener.mock.calls).toEqual([[true], [false], [true]]);
    });

    it('waits for a document that starts hidden', () => {
      doc.visibilityState = 'hidden';
      const listener = vi.fn();
      watchOnScreen(element('a'), listener);

      expect(listener).not.toHaveBeenCalled();

      doc.show('visible');
      expect(listener.mock.calls).toEqual([[true]]);
    });
  });
});
