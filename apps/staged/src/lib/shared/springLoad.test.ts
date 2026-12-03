import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  createSpringLoadTracker,
  SPRING_LOAD_ATTRIBUTE,
  SPRING_LOAD_BLINK_MS,
  SPRING_LOAD_DELAY_MS,
  SPRING_LOAD_GRACE_MS,
  SPRING_LOAD_SLOP_PX,
  SPRING_LOAD_STALE_MS,
  type SpringLoadTarget,
  type SpringLoadTracker,
} from './springLoad';

/** As much of an element as the tracker touches. */
class Surface {
  isConnected = true;
  private readonly attributes = new Map<string, string>();
  setAttribute(name: string, value: string) {
    this.attributes.set(name, value);
  }
  removeAttribute(name: string) {
    this.attributes.delete(name);
  }
  /** "on", "off", or null while nothing is painted. */
  get painted(): string | null {
    return this.attributes.get(SPRING_LOAD_ATTRIBUTE) ?? null;
  }
}

type Row = SpringLoadTarget & { element: Surface; open: ReturnType<typeof vi.fn<() => void>> };

function row(key: string, extra: Partial<SpringLoadTarget> = {}): Row {
  return { key, element: new Surface(), open: vi.fn<() => void>(), ...extra } as Row;
}

const BLINK_STEP = SPRING_LOAD_BLINK_MS / 4;
/** How often the drag source is taken to repeat its event under a still drag. */
const REPEAT_MS = 50;

let tracker: SpringLoadTracker;
let point: { x: number; y: number };

/** The drag is reported where it is, over `target` or over none. */
function over(target: SpringLoadTarget | null) {
  tracker.over(target, { ...point });
}
/** The drag moves a pixel, as a hand holding it still does, and is reported there. */
function move(target: SpringLoadTarget | null) {
  point.x += 1;
  over(target);
}
/** The drag moves on purpose, further than a still hand drifts, and is reported there. */
function carry(target: SpringLoadTarget | null) {
  point.x += SPRING_LOAD_SLOP_PX;
  over(target);
}
function rest(ms: number) {
  vi.advanceTimersByTime(ms);
}
/** The drag rests on `target`, reported every REPEAT_MS at the same point. */
function hold(target: SpringLoadTarget, ms: number) {
  for (let left = ms; left > 0; left -= REPEAT_MS) {
    rest(Math.min(left, REPEAT_MS));
    over(target);
  }
}

