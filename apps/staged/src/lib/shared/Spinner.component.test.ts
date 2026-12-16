import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import Spinner from './Spinner.svelte';
import spinnerSource from './Spinner.svelte?raw';
import SpinnerInLayer from './testStubs/SpinnerInLayer.svelte';
import {
  FakeIntersectionObserver,
  setDocumentVisibility,
} from './testStubs/fakeIntersectionObserver';

// The real Spinner over the real on-screen registry and workspace layer
// context. jsdom lays nothing out and applies no component stylesheet, so the
// viewport is a hand-driven observer and the rotor's `spinning` class stands
// for the running animation; the stylesheet itself is checked as source at
// the end. That the rotation centre holds still in WebKit is a browser check
// (see the commit that introduced the rotor), not something jsdom can show.

type Mounted = ReturnType<typeof mount>;
let mounted: Mounted[] = [];
let target: HTMLElement;

function render(props: { size?: number; icon?: 'loader' | 'refresh'; class?: string } = {}) {
  const component = mount(Spinner, { target, props });
  mounted.push(component);
  flushSync();
  return component;
}

function renderInLayer(props: { count?: number; size?: number } = {}) {
  const component = mount(SpinnerInLayer, { target, props });
  mounted.push(component);
  flushSync();
  return component as Mounted & {
    setLayer(next: { active?: boolean; parked?: boolean }): void;
    setShown(next: boolean): void;
    setSize(next: number): void;
  };
}

const outers = () => [...target.querySelectorAll<HTMLElement>('.spinner')];
const rotors = () => [...target.querySelectorAll<HTMLElement>('.spinner-rotor')];
const outer = () => outers()[0];
const rotor = () => rotors()[0];
const spinning = () => rotors().map((el) => el.classList.contains('spinning'));

/** What the viewport observer says about every mounted spinner. */
function intersect(intersecting: boolean, ...elements: Element[]): void {
  if (elements.length > 0) FakeIntersectionObserver.report(intersecting, ...elements);
  else FakeIntersectionObserver.reportAll(intersecting);
  flushSync();
}

function showDocument(state: DocumentVisibilityState): void {
  setDocumentVisibility(state);
  flushSync();
}

beforeEach(() => {
  FakeIntersectionObserver.install();
  target = document.createElement('div');
  document.body.append(target);
});

