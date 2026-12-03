/**
 * Spring-loading: a drag that rests on a navigation target opens it, so the
 * same drag can carry on into what opened and drop there, as with Finder's
 * spring-loaded folders. This is the dwell tracker on its own, with no event
 * source and no DOM: the file-drag service (features/branches/dragDrop.ts)
 * tells it what a live drag is over, and it times, paints and opens.
 *
 * A port of Buzz's `spring-loaded-drag.ts`, with its timings, phases and
 * guards. Opening is one-way: `open` is what the target's click calls, and
 * nothing is restored when the drag leaves, drops or is cancelled.
 *
 * What differs from Buzz, and why:
 *
 * - A hover is known by the target's `key`, not by its element. Staged's
 *   project rows re-sort under an OS drag (nothing holds their order still
 *   for one), so the caller resolves the target again on every event and the
 *   element may be a different one for the same project.
 * - There is no "node under the drag" and no window listener. Those told a
 *   real `dragleave` from a child boundary; the caller hit-tests a point, so
 *   it reports plainly which target the drag is over, or that it is over none.
 * - The layout-shift guard is stricter. Opening a target can put another one
 *   under a drag that has not moved. Buzz keeps that one shut only until the
 *   drag is reported at any other point, and a hand holding a drag still
 *   drifts by a pixel within a few frames, so the target would arm after all
 *   and one rest could open two things in a row. Here "has not moved" allows
 *   for that drift (`SPRING_LOAD_SLOP_PX`), and the target that slid under
 *   the drag stays shut for as long as the drag is reported over it, however
 *   far it then moves: the drag has to go somewhere else and come back.
 */

/** How long a file drag rests on a target before it opens, as in Finder. */
export const SPRING_LOAD_DELAY_MS = 700;
/** The highlight waits this long, inside the delay, so a drag that only
 * passes over a target does not flash it. */
export const SPRING_LOAD_GRACE_MS = 80;
/** The double blink fills the end of the delay: off, on, off, on in equal
 * phases of 75 ms, as in Finder. Reduced motion skips it. */
export const SPRING_LOAD_BLINK_MS = 300;
const BLINK_PHASES = ['off', 'on', 'off', 'on'] as const;
/** The drag source repeats its event while a drag rests on a target. With
 * none for this long, the drag ended without saying so. A target whose delay
 * is over loses its highlight, and a quiet one treats the next event as a new
 * drag. */
export const SPRING_LOAD_STALE_MS = 1000;
/** A drag held still drifts. Until it is this far from where a target opened
 * it has not moved, and what turns up under it slid there. The same distance
 * as the in-app drags' threshold (`DRAG_THRESHOLD` in pointerDrag.ts). */
export const SPRING_LOAD_SLOP_PX = 4;

/** Set on the hovered target once the grace period is over: "on" while it is
 * highlighted and "off" in the gaps of the blink. Each target's own styles
 * paint it; app.css switches its transitions off. */
export const SPRING_LOAD_ATTRIBUTE = 'data-spring-loaded';

export type SpringLoadPoint = { x: number; y: number };

/** As much of an element as the tracker touches, so it runs without a DOM. */
export type SpringLoadSurface = {
  setAttribute(name: string, value: string): void;
  removeAttribute(name: string): void;
  readonly isConnected: boolean;
};

export type SpringLoadTarget = {
  /** What would open. One hover lasts for as long as the drag reports this key. */
  key: string;
  /** The element a click would activate; it takes the highlight. */
  element: SpringLoadSurface;
  /** Already open: no highlight and no timer. */
  active?: boolean;
  /** Opens the target as its click would. */
  open: () => void;
};

type Hover = {
  target: SpringLoadTarget;
  /** What the element is painted as, to carry over if the element changes. */
  painted: 'on' | 'off' | undefined;
  /** Where the drag was last reported over the target. */
  x: number;
  y: number;
  /** Counting down, then waiting for the next event, then quiet once opened. */
  phase: 'armed' | 'due' | 'quiet';
  timer: ReturnType<typeof setTimeout> | undefined;
};

/**
 * Left by a target that opened. Opening can shift the layout and put another
 * target under a drag that has not moved: selecting a project scrolls the
 * sidebar to its row, and opening one from a home card puts the sidebar where
 * the card was. That target was not chosen, so it stays shut.
 */
type Guard = {
  /** Where the drag was when the target opened. */
  x: number;
  y: number;
  /** The drag has not moved from there, give or take the slop. Whatever is
   * under it is taken to have slid there. Once false it stays false. */
  resting: boolean;
  /** The target that slid under the drag, shut until the drag is reported
   * over something else. Undefined when nothing did, or while the target
   * that opened is still the one under the drag. */
  key: string | undefined;
};