beforeEach(() => {
  vi.useFakeTimers();
  tracker = createSpringLoadTracker();
  point = { x: 100, y: 100 };
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe('a file drag resting on a target', () => {
  it('highlights after the grace period, blinks twice, then opens once on the next event', () => {
    const a = row('a');
    over(a);
    expect(a.element.painted).toBeNull();

    rest(SPRING_LOAD_GRACE_MS - 1);
    expect(a.element.painted).toBeNull();
    rest(1);
    expect(a.element.painted).toBe('on');

    // Steady until the blink fills the end of the delay: off, on, off, on.
    rest(SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS - SPRING_LOAD_BLINK_MS - 1);
    expect(a.element.painted).toBe('on');
    rest(1);
    expect(a.element.painted).toBe('off');
    rest(BLINK_STEP);
    expect(a.element.painted).toBe('on');
    rest(BLINK_STEP);
    expect(a.element.painted).toBe('off');
    rest(BLINK_STEP);
    expect(a.element.painted).toBe('on');

    // The delay is over: the fill stays on and the target waits for the drag.
    rest(BLINK_STEP);
    expect(a.element.painted).toBe('on');
    expect(a.open).not.toHaveBeenCalled();

    over(a);
    expect(a.open).toHaveBeenCalledTimes(1);
    expect(a.element.painted).toBeNull();

    // Resting on after it opened: it opened once.
    hold(a, 3 * SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(1);
    expect(a.element.painted).toBeNull();
  });

  it('keeps the highlight and skips the blink under reduced motion', () => {
    vi.stubGlobal('matchMedia', (query: string) => ({
      matches: query === '(prefers-reduced-motion: reduce)',
    }));
    const a = row('a');
    over(a);
    rest(SPRING_LOAD_GRACE_MS);
    expect(a.element.painted).toBe('on');
    for (let t = SPRING_LOAD_GRACE_MS; t < SPRING_LOAD_DELAY_MS; t += 5) {
      rest(5);
      expect(a.element.painted).toBe('on');
    }
    over(a);
    expect(a.open).toHaveBeenCalledTimes(1);
  });

  it('neither restarts nor cancels the delay when the drag moves within the target', () => {
    const a = row('a');
    over(a);
    for (let t = 0; t < SPRING_LOAD_DELAY_MS - REPEAT_MS; t += REPEAT_MS) {
      rest(REPEAT_MS);
      move(a);
    }
    expect(a.open).not.toHaveBeenCalled();
    rest(REPEAT_MS);
    move(a);
    expect(a.open).toHaveBeenCalledTimes(1);
  });

  it('does not highlight a target the drag only passes over', () => {
    const a = row('a');
    over(a);
    rest(SPRING_LOAD_GRACE_MS - 10);
    move(null);
    rest(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS);
    expect(a.element.painted).toBeNull();
    expect(a.open).not.toHaveBeenCalled();
  });

  it('opens with the latest callback', () => {
    const a = row('a');
    const later = vi.fn();
    over(a);
    hold({ ...a, open: later }, SPRING_LOAD_DELAY_MS);
    expect(a.open).not.toHaveBeenCalled();
    expect(later).toHaveBeenCalledTimes(1);
  });

  it('does nothing on the target that is already open', () => {
    const a = row('a', { active: true });
    over(a);
    hold(a, 2 * SPRING_LOAD_DELAY_MS);
    expect(a.element.painted).toBeNull();
    expect(a.open).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('moves the highlight when the same target is reported on another element', () => {
    const a = row('a');
    over(a);
    rest(SPRING_LOAD_GRACE_MS);
    expect(a.element.painted).toBe('on');

    // The row re-rendered: same project, a new element.
    const again = row('a');
    over(again);
    expect(a.element.painted).toBeNull();
    expect(again.element.painted).toBe('on');

    // The delay was not restarted, and the new element's callback opens.
    hold(again, SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS);
    expect(again.open).toHaveBeenCalledTimes(1);
    expect(a.open).not.toHaveBeenCalled();
    expect(again.element.painted).toBeNull();
  });

  it('opens nothing once its element has left the document', () => {
    const a = row('a');
    over(a);
    rest(SPRING_LOAD_DELAY_MS);
    a.element.isConnected = false;
    over(a);
    expect(a.open).not.toHaveBeenCalled();
    expect(a.element.painted).toBeNull();
  });
});

describe('leaving, dropping and cancelling', () => {
  it('cancels the delay and the highlight when the drag leaves the target', () => {
    const a = row('a');
    over(a);
    rest(SPRING_LOAD_GRACE_MS);
    expect(a.element.painted).toBe('on');
    move(null);
    expect(a.element.painted).toBeNull();
    rest(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS);
    expect(a.open).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('restarts the delay on another target the drag moves to', () => {
    const a = row('a');
    const b = row('b');
    over(a);
    rest(SPRING_LOAD_DELAY_MS - 100);
    move(b);
    expect(a.element.painted).toBeNull();
    expect(b.element.painted).toBeNull();

    hold(b, SPRING_LOAD_DELAY_MS - REPEAT_MS);
    expect(b.open).not.toHaveBeenCalled();
    hold(b, REPEAT_MS);
    expect(b.open).toHaveBeenCalledTimes(1);
    expect(a.open).not.toHaveBeenCalled();
  });

  it.each(['before', 'after'] as const)(
    'ends without opening when the drag ends %s the delay is over',
    (when) => {
      const a = row('a');
      over(a);
      rest(when === 'before' ? SPRING_LOAD_DELAY_MS - 100 : SPRING_LOAD_DELAY_MS);
      tracker.end();
      expect(a.element.painted).toBeNull();
      rest(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS);
      expect(a.open).not.toHaveBeenCalled();
      expect(vi.getTimerCount()).toBe(0);
    }
  );

  it('leaves no timer behind when the hovered target goes away', () => {
    const a = row('a');
    over(a);
    rest(SPRING_LOAD_GRACE_MS);
    expect(tracker.hovered?.key).toBe('a');
    tracker.cancel();
    expect(tracker.hovered).toBeNull();
    expect(a.element.painted).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('opens nothing and loses its highlight when the drag ended without saying so', () => {
    const a = row('a');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS - 100);
    // No event from here on: the drag was cancelled and nothing reported it.
    rest(100);
    expect(a.element.painted).toBe('on');
    rest(SPRING_LOAD_STALE_MS - 1);
    expect(a.element.painted).toBe('on');
    rest(1);
    expect(a.element.painted).toBeNull();
    expect(a.open).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('opens nothing for a drag cancelled just before the delay ends', () => {
    const a = row('a');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS - 10);
    rest(10 + SPRING_LOAD_STALE_MS);
    expect(a.open).not.toHaveBeenCalled();
    expect(a.element.painted).toBeNull();
  });

  it('opens late, on the next event, when the source repeats slowly', () => {
    const a = row('a');
    over(a);
    rest(SPRING_LOAD_DELAY_MS + SPRING_LOAD_STALE_MS - 1);
    expect(a.open).not.toHaveBeenCalled();
    expect(a.element.painted).toBe('on');
    over(a);
    expect(a.open).toHaveBeenCalledTimes(1);
  });

  it.each(['before', 'after'] as const)(
    'cancels on an event elsewhere %s the delay is over',
    (when) => {
      const a = row('a');
      over(a);
      rest(when === 'before' ? SPRING_LOAD_DELAY_MS - 100 : SPRING_LOAD_DELAY_MS);
      move(null);
      expect(a.element.painted).toBeNull();
      move(a);
      // Back on it: a full delay again, not the rest of the old one.
      expect(a.open).not.toHaveBeenCalled();
      hold(a, SPRING_LOAD_DELAY_MS - REPEAT_MS);
      expect(a.open).not.toHaveBeenCalled();
      hold(a, REPEAT_MS);
      expect(a.open).toHaveBeenCalledTimes(1);
    }
  );
});

describe('one drag opening several targets', () => {
  it('opens one target after another, each after its own full delay', () => {
    const a = row('a');
    const b = row('b');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(1);

    carry(b);
    hold(b, SPRING_LOAD_DELAY_MS - REPEAT_MS);
    expect(b.open).not.toHaveBeenCalled();
    hold(b, REPEAT_MS);
    expect(b.open).toHaveBeenCalledTimes(1);
    expect(a.open).toHaveBeenCalledTimes(1);
  });

  it('opens the next target the drag is carried to along the one that opened', () => {
    const a = row('a');
    const b = row('b');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);

    // Nothing slid anywhere: the drag is carried along the open row, then on.
    carry(a);
    move(b);
    hold(b, SPRING_LOAD_DELAY_MS);
    expect(b.open).toHaveBeenCalledTimes(1);
  });

  it('arms the next drag at the very point where the last one opened a target', () => {
    const a = row('a');
    const b = row('b');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);
    tracker.end();

    // A new drag, reported at the same point, over the row now there.
    over(b);
    hold(b, SPRING_LOAD_DELAY_MS);
    expect(b.open).toHaveBeenCalledTimes(1);
  });
});

describe('a target that slides under the drag when another opens', () => {
  /** `a` opens, and the layout shifts under the drag. */
  function open(a: Row) {
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(1);
  }
  function expectShut(target: Row) {
    expect(target.element.painted).toBeNull();
    expect(target.open).not.toHaveBeenCalled();
    expect(tracker.hovered).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
  }

  it('stays shut under a drag that has not moved', () => {
    const a = row('a');
    const b = row('b');
    open(a);

    hold(b, 2 * SPRING_LOAD_DELAY_MS);
    expectShut(b);
  });

  it('stays shut when the hand holding the drag drifts', () => {
    const a = row('a');
    const b = row('b');
    open(a);

    // The first report after the shift is already a pixel off, and more follow.
    for (let i = 0; i < SPRING_LOAD_SLOP_PX - 1; i++) {
      move(b);
      hold(b, SPRING_LOAD_DELAY_MS);
    }
    expectShut(b);
  });

  it('stays shut however far the drag then moves along it', () => {
    const a = row('a');
    const b = row('b');
    open(a);
    over(b);

    for (let i = 0; i < 5; i++) {
      carry(b);
      hold(b, SPRING_LOAD_DELAY_MS);
    }
    expectShut(b);
  });

  it('arms once the drag has been reported over none and comes back', () => {
    const a = row('a');
    const b = row('b');
    open(a);
    over(b);

    carry(null);
    move(b);
    hold(b, SPRING_LOAD_DELAY_MS - REPEAT_MS);
    expect(b.open).not.toHaveBeenCalled();
    hold(b, REPEAT_MS);
    expect(b.open).toHaveBeenCalledTimes(1);
  });

  it('arms once the drag has been reported over another target and comes back', () => {
    const a = row('a');
    const b = row('b');
    const c = row('c');
    open(a);
    over(b);

    // The drag is carried on to a row of its choosing, which opens as usual.
    carry(c);
    hold(c, SPRING_LOAD_DELAY_MS);
    expect(c.open).toHaveBeenCalledTimes(1);
    expect(b.open).not.toHaveBeenCalled();

    // That left a guard of its own where `c` opened, so carry the drag back.
    carry(b);
    hold(b, SPRING_LOAD_DELAY_MS);
    expect(b.open).toHaveBeenCalledTimes(1);
  });

  it('stays shut when the drag only leaves it without having moved', () => {
    const a = row('a');
    const b = row('b');
    open(a);
    over(b);

    // The layout is still settling: nothing is under the drag, then `b` again.
    over(null);
    hold(b, SPRING_LOAD_DELAY_MS);
    expectShut(b);
  });

  it('keeps every target shut that turns up under a drag that has not moved', () => {
    const a = row('a');
    const b = row('b');
    const c = row('c');
    open(a);

    // A drift across the edge between two rows, there and back.
    hold(b, REPEAT_MS);
    move(c);
    hold(c, SPRING_LOAD_DELAY_MS);
    move(b);
    hold(b, SPRING_LOAD_DELAY_MS);
    expectShut(b);
    expectShut(c);

    // The last one under the drag is the one that stays shut as it moves off.
    carry(b);
    hold(b, SPRING_LOAD_DELAY_MS);
    expectShut(b);
    move(c);
    hold(c, SPRING_LOAD_DELAY_MS);
    expect(c.open).toHaveBeenCalledTimes(1);
  });

  it('stays shut when the target that opened comes back under the resting drag', () => {
    const a = row('a');
    const b = row('b');
    open(a);

    hold(b, REPEAT_MS);
    hold(a, 2 * SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(1);
    expectShut(b);
  });

  it('arms for the next drag once this one has ended', () => {
    const a = row('a');
    const b = row('b');
    open(a);
    over(b);
    tracker.end();

    over(b);
    hold(b, SPRING_LOAD_DELAY_MS);
    expect(b.open).toHaveBeenCalledTimes(1);
  });
});

describe('a hover left behind by a drag that ended without saying so', () => {
  it('arms for a new drag when it was the already-open target', () => {
    const a = row('a', { active: true });
    over(a);
    rest(SPRING_LOAD_STALE_MS + 1);

    // Another target is open by now, and a new drag comes to this row.
    const reopened = { ...a, active: false };
    over(reopened);
    hold(reopened, SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(1);
  });

  it('arms for a new drag when it had opened', () => {
    const a = row('a');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(1);
    rest(SPRING_LOAD_STALE_MS + 1);

    // The new drag arrives somewhere else on the row.
    carry(a);
    hold(a, SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(2);
  });

  it('arms for a new drag when it had slid under the last one', () => {
    const a = row('a');
    const b = row('b');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);
    hold(b, REPEAT_MS);
    rest(SPRING_LOAD_STALE_MS + 1);

    // The new drag arrives somewhere else on the row that slid there.
    carry(b);
    hold(b, SPRING_LOAD_DELAY_MS);
    expect(b.open).toHaveBeenCalledTimes(1);
  });

  it('stays shut under a drag still resting on what slid under it, however slowly it repeats', () => {
    const a = row('a');
    const b = row('b');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);

    // A pixel of drift now and then, and the same point in between.
    for (let i = 0; i < SPRING_LOAD_SLOP_PX - 1; i++) {
      rest(SPRING_LOAD_STALE_MS + 500);
      move(b);
      rest(SPRING_LOAD_STALE_MS + 500);
      over(b);
    }
    expect(b.open).not.toHaveBeenCalled();
    expect(b.element.painted).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('stays shut under a drag still resting on an opened target, however slowly it repeats', () => {
    const a = row('a');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(1);

    for (let i = 0; i < 5; i++) {
      rest(SPRING_LOAD_STALE_MS + 500);
      over(a);
    }
    expect(a.open).toHaveBeenCalledTimes(1);
    expect(a.element.painted).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('stays shut under a drag that moves along an opened target', () => {
    const a = row('a');
    over(a);
    hold(a, SPRING_LOAD_DELAY_MS);
    expect(a.open).toHaveBeenCalledTimes(1);

    for (let t = 0; t < 3 * SPRING_LOAD_DELAY_MS; t += REPEAT_MS) {
      rest(REPEAT_MS);
      move(a);
    }
    expect(a.open).toHaveBeenCalledTimes(1);
    expect(a.element.painted).toBeNull();
  });
});
