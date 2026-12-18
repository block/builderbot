import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { FakeResizeObserver } from './testStubs/fakeResizeObserver';

// The registry against a hand-driven observer: node has none.

let watchLayoutWidth: typeof import('./layoutWidth').watchLayoutWidth;
const element = (name: string) => ({ name }) as unknown as Element;

beforeEach(async () => {
  FakeResizeObserver.install();
  // The observer and the watch list are module state.
  vi.resetModules();
  ({ watchLayoutWidth } = await import('./layoutWidth'));
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('watchLayoutWidth', () => {
  it('says nothing until the observer reports, then passes each width on', () => {
    const el = element('a');
    const listener = vi.fn();
    watchLayoutWidth(el, listener);

    expect(listener).not.toHaveBeenCalled();

    FakeResizeObserver.report(9.75, el);
    FakeResizeObserver.report(13, el);

    expect(listener.mock.calls).toEqual([[9.75], [13]]);
  });

  it('reports the border box, and the content box where an engine has no border box sizes', () => {
    const el = element('a');
    const listener = vi.fn();
    watchLayoutWidth(el, listener);
    const [observer] = FakeResizeObserver.instances;

    observer.callback(
      [
        { target: el, borderBoxSize: [{ inlineSize: 11.375 }], contentRect: { width: 3 } },
        { target: el, contentRect: { width: 12 } },
      ] as unknown as ResizeObserverEntry[],
      observer as unknown as ResizeObserver
    );

    // Two entries for one element in a batch: the last is current.
    expect(listener.mock.calls).toEqual([[12]]);
  });

  it('tells each watcher about its own element only', () => {
    const [a, b] = [element('a'), element('b')];
    const [first, second] = [vi.fn(), vi.fn()];
    watchLayoutWidth(a, first);
    watchLayoutWidth(b, second);

    FakeResizeObserver.report(10, b);

    expect(first).not.toHaveBeenCalled();
    expect(second.mock.calls).toEqual([[10]]);
  });

  it('shares one observer and releases it with the last watcher', () => {
    const [a, b] = [element('a'), element('b')];
    const stopA = watchLayoutWidth(a, vi.fn());
    const stopB = watchLayoutWidth(b, vi.fn());

    expect(FakeResizeObserver.instances).toHaveLength(1);
    const [observer] = FakeResizeObserver.instances;
    expect([...observer.observed]).toEqual([a, b]);

    stopA();
    expect([...observer.observed]).toEqual([b]);
    expect(observer.disconnected).toBe(false);

    stopB();
    expect(observer.disconnected).toBe(true);

    // A watcher after the last one left gets a fresh observer.
    watchLayoutWidth(a, vi.fn());
    expect(FakeResizeObserver.live).toHaveLength(1);
    expect(FakeResizeObserver.instances).toHaveLength(2);
  });

  it('stops calling a listener once it is stopped, and stopping twice is harmless', () => {
    const el = element('a');
    const other = element('b');
    const listener = vi.fn();
    const stop = watchLayoutWidth(el, listener);
    watchLayoutWidth(other, vi.fn());
    const [observer] = FakeResizeObserver.instances;

    stop();
    stop();
    // An entry queued before the stop.
    observer.callback(
      [{ target: el, contentRect: { width: 14 } }] as unknown as ResizeObserverEntry[],
      observer as unknown as ResizeObserver
    );

    expect(listener).not.toHaveBeenCalled();
    expect(observer.disconnected).toBe(false);
  });

  it('leaves a later watcher of the same element alone when an earlier one stops', () => {
    const el = element('a');
    const stopFirst = watchLayoutWidth(el, vi.fn());
    const second = vi.fn();
    watchLayoutWidth(el, second);

    stopFirst();
    FakeResizeObserver.report(12, el);

    expect(second.mock.calls).toEqual([[12]]);
  });

  it('never calls the listener where there is no ResizeObserver', async () => {
    vi.stubGlobal('ResizeObserver', undefined);
    vi.resetModules();
    ({ watchLayoutWidth } = await import('./layoutWidth'));
    const listener = vi.fn();

    const stop = watchLayoutWidth(element('a'), listener);

    expect(listener).not.toHaveBeenCalled();
    expect(() => stop()).not.toThrow();
  });
});
