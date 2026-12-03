/**
 * Shared drag-drop service for file drops via Tauri native events.
 *
 * Registers a single global Tauri `onDragDropEvent` listener instead of one
 * per component. Each subscriber registers its DOM element and callbacks;
 * the service hit-tests the drag position against all registered elements
 * and dispatches to the topmost match (last registered wins when elements
 * overlap, e.g. a modal over a branch card).
 *
 * This eliminates the O(N) listener storm that caused UI freezes when
 * multiple branch cards were rendered.
 *
 * The same listener drives spring-loading (shared/springLoad.ts): a drag that
 * carries files and rests on a navigation target opens it, so the drag can
 * carry on to a drop target that was not on screen. Spring-load zones are a
 * registry of their own, see `subscribeSpringLoad`.
 */

import type { UnlistenFn } from '../../transport';
import { isTauri } from '../../transport';
import {
  createSpringLoadTracker,
  SPRING_LOAD_STALE_MS,
  type SpringLoadTarget,
} from '../../shared/springLoad';

export type DragDropSubscription = {
  /** The card's root DOM element, used for hit-testing. */
  element: HTMLElement;
  /** Called when the drag enters/leaves this card's bounds. */
  onDragOver: (over: boolean) => void;
  /** Called when files are dropped on this card. */
  onDrop: (paths: string[]) => void;
  /**
   * When true, this subscriber blocks all earlier subscribers from receiving
   * events — even at positions outside this element's bounds. Use this for
   * modal dialogs whose backdrop overlay covers the entire viewport.
   */
  blocking?: boolean;
};

/**
 * Somewhere a resting file drag opens what it rests on. A zone is one element
 * holding any number of targets (a list of rows) or exactly one (a button).
 */
export type SpringLoadZone = {
  /** The element the zone's targets are inside, or the one target itself. */
  element: HTMLElement;
  /**
   * The target a drag is over, given the topmost element at the drag's point,
   * which is `element` or inside it. Null where the zone has nothing to open.
   * Resolved again on every event, so it may answer from the live DOM and
   * from state that changes during the drag.
   */
  targetAt: (hit: Element) => SpringLoadTarget | null;
};

let subscribers: DragDropSubscription[] = [];
let springZones: SpringLoadZone[] = [];
// The order subscribers and zones registered in, across both registries, so a
// blocking subscriber blocks the zones that came before it as it blocks the
// subscribers that did.
let registrations = 0;
const registeredAt = new WeakMap<object, number>();
let globalUnlisten: UnlistenFn | null = null;
let initPromise: Promise<void> | null = null;
let coveredElement: HTMLElement | null = null;

// The drag in progress. `over` carries only a position, so what the drag
// carries is remembered from its `enter`. The native handler reports every
// drag over the webview, a text selection or an in-page drag included, and
// those arrive with no paths: only a drag with files may spring. An `enter`
// is also the one sure sign of a new drag, see `handleEvent`.
let dragCarriesFiles = false;
/** Where and when the drag was last reported, null when none is over the window. */
let lastPoint: { x: number; y: number; seen: number } | null = null;

const springLoad = createSpringLoadTracker();
/** The zone whose target the tracker was last told about. */
let springHoverZone: SpringLoadZone | null = null;

/**
 * Exclude every subscriber inside `element` from hit-testing until cleared.
 *
 * App.svelte sets this to the workspace while settings or the diff view cover
 * it: the branch cards underneath stay mounted and subscribed, and their
 * geometry still matches the cursor, so without this a native drop over the
 * settings page would land on a card the user cannot see. Checked per event
 * rather than registered as a `blocking` subscriber from the cover so that a
 * card mounted after the cover went up (change feed) cannot out-rank it.
 */
export function setDragDropCoveredElement(element: HTMLElement | null): void {
  coveredElement = element;
  if (currentHover && isCovered(currentHover)) {
    currentHover.onDragOver(false);
    currentHover = null;
  }
  if (springHoverZone && isCovered(springHoverZone)) cancelSpringHover();
}

function isCovered(sub: { element: HTMLElement }): boolean {
  return coveredElement !== null && coveredElement.contains(sub.element);
}

/** Check if a logical position is within an element's bounding rect. */
function isPositionOverElement(el: HTMLElement, x: number, y: number): boolean {
  const rect = el.getBoundingClientRect();
  // Tauri on macOS gives logical coordinates that match getBoundingClientRect.
  return x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom;
}

/** The currently hovered subscriber (tracked to avoid redundant callbacks). */
let currentHover: DragDropSubscription | null = null;

