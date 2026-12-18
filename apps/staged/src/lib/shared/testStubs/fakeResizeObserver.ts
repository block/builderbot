import { vi } from 'vitest';

/**
 * A stand-in for ResizeObserver that reports only when a test says so. jsdom
 * has none and lays nothing out, so tests name the width a box came out at.
 */
export class FakeResizeObserver {
  static instances: FakeResizeObserver[] = [];

  /** The observers that have not been disconnected. */
  static get live(): FakeResizeObserver[] {
    return FakeResizeObserver.instances.filter((observer) => !observer.disconnected);
  }

  /** Report `width` for each element to whichever observer watches it. */
  static report(width: number, ...elements: Element[]): void {
    for (const observer of FakeResizeObserver.live) {
      const entries = elements
        .filter((element) => observer.observed.has(element))
        .map((target) => ({
          target,
          borderBoxSize: [{ inlineSize: width, blockSize: width }],
          contentRect: { width, height: width },
        }));
      if (entries.length > 0) {
        observer.callback(
          entries as unknown as ResizeObserverEntry[],
          observer as unknown as ResizeObserver
        );
      }
    }
  }

  static install(): void {
    FakeResizeObserver.instances = [];
    vi.stubGlobal('ResizeObserver', FakeResizeObserver);
  }

  observed = new Set<Element>();
  disconnected = false;

  constructor(readonly callback: ResizeObserverCallback) {
    FakeResizeObserver.instances.push(this);
  }

  observe(element: Element): void {
    this.observed.add(element);
  }

  unobserve(element: Element): void {
    this.observed.delete(element);
  }

  disconnect(): void {
    this.observed.clear();
    this.disconnected = true;
  }
}
