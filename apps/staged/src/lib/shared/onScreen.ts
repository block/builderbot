/**
 * Whether an element is worth animating: the document is showing and the
 * element's box intersects the viewport.
 *
 * Every watcher shares one IntersectionObserver and one `visibilitychange`
 * listener, both created with the first watcher and released with the last,
 * so a board of a few hundred spinners costs one of each rather than one per
 * icon.
 *
 * This knows nothing about workspace layers: a covered layer's elements still
 * intersect the viewport (the observer does not see occlusion), so a caller
 * inside one combines this with `useWorkspaceLayer().visible`.
 */

type Listener = (onScreen: boolean) => void;

interface Watch {
  listener: Listener;
  /** null until the observer's first report for the element. */
  intersecting: boolean | null;
  /** The value the listener last heard; false until it hears anything. */
  reported: boolean;
}

const watches = new Map<Element, Watch>();
let observer: IntersectionObserver | null = null;

function documentVisible(): boolean {
  return document.visibilityState !== 'hidden';
}

function report(watch: Watch): void {
  const onScreen = watch.intersecting === true && documentVisible();
  if (onScreen === watch.reported) return;
  watch.reported = onScreen;
  watch.listener(onScreen);
}

function onIntersections(entries: IntersectionObserverEntry[]): void {
  // A batch can carry several entries for one element; the last is current.
  const changed = new Set<Watch>();
  for (const entry of entries) {
    const watch = watches.get(entry.target);
    if (!watch) continue;
    watch.intersecting = entry.isIntersecting;
    changed.add(watch);
  }
  for (const watch of changed) report(watch);
}

function onVisibilityChange(): void {
  for (const watch of watches.values()) report(watch);
}

/**
 * Calls `listener` whenever `element` goes on or off screen, and returns the
 * function that stops it. One watcher per element.
 *
 * The element counts as off screen until the observer's first report, which
 * arrives with the next frame, so the listener is only called once there is
 * something to say: nothing that is off screen starts an animation just to
 * have it stopped. Where IntersectionObserver is missing every element counts
 * as intersecting and only the document's visibility is followed; the
 * listener then hears `true` before this returns if the document is showing.
 */
export function watchOnScreen(element: Element, listener: Listener): () => void {
  const watch: Watch = { listener, intersecting: null, reported: false };
  if (watches.size === 0) document.addEventListener('visibilitychange', onVisibilityChange);
  watches.set(element, watch);

  if (typeof IntersectionObserver === 'undefined') {
    watch.intersecting = true;
    report(watch);
  } else {
    observer ??= new IntersectionObserver(onIntersections);
    observer.observe(element);
  }

  return () => {
    if (watches.get(element) !== watch) return;
    watches.delete(element);
    observer?.unobserve(element);
    if (watches.size > 0) return;
    observer?.disconnect();
    observer = null;
    document.removeEventListener('visibilitychange', onVisibilityChange);
  };
}
