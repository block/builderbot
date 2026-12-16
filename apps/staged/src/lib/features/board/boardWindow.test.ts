import { describe, expect, it } from 'vitest';
import {
  CARD_GAP,
  CARD_HEIGHT_ESTIMATE,
  WINDOW_OVERSCAN,
  WINDOW_STEP,
  isCardGap,
  spanInWindow,
  windowRows,
  type CardGap,
  type CardSpan,
  type WindowRow,
} from './boardWindow';

interface Card {
  id: string;
}

function cards(count: number): Card[] {
  return Array.from({ length: count }, (_, i) => ({ id: `p${i}` }));
}

/** Every card 60px tall: with the gap, one every 66px. */
const PITCH = 60 + CARD_GAP;
const sixty = () => 60;

/** The rows as text: a card's id, or `(n cards, h px)` for a gap. */
function show(rows: WindowRow<Card>[]): string[] {
  return rows.map((row) => (isCardGap(row) ? `(${row.count}, ${row.height}px)` : row.id));
}

function mountedIds(rows: WindowRow<Card>[]): string[] {
  return rows.filter((row): row is Card => !isCardGap(row)).map((row) => row.id);
}

/** Where each mounted card's top lies, from the rows alone: what the column lays out. */
function topsOf(rows: WindowRow<Card>[], heightOf: (id: string) => number): Map<string, number> {
  const tops = new Map<string, number>();
  let top = 0;
  for (const row of rows) {
    if (isCardGap(row)) {
      top += row.height + CARD_GAP;
    } else {
      tops.set(row.id, top);
      top += heightOf(row.id) + CARD_GAP;
    }
  }
  return tops;
}

describe('windowRows', () => {
  it('mounts the cards the span touches, and the first and last wherever they are', () => {
    const span: CardSpan = { top: 10 * PITCH, bottom: 13 * PITCH - CARD_GAP - 1 };
    expect(show(windowRows(cards(30), sixty, span, []))).toEqual([
      'p0',
      // p1–p9: nine cards and the eight spaces between them.
      `(9, ${9 * 60 + 8 * CARD_GAP}px)`,
      'p10',
      'p11',
      'p12',
      `(16, ${16 * 60 + 15 * CARD_GAP}px)`,
      'p29',
    ]);
  });

  it('counts a card the span only touches at an edge', () => {
    // p3 runs 198–258: a span ending at its top, or starting at its bottom, has it.
    expect(mountedIds(windowRows(cards(10), sixty, { top: 0, bottom: 3 * PITCH }, []))).toEqual([
      'p0',
      'p1',
      'p2',
      'p3',
      'p9',
    ]);
    expect(
      mountedIds(windowRows(cards(10), sixty, { top: 3 * PITCH + 60, bottom: 3 * PITCH + 61 }, []))
    ).toEqual(['p0', 'p3', 'p9']);
  });

  it('leaves every card where it would be with all of them mounted', () => {
    const heights = new Map(cards(40).map((card, i) => [card.id, 50 + (i % 4) * 11]));
    const heightOf = (id: string) => heights.get(id)!;
    const all = topsOf(windowRows(cards(40), heightOf, { top: -1e6, bottom: 1e6 }, []), heightOf);
    expect(all.size).toBe(40);
    for (const span of [
      { top: 0, bottom: 300 },
      { top: 700, bottom: 1100 },
      { top: 2500, bottom: 9000 },
    ]) {
      const rows = windowRows(cards(40), heightOf, span, ['p17']);
      for (const [id, top] of topsOf(rows, heightOf)) expect(top, id).toBe(all.get(id));
    }
  });

  it('mounts only the ends of a column out of sight sideways', () => {
    expect(show(windowRows(cards(12), sixty, null, []))).toEqual([
      'p0',
      `(10, ${10 * 60 + 9 * CARD_GAP}px)`,
      'p11',
    ]);
  });

  it('keeps a card wherever it is, with the card either side of it', () => {
    const rows = windowRows(cards(40), sixty, { top: 0, bottom: 100 }, ['p20', null]);
    expect(mountedIds(rows)).toEqual(['p0', 'p1', 'p19', 'p20', 'p21', 'p39']);
    // The gaps are keyed top to bottom, so a row keeps its element as the window moves.
    expect(rows.filter(isCardGap).map((row: CardGap) => row.gap)).toEqual(['gap:0', 'gap:1']);
  });

  it('keeps a card at either end without reaching past it', () => {
    expect(mountedIds(windowRows(cards(6), sixty, null, ['p0']))).toEqual(['p0', 'p1', 'p5']);
    expect(mountedIds(windowRows(cards(6), sixty, null, ['p5']))).toEqual(['p0', 'p4', 'p5']);
  });

  it('ignores a kept card that is not in the column', () => {
    expect(mountedIds(windowRows(cards(6), sixty, null, ['elsewhere']))).toEqual(['p0', 'p5']);
  });

  it('mounts everything in a column short enough to fit', () => {
    const rows = windowRows(cards(5), sixty, { top: -480, bottom: 1400 }, []);
    expect(show(rows)).toEqual(['p0', 'p1', 'p2', 'p3', 'p4']);
  });

  it('handles a column of one card, and of none', () => {
    expect(show(windowRows(cards(1), sixty, null, []))).toEqual(['p0']);
    expect(windowRows(cards(0), sixty, { top: 0, bottom: 500 }, ['p0'])).toEqual([]);
  });

  it('hands the cards back as they came: a row is the card itself', () => {
    const column = cards(3);
    const rows = windowRows(column, sixty, { top: 0, bottom: 500 }, []);
    expect(rows[1]).toBe(column[1]);
  });

  it('uses each card’s own height for where the span falls', () => {
    // A tall first card pushes the rest down: 400px, then 60px cards.
    const heightOf = (id: string) => (id === 'p0' ? 400 : 60);
    // 400 + 6 = 406 is where p1 starts; a span over 500–560 touches p2 (472–532) and p3 (538–598).
    expect(mountedIds(windowRows(cards(8), heightOf, { top: 500, bottom: 560 }, []))).toEqual([
      'p0',
      'p2',
      'p3',
      'p7',
    ]);
  });
});