/** Tell the subscriber under the drag, and the one it left, about the hover. */
function updateDropHover(x: number, y: number) {
  // Find which subscriber the cursor is over.
  // Iterate in reverse so that later subscribers (e.g. modals layered on
  // top of branch cards) take priority over earlier ones at the same
  // coordinates.
  let found: DragDropSubscription | null = null;
  for (let i = subscribers.length - 1; i >= 0; i--) {
    if (isCovered(subscribers[i])) continue;
    if (isPositionOverElement(subscribers[i].element, x, y)) {
      found = subscribers[i];
      break;
    }
    // A blocking subscriber (e.g. a modal with a backdrop) prevents events
    // from reaching any earlier subscribers, even outside its own bounds.
    if (subscribers[i].blocking) {
      break;
    }
  }

  if (found !== currentHover) {
    // Left the previous card
    if (currentHover) {
      currentHover.onDragOver(false);
    }
    // Entered a new card
    if (found) {
      found.onDragOver(true);
    }
    currentHover = found;
  }
}

// A subscriber that mounts under a drag in progress (the project or the
// dialog a spring-load just opened) has seen no event, and gets none until
// the drag is reported again. Hit-test once more where the drag last was, a
// frame later so the new element has its layout. Only the drop hover: this is
// no proof of a live drag, so the spring-load tracker is not told. And only
// for a drag reported within the stale window, which one that has just sprung
// a target always is: a drag that ended without a `leave` must not light up
// whatever mounts at its last point from then on.
let rehitQueued = false;
function dragIsFresh(): boolean {
  return lastPoint !== null && Date.now() - lastPoint.seen <= SPRING_LOAD_STALE_MS;
}
function queueDropRehit() {
  if (rehitQueued || !dragIsFresh()) return;
  rehitQueued = true;
  const run = () => {
    rehitQueued = false;
    if (lastPoint && dragIsFresh()) updateDropHover(lastPoint.x, lastPoint.y);
  };
  if (typeof requestAnimationFrame === 'function') requestAnimationFrame(run);
  else setTimeout(run, 0);
}

/**
 * A zone under a modal must not spring: opening it would navigate behind the
 * dialog, and views close their dialogs when they are navigated away from. As
 * for subscribers, a blocking subscriber blocks everything registered before
 * it; a zone inside the blocking element itself is part of the modal.
 */
function isSpringBlocked(zone: SpringLoadZone): boolean {
  const order = registeredAt.get(zone) ?? 0;
  return subscribers.some(
    (sub) =>
      sub.blocking &&
      !isCovered(sub) &&
      (registeredAt.get(sub) ?? 0) > order &&
      !sub.element.contains(zone.element)
  );
}

/**
 * The spring-load target under the drag. Subscribers are hit-tested by their
 * rectangles, which is sound for a card that is either on screen or covered
 * as a whole. Spring-load zones are not: a row scrolled out of its list keeps
 * a rectangle (under the top bar, say), the home layer's cards keep theirs
 * under the project layer, and any dialog may sit on top. So the DOM answers
 * instead: the target must be what `elementFromPoint` finds, which leaves out
 * whatever is clipped, covered or behind a backdrop. The service's own
 * covered and blocking rules are applied as well, so the two registries
 * never disagree about what a modal or a cover hides.
 */
function springTargetAt(
  x: number,
  y: number
): { zone: SpringLoadZone; target: SpringLoadTarget } | null {
  if (springZones.length === 0) return null;
  const hit = document.elementFromPoint(x, y);
  if (!hit) return null;
  // The innermost zone holding the hit: a button inside a list of rows.
  let zone: SpringLoadZone | null = null;
  for (const candidate of springZones) {
    if (!candidate.element.contains(hit)) continue;
    if (!zone || zone.element.contains(candidate.element)) zone = candidate;
  }
  if (!zone || isCovered(zone) || isSpringBlocked(zone)) return null;
  const target = zone.targetAt(hit);
  return target ? { zone, target } : null;
}

/**
 * A live drag event at this point: start, keep or end a spring-load hover.
 *
 * As in Buzz, a target whose delay is over opens on the next event that finds
 * the drag still on it, not from its timer, so a drag that was cancelled
 * without a `leave` opens nothing. That needs `over` to repeat under a
 * pointer that is not moving. On macOS it should: AppKit repeats
 * `draggingUpdated:` for a still drag unless the view opts out through
 * `wantsPeriodicDraggingUpdates`, and neither WKWebView nor wry's subclass of
 * it implements that. This has not been watched on a real drag. Were `over`
 * to come only with movement, a still drag would open at its next nudge, or
 * lose its highlight after the stale window.
 */
function updateSpringHover(x: number, y: number) {
  if (!dragCarriesFiles) return;
  const found = springTargetAt(x, y);
  springHoverZone = found?.zone ?? null;
  springLoad.over(found?.target ?? null, { x, y });
}

function cancelSpringHover() {
  springHoverZone = null;
  springLoad.cancel();
}

