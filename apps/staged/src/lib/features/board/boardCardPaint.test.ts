/**
 * A board card has to paint with its column, not as a layer of its own.
 *
 * WebKit paints a strip of the page past each edge of the view ahead of time,
 * and a scroll brings that strip in before the page has drawn its next frame.
 * Cards that were paint layers were left out of the strip: the column's
 * background was there and they were not. Seen in the app's WKWebView on a
 * 410-card column, by holding the page's main thread and scrolling, so that
 * only what was already painted could show:
 *
 * - `position: relative` on the card, or `content-visibility: auto`, each on
 *   its own: none of the cards past the view were in the strip. With both, as
 *   the card had them, a fling at 8,000 px/s showed bare column where the next
 *   cards belonged in 33 to 39 frames, up to 226 px of it; with neither, in
 *   none.
 * - `opacity` under 1: the last card of the strip was missing.
 * - `overflow: hidden`: every card was there, so it is not in the list.
 *
 * The rest of the list was not tried one property at a time. They are there
 * because they make the same kind of box as the ones that were (a stacking
 * context or a layer), and a card has no need of any of them.
 *
 * Nothing in jsdom can see painting, so this reads the stylesheets: the rules
 * for the card and for the boxes between it and its column declare none of
 * them. A state of the card may (`.dragging` dims it): that is one card, for
 * as long as it is in hand.
 */
import { describe, expect, it } from 'vitest';
import cardSource from './BoardCard.svelte?raw';
import columnSource from './BoardColumn.svelte?raw';

/** Properties that make a box paint apart from its column. */
const LAYER_PROPERTIES = [
  'position',
  'z-index',
  'contain',
  'content-visibility',
  'container-type',
  'transform',
  'translate',
  'rotate',
  'scale',
  'perspective',
  'will-change',
  'isolation',
  'opacity',
  'filter',
  'backdrop-filter',
  '-webkit-backdrop-filter',
  'mix-blend-mode',
  'mask',
  'mask-image',
  '-webkit-mask',
  '-webkit-mask-image',
  'clip-path',
];

/** The declarations of every rule in a component's stylesheet whose selector is exactly `selector`. */
function declarations(source: string, selector: string): string[] {
  const style = source.slice(
    source.indexOf('<style>') + '<style>'.length,
    source.indexOf('</style>')
  );
  const withoutComments = style.replace(/\/\*[\s\S]*?\*\//g, '');
  const found: string[] = [];
  for (const rule of withoutComments.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    const selectors = rule[1].split(',').map((part) => part.trim());
    if (!selectors.includes(selector)) continue;
    for (const declaration of rule[2].split(';')) {
      const property = declaration.split(':')[0].trim();
      if (property) found.push(property);
    }
  }
  return found;
}

describe('a board card paints with its column', () => {
  it.each([
    ['BoardCard', cardSource, '.board-card'],
    ['BoardCard', cardSource, '.board-card-wrapper'],
    ['BoardColumn', columnSource, '.board-column-cards'],
  ])('%s: %s takes no layer of its own', (_file, source, selector) => {
    const declared = declarations(source, selector);
    // The rule is there to be read: a renamed class must not pass by matching nothing.
    expect(declared.length).toBeGreaterThan(0);
    expect(declared.filter((property) => LAYER_PROPERTIES.includes(property))).toEqual([]);
  });

  it('gives the status indicator its positioned box inside the card', () => {
    expect(declarations(cardSource, '.board-card-corner')).toContain('position');
    expect(cardSource).toMatch(
      /<div class="board-card-corner">\s*<ProjectCardStatusIndicator[^>]*\/>\s*<\/div>/
    );
  });
});