export type SpringLoadTracker = {
  /**
   * A live drag was reported at `point`, over `target` or over none. Call it
   * for every event of a drag that may spring, wherever the drag is: an event
   * away from the hovered target is what ends its hover.
   */
  over(target: SpringLoadTarget | null, point: SpringLoadPoint): void;
  /** The drag left the target, or the target went away: nothing opens. */
  cancel(): void;
  /** A drop or the end of the drag: the next drag starts with no guard. */
  end(): void;
  /** The target the drag is resting on, if any. */
  readonly hovered: SpringLoadTarget | null;
};

function prefersReducedMotion(): boolean {
  return !!globalThis.matchMedia?.('(prefers-reduced-motion: reduce)').matches;
}

/** One drag hovers one target, so one tracker serves every target. */
export function createSpringLoadTracker(): SpringLoadTracker {
  let hover: Hover | undefined;
  let guard: Guard | undefined;
  /** When the drag was last reported, over a target or over none. */
  let seen = -Infinity;

  function paint(current: Hover, state?: 'on' | 'off') {
    current.painted = state;
    if (state) current.target.element.setAttribute(SPRING_LOAD_ATTRIBUTE, state);
    else current.target.element.removeAttribute(SPRING_LOAD_ATTRIBUTE);
  }

  function cancel() {
    if (!hover) return;
    clearTimeout(hover.timer);
    paint(hover);
    hover = undefined;
  }

  function spring(current: Hover) {
    clearTimeout(current.timer);
    current.timer = undefined;
    // The hover stays until the drag leaves, so a resting drag opens once.
    current.phase = 'quiet';
    paint(current);
    guard = { x: current.x, y: current.y, resting: true, key: undefined };
    if (current.target.element.isConnected) current.target.open();
  }

  /** The delay is over. A cancelled drag may be reported by no event at all,
   * so the timer opens nothing: the target's next event does, which proves
   * the drag is still on it. Without one the highlight is dropped. */
  function due(current: Hover) {
    current.phase = 'due';
    paint(current, 'on');
    current.timer = setTimeout(cancel, SPRING_LOAD_STALE_MS);
  }

  function arm(current: Hover) {
    const reducedMotion = prefersReducedMotion();
    // Each step is a painted state and how long it lasts; then the delay is over.
    const steps: [state: 'on' | 'off' | undefined, ms: number][] = [
      [undefined, SPRING_LOAD_GRACE_MS],
      [
        'on',
        SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS - (reducedMotion ? 0 : SPRING_LOAD_BLINK_MS),
      ],
      ...(reducedMotion
        ? []
        : BLINK_PHASES.map(
            (state) => [state, SPRING_LOAD_BLINK_MS / BLINK_PHASES.length] as [typeof state, number]
          )),
    ];
    // Each step is timed from the start, so a late timer does not add up.
    const start = Date.now();
    let elapsed = 0;
    const step = (index: number) => {
      const [state, ms] = steps[index] ?? [];
      if (ms === undefined) return due(current);
      paint(current, state);
      elapsed += ms;
      current.timer = setTimeout(() => step(index + 1), start + elapsed - Date.now());
    };
    current.phase = 'armed';
    step(0);
  }

  return {
    over(target, { x, y }) {
      const now = Date.now();
      // The source repeats its event under a live drag, so one that comes
      // after a long silence is taken for a new drag.
      const resumed = now - seen > SPRING_LOAD_STALE_MS;
      seen = now;
      // A drag reported over another target, or over none, has left this one.
      // And a quiet hover has no timer to end it: one left behind by a drag
      // that ended without saying so must not keep the next drag shut.
      if (hover && (hover.target.key !== target?.key || (resumed && hover.phase === 'quiet'))) {
        cancel();
      }
      if (guard) {
        if (Math.hypot(x - guard.x, y - guard.y) >= SPRING_LOAD_SLOP_PX) guard.resting = false;
        if (guard.resting) {
          // Still where the target opened, so whatever is here now slid here.
          // (A hover at this point is the target that opened, already quiet.)
          if (!hover) guard.key = target?.key;
        } else if (resumed || !target || target.key !== guard.key) {
          // The drag has moved, and is over something other than what slid
          // under it: it is free to open things again. So is a new drag, which
          // is what a report from elsewhere after a silence is. A drag that
          // repeats slowly where it rests is the case above, and stays shut.
          guard = undefined;
        }
      }
      if (!target) return;
      let current = hover;
      if (!current) {
        // Either the drag is resting where a target opened, or it is still
        // over the target that slid under it then.
        if (guard) return;
        current = hover = { target, painted: undefined, x, y, phase: 'quiet', timer: undefined };
        if (!target.active) arm(current);
      } else if (current.target.element !== target.element) {
        // The same target on another element: the highlight moves with it.
        const { painted } = current;
        paint(current);
        current.target = target;
        paint(current, painted);
      }
      // The latest callback opens, and the latest point is where it sprang.
      Object.assign(current, { target, x, y });
      if (current.phase === 'due') spring(current);
    },
    cancel,
    end() {
      guard = undefined;
      seen = -Infinity;
      cancel();
    },
    get hovered() {
      return hover?.target ?? null;
    },
  };
}
