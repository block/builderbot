/**
 * Which of a column's cards are worth mounting, and how much room the rest
 * take. A board mounts a card only where it could be seen: near the part of
 * its column that is in the window, in a column that is in or beside the
 * row's visible stretch. The cards between stand as gaps of their height, so
 * every card sits where it would with all of them mounted and the page is as
 * long as it would be. Opening a board, and leaving it, then costs what is on
 * screen and not what is on the board.
 *
 * Kept free of the DOM and of state so the rules are unit-testable;
 * boardWindow.svelte.ts reads the layout and remembers the heights.
 *
 * A column also mounts, wherever they are:
 *
 * - its first and last card, so Tab into a column, and Shift+Tab back into
 *   it, land where they would with every card mounted;
 * - the cards it is asked to keep (the one with focus, the one last pressed
 *   or about to be focused, the one in hand) and the card either side of
 *   each, so the next Tab stop exists before the key is pressed, and a card
 *   the board is about to focus or hand focus back to is there to take it.
 */

/** The space between two cards in a column, in px: `.board-column-cards`' gap. */
export const CARD_GAP = 6;

/**
 * What a card that has never been laid out is taken to be, in px, inside its
 * padding: BoardCard's `contain-intrinsic-size`, the height of a card with
 * one line of labels.
 */
export const CARD_INNER_HEIGHT_ESTIMATE = 46;

/** The same card's whole height: BoardCard's padding is 10px top and bottom. */
export const CARD_HEIGHT_ESTIMATE = CARD_INNER_HEIGHT_ESTIMATE + 20;

/**
 * How far past the window's top and bottom cards are mounted, in px: about
 * seven cards. A fast scroll moves a few hundred px between two frames, and
 * the cards it brings in are then already there.
 */
export const WINDOW_OVERSCAN = 480;

/**
 * How far past the row's sides a column still mounts its cards, in px: one
 * column and its gap, so the next column a sideways scroll or a dragged card
 * brings in is filled before it shows.
 */
export const WINDOW_SIDE_OVERSCAN = 300;

/** The step a column's span is rounded out to, in px, so a small scroll changes nothing. */
export const WINDOW_STEP = 48;

/** A stretch of a column, in px down from the top of its cards. */
export interface CardSpan {
  top: number;
  bottom: number;
}

/** The room a run of unmounted cards takes. */
export interface CardGap {
  /** Which of the column's gaps this is, top to bottom: its key among the rows. */
  gap: string;
  /** How many cards it stands for. */
  count: number;
  /** Their height, with the spaces between them, in px. */
  height: number;
}

/** A row of a column: a card to mount, or the room of the ones left out. */
export type WindowRow<T> = T | CardGap;

export function isCardGap<T extends object>(row: WindowRow<T>): row is CardGap {
  return 'gap' in row;
}

/**
 * The stretch of a column's cards to mount when the top of its cards is at
 * `cardsTop` in a window `windowHeight` tall (both in client px): the window
 * and the overscan either side of it, rounded out to WINDOW_STEP.
 */
export function spanInWindow(cardsTop: number, windowHeight: number): CardSpan {
  return {
    top: Math.floor((-cardsTop - WINDOW_OVERSCAN) / WINDOW_STEP) * WINDOW_STEP,
    bottom: Math.ceil((windowHeight - cardsTop + WINDOW_OVERSCAN) / WINDOW_STEP) * WINDOW_STEP,
  };
}

/**
 * A column's rows: the cards to mount, in order, with a gap for each run
 * left out.
 *
 * `cards` are the column's cards in order, `heightOf` each one's height
 * (remembered, or the estimate), `span` the stretch to mount (null for a
 * column out of sight sideways) and `keep` the cards to mount wherever they
 * are, with the card either side of each.
 */
export function windowRows<T extends { id: string }>(
  cards: readonly T[],
  heightOf: (id: string) => number,
  span: CardSpan | null,
  keep: Iterable<string | null>
): WindowRow<T>[] {
  const count = cards.length;
  if (count === 0) return [];
  const kept = new Set<string>();
  for (const id of keep) if (id !== null) kept.add(id);

  const mounted = new Array<boolean>(count).fill(false);
  mounted[0] = true;
  mounted[count - 1] = true;
  let top = 0;
  for (let i = 0; i < count; i++) {
    const card = cards[i];
    const bottom = top + heightOf(card.id);
    if (span && bottom >= span.top && top <= span.bottom) mounted[i] = true;
    if (kept.size > 0 && kept.has(card.id)) {
      mounted[i] = true;
      if (i > 0) mounted[i - 1] = true;
      if (i + 1 < count) mounted[i + 1] = true;
    }
    top = bottom + CARD_GAP;
  }

  const rows: WindowRow<T>[] = [];
  let gaps = 0;
  let run = 0;
  let runHeight = 0;
  for (let i = 0; i < count; i++) {
    const card = cards[i];
    if (!mounted[i]) {
      // The flex gap either side of the row spaces the run from its
      // neighbours; the spaces inside it are part of its height.
      runHeight += heightOf(card.id) + (run > 0 ? CARD_GAP : 0);
      run++;
      continue;
    }
    if (run > 0) {
      rows.push({ gap: `gap:${gaps++}`, count: run, height: runHeight });
      run = 0;
      runHeight = 0;
    }
    rows.push(card);
  }
  return rows;
}
