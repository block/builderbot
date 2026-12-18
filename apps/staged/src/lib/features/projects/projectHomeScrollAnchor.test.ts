import { describe, expect, it } from 'vitest';
import homeSource from './ProjectHome.svelte?raw';

// The project page scrolls its branch cards in `.main-panel`. A card more
// than a viewport and a half away holds a placeholder as tall as its
// timeline, and swaps the real timeline in as it comes near. The timeline is
// a size query container, which WebKit lays out in two passes, with no height
// in the first. Its scroll anchoring answers that by adding the timeline's
// height, less 48px, to the scroll position, though the card ends up the
// height it was. That puts the card out of range, so it goes back to a
// placeholder, and the next scroll up does it again: the page could not be
// scrolled up past a card above the view. The fix is one CSS declaration,
// which jsdom, having no layout, cannot show the effect of. So the source is
// checked for it.

describe('the project page scroller', () => {
  /** The declarations of a rule in the page's style block. */
  function rule(selector: string): string {
    const style = homeSource.slice(homeSource.indexOf('<style>'));
    const start = style.indexOf(`\n  ${selector} {`);
    expect(start, `no rule for ${selector}`).toBeGreaterThan(-1);
    return style.slice(start, style.indexOf('\n  }', start));
  }

  it('has a `main-panel` div in its markup, the class the rule styles', () => {
    expect(homeSource).toMatch(/<div\s[^>]*class="main-panel"/);
  });

  it('opts out of scroll anchoring, so a timeline mounting above the view leaves it scrolled where it was', () => {
    const panel = rule('.main-panel');

    expect(panel).toMatch(/^\s*overflow: auto;$/m);
    expect(panel).toMatch(/^\s*overflow-anchor: none;$/m);
  });
});
