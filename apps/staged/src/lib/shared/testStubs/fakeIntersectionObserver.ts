import { vi } from 'vitest';

/**
 * A stand-in for IntersectionObserver that reports only when a test says so.
 * jsdom has none and lays nothing out, so tests name what is in the viewport.
 */
export class FakeIntersectionObserver {
  static instances: FakeIntersectionObserver[] = [];

  /** The observers that have not been disconnected. */
  static get live(): FakeIntersectionObserver[] {
    return FakeIntersectionObserver.instances.filter((observer) => !observer.disconnected);
  }

  /** Report `intersecting` for each element to whichever observer watches it. */
  static report(intersecting: boolean, ...elements: Element[]): void {
    for (const observer of FakeIntersectionObserver.live) {
      const entries = elements
        .filter((element) => observer.observed.has(element))
        .map((target) => ({ target, isIntersecting: intersecting }));
      if (entries.length > 0) {
        observer.callback(
          entries as unknown as IntersectionObserverEntry[],
          observer as unknown as IntersectionObserver
        );
      }
    }
  }

  /** Report `intersecting` for everything any observer watches. */
  static reportAll(intersecting: boolean): void {
    for (const observer of FakeIntersectionObserver.live) {
      FakeIntersectionObserver.report(intersecting, ...observer.observed);
    }
  }

  static install(): void {
    FakeIntersectionObserver.instances = [];
    vi.stubGlobal('IntersectionObserver', FakeIntersectionObserver);
  }

  observed = new Set<Element>();
  disconnected = false;

  constructor(readonly callback: IntersectionObserverCallback) {
    FakeIntersectionObserver.instances.push(this);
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

  takeRecords(): IntersectionObserverEntry[] {
    return [];
  }
}

/** Flip `document.visibilityState` and tell its listeners, as the browser does. */
export function setDocumentVisibility(state: DocumentVisibilityState): void {
  vi.spyOn(document, 'visibilityState', 'get').mockReturnValue(state);
  document.dispatchEvent(new Event('visibilitychange'));
}
