/**
 * A board's window onto its cards: which stretch of each column is near the
 * part of the page in view, how tall each card was when it was last laid
 * out, and which cards are kept mounted wherever they are. BoardColumn turns
 * these into the cards it mounts (boardWindow.ts says how); ProjectsBoard
 * owns one per board.
 *
 * The page scrolls the board down and the row of columns scrolls sideways,
 * so one reading covers both: each column's cards against the window, in
 * client coordinates. It is read again on any scroll that moves the board,
 * when the window or the board resizes, and when ProjectsBoard says the
 * columns changed (`measure`), and never while nothing moved.
 *
 * Heights are remembered per board (its group, and the phone pager apart,
 * where a column is as wide as the page) for as long as the window lives,
 * not per mount: a pinned board is rebuilt each time it is opened, and the
 * cards a return puts back are then the height they were. A card that has
 * never been laid out counts as the estimate, which is also what its
 * `content-visibility` holds it to until it is.
 */

import {
  CARD_HEIGHT_ESTIMATE,
  WINDOW_SIDE_OVERSCAN,
  spanInWindow,
  type CardSpan,
} from './boardWindow';

/** A card's height as last laid out, in px. */
interface CardSize {
  /** The whole card: what it takes of its column. */
  outer: number;
  /** Inside its padding: what `contain-intrinsic-size` is given. */
  inner: number;
}

const sizesByBoard = new Map<string, Map<string, CardSize>>();

function sizesFor(board: string): Map<string, CardSize> {
  let sizes = sizesByBoard.get(board);
  if (!sizes) {
    sizes = new Map();
    sizesByBoard.set(board, sizes);
  }
  return sizes;
}

/** Forget every remembered height. For tests. */
export function resetBoardCardSizes(): void {
  sizesByBoard.clear();
}

export interface BoardWindow {
  /**
   * The stretch of a column's cards to mount, or null for a column out of
   * sight sideways or not yet read. The same object until it changes.
   */
  spanOf(columnKey: string): CardSpan | null;
  /** The cards to keep mounted wherever they are: the focused one and the held one. */
  readonly kept: readonly (string | null)[];
  /**
   * Keep a card mounted from now on, until another is held: one that was
   * pressed, or that the board is about to focus or scroll to.
   */
  hold(projectId: string): void;
  /** A card took focus. */
  focused(projectId: string): void;
  /** A card's height as last laid out, or the estimate. */
  heightOf(projectId: string): number;
  /** The same inside its padding, or null for a card never laid out. */
  innerHeightOf(projectId: string): number | null;
  /** An action for a card's button: remember its height while it is mounted. */
  sized(node: HTMLElement, projectId: string): { destroy(): void };
  /** Read the columns' layout again. */
  measure(): void;
}

export interface BoardWindowOptions {
  /** The row of columns: what scrolls sideways. */
  scroller: () => HTMLElement | null;
  /** Which board's heights these are: its group, and whether it is paged. */
  board: () => string;
  /** On the phone pager, where the next page is a whole column away. */
  paged: () => boolean;
}

/** Call from component setup: it listens for as long as the component lives. */
export function createBoardWindow(options: BoardWindowOptions): BoardWindow {
  let spans = $state.raw<ReadonlyMap<string, CardSpan | null>>(new Map());
  let focusedId = $state<string | null>(null);
  let heldId = $state<string | null>(null);
  let kept = $derived([focusedId, heldId]);
  let sizes = $derived(sizesFor(options.board()));

  function measure() {
    const scroller = options.scroller();
    if (!scroller) {
      if (spans.size > 0) spans = new Map();
      return;
    }
    const row = scroller.getBoundingClientRect();
    const beside = options.paged()
      ? Math.max(row.width, WINDOW_SIDE_OVERSCAN)
      : WINDOW_SIDE_OVERSCAN;
    const left = Math.max(row.left, 0) - beside;
    const right = Math.min(row.right, window.innerWidth) + beside;
    const next = new Map<string, CardSpan | null>();
    let changed = false;
    for (const cards of scroller.querySelectorAll<HTMLElement>('[data-board-column-cards]')) {
      const key = cards.dataset.boardColumnCards ?? '';
      const box = cards.getBoundingClientRect();
      const span =
        box.right >= left && box.left <= right ? spanInWindow(box.top, window.innerHeight) : null;
      const before = spans.get(key);
      const same =
        before !== undefined &&
        (before === null || span === null
          ? before === span
          : before.top === span.top && before.bottom === span.bottom);
      next.set(key, same ? before : span);
      if (!same) changed = true;
    }
    if (changed || next.size !== spans.size) spans = next;
  }

  // Any scroll that moves the board: the page's, down, or the row's,
  // sideways. Capturing, as scroll doesn't bubble; a scroller that holds
  // neither (the sidebar, a menu) is left alone.
  function onScroll(event: Event) {
    const scroller = options.scroller();
    const target = event.target;
    if (!scroller) return;
    if (target === document || (target instanceof Node && target.contains(scroller))) measure();
  }

  $effect(() => {
    window.addEventListener('scroll', onScroll, { capture: true, passive: true });
    window.addEventListener('resize', measure);
    return () => {
      window.removeEventListener('scroll', onScroll, { capture: true });
      window.removeEventListener('resize', measure);
    };
  });

  // The row's own box: a sidebar dragged wider, the page's content above the
  // board growing or wrapping.
  $effect(() => {
    const scroller = options.scroller();
    if (!scroller || typeof ResizeObserver === 'undefined') return;
    const resizes = new ResizeObserver(measure);
    resizes.observe(scroller);
    return () => resizes.disconnect();
  });

  // One observer for every mounted card. A card whose contents are skipped
  // (content-visibility) reports the height it is held to, which is the
  // remembered one or the estimate, so what is kept never gets worse.
  const cardIds = new WeakMap<Element, string>();
  const cardSizes =
    typeof ResizeObserver === 'undefined'
      ? null
      : new ResizeObserver((entries) => {
          for (const entry of entries) {
            const projectId = cardIds.get(entry.target);
            const outer = entry.borderBoxSize?.[0]?.blockSize ?? 0;
            const inner = entry.contentBoxSize?.[0]?.blockSize ?? 0;
            // Nothing for a card that isn't laid out (a parked or hidden board).
            if (projectId === undefined || outer <= 0 || inner <= 0) continue;
            sizes.set(projectId, { outer, inner });
          }
        });
  $effect(() => () => cardSizes?.disconnect());

  return {
    spanOf: (columnKey) => spans.get(columnKey) ?? null,
    get kept() {
      return kept;
    },
    hold(projectId) {
      heldId = projectId;
    },
    focused(projectId) {
      focusedId = projectId;
    },
    heightOf: (projectId) => sizes.get(projectId)?.outer ?? CARD_HEIGHT_ESTIMATE,
    innerHeightOf: (projectId) => sizes.get(projectId)?.inner ?? null,
    sized(node, projectId) {
      cardIds.set(node, projectId);
      cardSizes?.observe(node);
      return {
        destroy() {
          cardSizes?.unobserve(node);
        },
      };
    },
    measure,
  };
}
