/**
 * The width an element is laid out at, in CSS pixels: its own, before any
 * transform on it or above it.
 *
 * Every watcher shares one ResizeObserver, created with the first watcher and
 * released with the last, so a board of a few hundred spinners costs one
 * observer rather than one per icon. The observer reports once layout has
 * settled and before the frame is painted, so nothing here forces a layout
 * and a listener's change is in the frame it was measured for.
 */

type Listener = (width: number) => void;

const listeners = new Map<Element, Listener>();
let observer: ResizeObserver | null = null;

function onResize(entries: ResizeObserverEntry[]): void {
  // A batch can carry several entries for one element; the last is current.
  const widths = new Map<Listener, number>();
  for (const entry of entries) {
    const listener = listeners.get(entry.target);
    if (!listener) continue;
    widths.set(listener, entry.borderBoxSize?.[0]?.inlineSize ?? entry.contentRect.width);
  }
  for (const [listener, width] of widths) listener(width);
}

/**
 * Calls `listener` with `element`'s border-box width once it has been laid
 * out and again whenever that changes, and returns the function that stops
 * it. One watcher per element.
 *
 * An element that is not rendered reports 0. Where ResizeObserver is missing
 * the listener is never called, so a caller keeps whatever it assumed.
 */
export function watchLayoutWidth(element: Element, listener: Listener): () => void {
  if (typeof ResizeObserver === 'undefined') return () => {};
  listeners.set(element, listener);
  observer ??= new ResizeObserver(onResize);
  observer.observe(element);

  return () => {
    if (listeners.get(element) !== listener) return;
    listeners.delete(element);
    observer?.unobserve(element);
    if (listeners.size > 0) return;
    observer?.disconnect();
    observer = null;
  };
}