afterEach(() => {
  for (const component of mounted) unmount(component);
  mounted = [];
  flushSync();
  document.body.innerHTML = '';
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('Spinner markup', () => {
  it('draws the loader arc in a 24-unit view box, in the current colour', () => {
    render();

    const svg = target.querySelector('svg')!;
    expect(svg.getAttribute('viewBox')).toBe('0 0 24 24');
    expect(svg.getAttribute('fill')).toBe('none');
    expect(svg.getAttribute('stroke')).toBe('currentColor');
    expect(svg.getAttribute('stroke-width')).toBe('2');
    expect(svg.getAttribute('stroke-linecap')).toBe('round');
    expect(svg.getAttribute('stroke-linejoin')).toBe('round');
    expect([...svg.querySelectorAll('path')].map((path) => path.getAttribute('d'))).toEqual([
      'M21 12a9 9 0 1 1-6.219-8.56',
    ]);
  });

  it('keeps the refresh icon its two paths', () => {
    render({ icon: 'refresh' });

    const paths = [...target.querySelectorAll('svg path')].map((path) => path.getAttribute('d'));
    expect(paths).toEqual(['M21 12a9 9 0 1 1-9 9 9 9 0 0 1 9-9Z', 'M21 12v0']);
  });

  it('defaults to 16px', () => {
    render();

    expect(rotor().style.width).toBe('16px');
    expect(target.querySelector('svg')!.getAttribute('width')).toBe('16');
  });

  it.each([10, 11, 12, 13, 14, 16, 20, 24])('turns a %ipx square holding a %ipx icon', (size) => {
    render({ size });

    // The rotor is the pivot: exactly square, sized inline so no stylesheet
    // or flex parent has a say, with the icon filling it.
    expect(rotor().style.width).toBe(`${size}px`);
    expect(rotor().style.height).toBe(`${size}px`);
    const svg = rotor().querySelector('svg')!;
    expect(svg.getAttribute('width')).toBe(String(size));
    expect(svg.getAttribute('height')).toBe(String(size));
    expect(rotor().children).toHaveLength(1);
    expect(outer().children).toHaveLength(1);
  });

  it('hides itself from assistive technology and carries the caller classes on the outer box', () => {
    render({ class: 'danger row-spinner' });

    expect(outer().getAttribute('aria-hidden')).toBe('true');
    expect(outer().classList.contains('spinner')).toBe(true);
    expect(outer().classList.contains('danger')).toBe(true);
    expect(outer().classList.contains('row-spinner')).toBe(true);
    // The outer box is what callers style and what stays still.
    expect(rotor().classList.contains('danger')).toBe(false);
    expect(target.querySelector('svg')!.classList.contains('spinner-svg')).toBe(true);
  });

  it('has no SMIL animation left', () => {
    render();
    render({ icon: 'refresh' });

    expect(target.querySelectorAll('animateTransform, animate, animateMotion, set')).toHaveLength(
      0
    );
    expect(target.querySelectorAll('svg g')).toHaveLength(0);
  });

  it('follows a size change in place', () => {
    const layer = renderInLayer({ size: 12 });
    const before = rotor();
    expect(rotor().style.width).toBe('12px');

    layer.setSize(20);
    flushSync();

    expect(rotor()).toBe(before);
    expect(rotor().style.width).toBe('20px');
    expect(rotor().style.height).toBe('20px');
    expect(target.querySelector('svg')!.getAttribute('width')).toBe('20');
  });
});

describe('Spinner visibility', () => {
  it('is paused until the viewport observer first reports', () => {
    render();

    expect(spinning()).toEqual([false]);

    intersect(true);
    expect(spinning()).toEqual([true]);
  });

  it('observes the still outer box, not the turning rotor', () => {
    render();

    const [observer] = FakeIntersectionObserver.live;
    expect([...observer.observed]).toEqual([outer()]);
  });

  it('never starts when it mounts off screen', () => {
    render();

    intersect(false);

    expect(spinning()).toEqual([false]);
  });

  it('pauses off screen and picks up on the same node', () => {
    render();
    intersect(true);
    const nodes = { outer: outer(), rotor: rotor(), svg: target.querySelector('svg') };

    intersect(false);
    expect(spinning()).toEqual([false]);

    intersect(true);
    expect(spinning()).toEqual([true]);
    // Paused and resumed, never remounted: a new node would restart the turn.
    expect(outer()).toBe(nodes.outer);
    expect(rotor()).toBe(nodes.rotor);
    expect(target.querySelector('svg')).toBe(nodes.svg);
  });

  it('pauses while the document is hidden', () => {
    render();
    intersect(true);
    const before = rotor();

    showDocument('hidden');
    expect(spinning()).toEqual([false]);

    showDocument('visible');
    expect(spinning()).toEqual([true]);
    expect(rotor()).toBe(before);
  });

  it('stays paused when it mounts under a hidden document', () => {
    setDocumentVisibility('hidden');
    render();
    intersect(true);

    expect(spinning()).toEqual([false]);

    showDocument('visible');
    expect(spinning()).toEqual([true]);
  });

  it('gates each spinner on its own box', () => {
    render();
    render();
    render();
    const [first, second, third] = outers();

    intersect(true, first, third);
    expect(spinning()).toEqual([true, false, true]);

    intersect(false, first);
    intersect(true, second);
    expect(spinning()).toEqual([false, true, true]);
  });

  it('shares one observer between every spinner and releases it with the last', () => {
    const add = vi.spyOn(document, 'addEventListener');
    const remove = vi.spyOn(document, 'removeEventListener');
    const visibilityCalls = (spy: typeof add | typeof remove) =>
      spy.mock.calls.filter(([type]) => type === 'visibilitychange').length;
    const first = render();
    const second = render();
    render();

    expect(FakeIntersectionObserver.instances).toHaveLength(1);
    const [observer] = FakeIntersectionObserver.instances;
    expect(observer.observed.size).toBe(3);
    expect(visibilityCalls(add)).toBe(1);

    const gone = outer();
    unmount(first);
    mounted = mounted.filter((component) => component !== first);
    flushSync();
    expect(observer.observed.has(gone)).toBe(false);
    expect(observer.observed.size).toBe(2);
    expect(observer.disconnected).toBe(false);
    expect(visibilityCalls(remove)).toBe(0);

    unmount(second);
    unmount(mounted[1]);
    mounted = [];
    flushSync();
    expect(observer.disconnected).toBe(true);
    expect(visibilityCalls(remove)).toBe(1);
  });

  it('ignores the document and the observer once unmounted', () => {
    const component = render();
    intersect(true);
    const [observer] = FakeIntersectionObserver.instances;
    const node = outer();

    unmount(component);
    mounted = [];
    flushSync();

    // A queued entry and a visibility flip arriving after the unmount.
    expect(() => {
      observer.callback(
        [{ target: node, isIntersecting: false }] as unknown as IntersectionObserverEntry[],
        observer as unknown as IntersectionObserver
      );
      showDocument('hidden');
    }).not.toThrow();
  });

  describe('without IntersectionObserver', () => {
    beforeEach(() => {
      vi.stubGlobal('IntersectionObserver', undefined);
    });

    it('spins as soon as it mounts', () => {
      render();

      expect(spinning()).toEqual([true]);
    });

    it('still pauses for a hidden document and a covered layer', () => {
      const layer = renderInLayer();
      expect(spinning()).toEqual([true]);

      showDocument('hidden');
      expect(spinning()).toEqual([false]);
      showDocument('visible');
      expect(spinning()).toEqual([true]);

      layer.setLayer({ active: false });
      flushSync();
      expect(spinning()).toEqual([false]);
    });
  });
});

describe('Spinner in a workspace layer', () => {
  it('spins outside any layer, where mounted means on screen', () => {
    render();
    intersect(true);

    expect(spinning()).toEqual([true]);
  });

  it('pauses while its layer is covered by the other one', () => {
    const layer = renderInLayer({ count: 3 });
    intersect(true);
    expect(spinning()).toEqual([true, true, true]);
    const before = rotors();

    // The covered layer stays mounted and its spinners still intersect the
    // viewport: only the layer knows they cannot be seen.
    layer.setLayer({ active: false });
    flushSync();
    expect(spinning()).toEqual([false, false, false]);

    layer.setLayer({ active: true });
    flushSync();
    expect(spinning()).toEqual([true, true, true]);
    expect(rotors()).toEqual(before);
  });

  it('pauses while the workspace is parked under settings or the diff view', () => {
    const layer = renderInLayer();
    intersect(true);

    layer.setLayer({ parked: true });
    flushSync();
    expect(spinning()).toEqual([false]);

    layer.setLayer({ parked: false });
    flushSync();
    expect(spinning()).toEqual([true]);
  });

  it('needs the layer, the viewport and the document all at once', () => {
    const layer = renderInLayer();
    layer.setLayer({ active: false });
    flushSync();

    intersect(true);
    expect(spinning()).toEqual([false]);

    layer.setLayer({ active: true });
    flushSync();
    expect(spinning()).toEqual([true]);

    intersect(false);
    layer.setLayer({ active: false });
    layer.setLayer({ active: true });
    flushSync();
    expect(spinning()).toEqual([false]);

    intersect(true);
    showDocument('hidden');
    expect(spinning()).toEqual([false]);
    showDocument('visible');
    expect(spinning()).toEqual([true]);
  });

  it('touches nothing but the rotor when the layer flips', () => {
    const layer = renderInLayer({ count: 2 });
    intersect(true);
    const html = (el: HTMLElement) => el.outerHTML.replaceAll(' spinning', '');
    const before = outers().map(html);
    const outerClasses = outers().map((el) => el.className);

    layer.setLayer({ active: false });
    flushSync();

    // The play state lives on the rotor alone; the outer box and the icon
    // are not restyled.
    expect(outers().map((el) => el.className)).toEqual(outerClasses);
    expect(outers().map(html)).toEqual(before);
  });

  it('starts paused again after a remount, until the observer reports', () => {
    const layer = renderInLayer();
    intersect(true);
    const first = rotor();

    layer.setShown(false);
    flushSync();
    expect(rotors()).toHaveLength(0);
    expect(FakeIntersectionObserver.live).toHaveLength(0);

    layer.setShown(true);
    flushSync();
    expect(rotor()).not.toBe(first);
    expect(spinning()).toEqual([false]);

    intersect(true);
    expect(spinning()).toEqual([true]);
  });
});

// jsdom applies no component stylesheet, so the rules the behaviour above
// depends on are read from the source.
describe('Spinner stylesheet', () => {
  const style = spinnerSource.slice(spinnerSource.indexOf('<style>'));
  const rule = (selector: string): string => {
    const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const match = new RegExp(`(?:^|\\n)\\s*${escaped}\\s*\\{([^}]*)\\}`).exec(style);
    if (!match) throw new Error(`no rule for ${selector}`);
    return match[1].replace(/\s+/g, ' ').trim();
  };

  it('animates the rotor with keyframes declared in this component', () => {
    // Svelte scopes keyframe names per component: a declaration anywhere
    // else would name keyframes that do not exist.
    expect(style).toMatch(/@keyframes spinner-rotate\s*\{/);
    expect(rule('.spinner-rotor')).toContain(
      'animation: spinner-rotate 1s linear infinite paused;'
    );
    expect(style).not.toContain(':global');
    expect(style).not.toContain('-global-');
  });

  it('runs only with the spinning class', () => {
    expect(rule('.spinner-rotor.spinning')).toBe('animation-play-state: running;');
  });

  it('turns about the exact centre, written into the keyframes', () => {
    // WebKit rounds a composited layer's transform-origin to a device pixel,
    // which makes odd sizes wobble at 1x; the translate pair is not rounded.
    expect(rule('.spinner-rotor')).toContain('transform-origin: 0 0;');
    expect(rule('from')).toBe('transform: translate(50%, 50%) rotate(0deg) translate(-50%, -50%);');
    expect(rule('to')).toBe('transform: translate(50%, 50%) rotate(360deg) translate(-50%, -50%);');
  });

  it('keeps the rotor a block that a flex parent cannot shrink', () => {
    expect(rule('.spinner-rotor')).toContain('display: block;');
    expect(rule('.spinner-rotor')).toContain('flex: none;');
  });

  it('stops turning under reduced motion and keeps the icon', () => {
    const media =
      /@media \(prefers-reduced-motion: reduce\)\s*\{\s*\.spinner-rotor\s*\{([^}]*)\}/.exec(style);
    expect(media?.[1].trim()).toBe('animation: none;');
  });

  it('promotes nothing ahead of time and animates nothing in the markup', () => {
    // The comments may name these; no declaration or element may.
    const declarations = style.replace(/\/\*[\s\S]*?\*\//g, '');
    expect(declarations).not.toContain('will-change');
    expect(spinnerSource).not.toContain('<animateTransform');
  });

  it('keeps the outer box and the icon as they were', () => {
    expect(rule('.spinner')).toBe(
      'display: inline-flex; align-items: center; justify-content: center; line-height: 0;'
    );
    expect(rule('.spinner-svg')).toBe('display: block; overflow: visible;');
    expect(rule('.spinner.danger .spinner-svg')).toBe('color: var(--ui-danger);');
  });
});