/** The drag was dropped, left the window or was cancelled. */
function endDrag() {
  dragCarriesFiles = false;
  lastPoint = null;
  springHoverZone = null;
  springLoad.end();
  if (currentHover) {
    currentHover.onDragOver(false);
    currentHover = null;
  }
}

function handleEvent(type: string, x: number, y: number, paths?: string[]) {
  if (type === 'enter' || type === 'over') {
    if (type === 'enter') {
      // A new drag, whatever became of the last one. A drag that was dropped
      // or left the window has ended its spring-load state already. One that
      // was cancelled may not have said so (whether Escape arrives as a
      // `leave` is not verified), and the tracker tells drags apart by
      // nothing else: an opened target and the guard it left would stay shut
      // for this drag. Any `enter` does it, with files or without.
      springHoverZone = null;
      springLoad.end();
      dragCarriesFiles = (paths?.length ?? 0) > 0;
    }
    lastPoint = { x, y, seen: Date.now() };
    updateDropHover(x, y);
    updateSpringHover(x, y);
  } else if (type === 'drop') {
    // Find the drop target (reverse order — prefer topmost element). A
    // spring-load target never claims the drop: one inside a subscriber
    // leaves it to that subscriber, and one outside any takes nothing.
    for (let i = subscribers.length - 1; i >= 0; i--) {
      if (isCovered(subscribers[i])) continue;
      if (isPositionOverElement(subscribers[i].element, x, y)) {
        subscribers[i].onDrop(paths ?? []);
        break;
      }
      if (subscribers[i].blocking) {
        break;
      }
    }
    endDrag();
  } else if (type === 'leave') {
    endDrag();
  }
}

function ensureGlobalListener(): Promise<void> {
  if (initPromise) return initPromise;

  if (!isTauri) {
    // Native drag-drop is a Tauri-only feature; no-op in web mode
    initPromise = Promise.resolve();
    return initPromise;
  }

  initPromise = import('@tauri-apps/api/webview').then(({ getCurrentWebview }) => {
    return getCurrentWebview()
      .onDragDropEvent((event) => {
        const { type } = event.payload;
        if (type === 'enter') {
          const { x, y } = event.payload.position;
          handleEvent('enter', x, y, event.payload.paths);
        } else if (type === 'over') {
          const { x, y } = event.payload.position;
          handleEvent('over', x, y);
        } else if (type === 'drop') {
          const { x, y } = event.payload.position;
          handleEvent('drop', x, y, event.payload.paths);
        } else if (type === 'leave') {
          handleEvent('leave', 0, 0);
        }
      })
      .then((unlisten) => {
        globalUnlisten = unlisten;
      });
  });

  return initPromise;
}

/**
 * Tear down the global listener when neither registry has anyone left. What
 * is known of the drag in progress goes with it: the rest of that drag will
 * not be heard, and a later listener may come in on the middle of another
 * one, whose `over` events must not pass for a drag that carried files.
 */
function releaseGlobalListenerIfIdle() {
  if (subscribers.length > 0 || springZones.length > 0 || !globalUnlisten) return;
  globalUnlisten();
  globalUnlisten = null;
  initPromise = null;
  endDrag();
}

/**
 * Subscribe a component to drag-drop events.
 *
 * The global listener is lazily created on the first subscription and
 * torn down when the last subscriber unsubscribes. Later subscribers
 * take priority when elements overlap (e.g. modals over cards).
 *
 * Returns an unsubscribe function.
 */
export function subscribeDragDrop(sub: DragDropSubscription): () => void {
  subscribers.push(sub);
  registeredAt.set(sub, ++registrations);
  ensureGlobalListener();
  queueDropRehit();

  return () => {
    subscribers = subscribers.filter((s) => s !== sub);
    if (currentHover === sub) {
      currentHover = null;
    }
    releaseGlobalListenerIfIdle();
  };
}

/**
 * Register somewhere a resting file drag opens what it rests on.
 *
 * Zones count towards keeping the global listener alive: the pages that have
 * spring-load targets (the home grid, the sidebar) may have no drop
 * subscriber mounted at all. They are hit-tested apart from the subscribers
 * and never take a hover or a drop from them, so a target may sit inside a
 * drop zone (a branch card's New note button).
 *
 * Returns an unsubscribe function.
 */
export function subscribeSpringLoad(zone: SpringLoadZone): () => void {
  springZones.push(zone);
  registeredAt.set(zone, ++registrations);
  ensureGlobalListener();

  return () => {
    springZones = springZones.filter((z) => z !== zone);
    // A target that goes away under the drag opens nothing.
    if (springHoverZone === zone) cancelSpringHover();
    releaseGlobalListenerIfIdle();
  };
}