describe('spanInWindow', () => {
  it('covers the window and the overscan either side, in px down the column', () => {
    // The cards start 150px down a 900px window.
    const span = spanInWindow(150, 900);
    expect(span.top).toBeLessThanOrEqual(-150 - WINDOW_OVERSCAN);
    expect(span.bottom).toBeGreaterThanOrEqual(900 - 150 + WINDOW_OVERSCAN);
    expect(span.top).toBeGreaterThan(-150 - WINDOW_OVERSCAN - WINDOW_STEP);
    expect(span.bottom).toBeLessThan(900 - 150 + WINDOW_OVERSCAN + WINDOW_STEP);
  });

  it('follows the column as the page scrolls it up', () => {
    // Scrolled 2000px: the cards' top is 1850px above the window's.
    const span = spanInWindow(-1850, 900);
    expect(span.top).toBeLessThanOrEqual(1850 - WINDOW_OVERSCAN);
    expect(span.bottom).toBeGreaterThanOrEqual(2750 + WINDOW_OVERSCAN);
  });

  it('does not move for a scroll shorter than its step', () => {
    const at = spanInWindow(-960, 900);
    expect(spanInWindow(-960 - (WINDOW_STEP - 1), 900)).not.toEqual(at);
    // Rounded out, so a few px either way land on the same span.
    expect(spanInWindow(-961, 900)).toEqual(spanInWindow(-970, 900));
  });

  it('agrees with the estimate on how many cards a window holds', () => {
    const span = spanInWindow(0, 900);
    const rows = windowRows(cards(200), () => CARD_HEIGHT_ESTIMATE, span, []);
    const mounted = mountedIds(rows).length;
    // The window and one overscan below it, and the last card.
    expect(mounted).toBeGreaterThan(900 / (CARD_HEIGHT_ESTIMATE + CARD_GAP));
    expect(mounted).toBeLessThan((900 + WINDOW_OVERSCAN + WINDOW_STEP) / CARD_HEIGHT_ESTIMATE + 3);
  });
});
