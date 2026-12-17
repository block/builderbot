import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import Spinner from './Spinner.svelte';
import spinnerSource from './Spinner.svelte?raw';
import SpinnerInButton from './testStubs/SpinnerInButton.svelte';
import SpinnerInLayer from './testStubs/SpinnerInLayer.svelte';
import { FakeResizeObserver } from './testStubs/fakeResizeObserver';
import {
  FakeIntersectionObserver,
  setDocumentVisibility,
} from './testStubs/fakeIntersectionObserver';

// The real Spinner over the real on-screen registry and workspace layer
// context. jsdom lays nothing out and applies no component stylesheet, so the
// viewport and the laid-out size are hand-driven observers and the rotor's
// `spinning` class stands for the running animation; the stylesheet itself is
// checked as source at the end. That the rotation centre holds still in
// WebKit, and that the turning icon is as sharp as one redrawn every frame,
// are browser checks (see the commits that introduced the rotor and its soft
// edges), not something jsdom can show.

/** How many times its size the icon is drawn; the keyframes scale it back. */
const SCALE = 6;
/** The scale back, as the stylesheet can carry it: the production minifier
 *  keeps six places, so the icon comes out two parts in a million large. */
const SCALE_BACK = Number((1 / SCALE).toFixed(6));

// Read as source: jsdom applies no component stylesheet.
const style = spinnerSource.slice(spinnerSource.indexOf('<style>'));
const rule = (selector: string): string => {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const match = new RegExp(`(?:^|\\n)\\s*${escaped}\\s*\\{([^}]*)\\}`).exec(style);
  if (!match) throw new Error(`no rule for ${selector}`);
  return match[1].replace(/\s+/g, ' ').trim();
};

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
const frame = () => target.querySelector<HTMLElement>('.spinner-frame')!;
const gauge = () => target.querySelector<HTMLElement>('.spinner-gauge')!;
const lens = () => target.querySelector<HTMLElement>('.spinner-lens')!;
/** The empty SVG that takes the host's size, and the drawing. */
const sizer = () => target.querySelector<SVGSVGElement>('svg.spinner-box')!;
const drawing = () => target.querySelector<SVGSVGElement>('svg.spinner-svg')!;
const spinning = () => rotors().map((el) => el.classList.contains('spinning'));
const soft = () => [...target.querySelectorAll<SVGGElement>('g.spinner-soft')];
const plain = () => [...target.querySelectorAll<SVGPathElement>('path.spinner-plain')];

/** The engine the page says it is: WebKit names Apple as its vendor. */
function engine(vendor: string): void {
  vi.spyOn(navigator, 'vendor', 'get').mockReturnValue(vendor);
}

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
  // The plain drawing unless a test says WebKit: jsdom happens to name Apple.
  engine('Google Inc.');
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

    const svg = drawing();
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

    const paths = [...drawing().querySelectorAll('path')].map((path) => path.getAttribute('d'));
    expect(paths).toEqual(['M21 12a9 9 0 1 1-9 9 9 9 0 0 1 9-9Z', 'M21 12v0']);
  });

  it('defaults to 16px', () => {
    render();

    expect(drawing().getAttribute('width')).toBe('16');
    expect(sizer().getAttribute('width')).toBe('16');
  });

  it.each([10, 11, 12, 13, 14, 16, 20, 24])(
    'asks for %ipx the way the SMIL spinner did: as SVG attributes',
    (size) => {
      render({ size });

      // Attributes are the weakest say there is, so a host that sizes the
      // SVGs inside it decides, with or without `!important`.
      for (const svg of [sizer(), drawing()]) {
        expect(svg.getAttribute('width')).toBe(String(size));
        expect(svg.getAttribute('height')).toBe(String(size));
      }
    }
  );

  it('sets no size of its own anywhere, so it never fights the host', () => {
    render({ size: 12 });

    for (const el of [outer(), frame(), gauge(), rotor(), lens(), sizer(), drawing()]) {
      expect(el.getAttribute('style') ?? '').not.toMatch(/(?:^|[;\s-])(?:width|height)\s*:/);
    }
    // Nor does its stylesheet give either SVG one.
    expect(rule('.spinner-box')).not.toMatch(/width|height/);
    expect(rule('.spinner-svg')).not.toMatch(/width|height/);
  });

  it('gives a host the same hooks on both SVGs', () => {
    // A button sizes `svg:not([class*='size-'])`: a class with `size-` in it
    // on either SVG would opt that one out, and the two would disagree.
    render();

    for (const svg of [sizer(), drawing()]) {
      expect(svg.getAttribute('class')).not.toContain('size-');
      expect(svg.id).toBe('');
    }
    expect(sizer().namespaceURI).toBe(drawing().namespaceURI);
    expect(sizer().localName).toBe('svg');
  });

  it('wraps an empty SVG in the frame and hangs the drawing off the rotor beside it', () => {
    render();

    expect([...outer().children]).toEqual([frame()]);
    expect([...frame().children]).toEqual([sizer(), gauge()]);
    expect([...gauge().children]).toEqual([rotor()]);
    expect([...rotor().children]).toEqual([lens()]);
    expect([...lens().children]).toEqual([drawing()]);
    // The frame's size is the first SVG's: it must have nothing in it to
    // draw, and must come to the host exactly as the drawing does.
    expect(sizer().childNodes).toHaveLength(0);
  });

  it('hides itself from assistive technology and carries the caller classes on the outer box', () => {
    render({ class: 'danger row-spinner' });

    expect(outer().getAttribute('aria-hidden')).toBe('true');
    expect(outer().classList.contains('spinner')).toBe(true);
    expect(outer().classList.contains('danger')).toBe(true);
    expect(outer().classList.contains('row-spinner')).toBe(true);
    // The outer box is what callers style and what stays still.
    expect(rotor().classList.contains('danger')).toBe(false);
    expect(frame().classList.contains('danger')).toBe(false);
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
    const before = { rotor: rotor(), sizer: sizer(), drawing: drawing() };
    expect(drawing().getAttribute('width')).toBe('12');

    layer.setSize(20);
    flushSync();

    expect(rotor()).toBe(before.rotor);
    expect(sizer()).toBe(before.sizer);
    expect(drawing()).toBe(before.drawing);
    for (const svg of [sizer(), drawing()]) {
      expect(svg.getAttribute('width')).toBe('20');
      expect(svg.getAttribute('height')).toBe('20');
    }
  });
});

// What the app's stylesheet makes of the classes a host carries, at the
// app's 13px root: the Tailwind class on the host, the SVGs it selects
// inside, and the size it gives them, in stylesheet order. jsdom has no
// Tailwind and its selector engine cannot match these class names, so each
// rule is written out against a token stamped on any host that carries the
// class; the cascade over them (specificity, order, `!important`, inline
// styles, `:not([class*='size-'])`) is jsdom's own.
const HOST_SVG_RULES: [hostClass: string, svgs: string, px: number, important: boolean][] = [
  ["[&_svg:not([class*='size-'])]:size-4", "svg:not([class*='size-'])", 13, false],
  ["[&_svg:not([class*='size-'])]:size-3", "svg:not([class*='size-'])", 9.75, false],
  ['[&_svg]:!size-3', 'svg', 9.75, true],
  ['[&_svg]:!size-3.5', 'svg', 11.375, true],
];

/** Call sites, one per way a host sizes its SVGs: the `size` asked for and
 *  the size the SMIL spinner was laid out and drawn at there. */
const HOSTS: {
  site: string;
  variant?: 'outline' | 'accent' | 'ghost';
  size?: 'sm' | 'xs' | 'icon';
  class?: string;
  spinner: number;
  icon: number;
}[] = [
  { site: 'NewTagDialog (default button)', spinner: 14, icon: 13 },
  {
    site: 'StagedctlPathSetting (sm button)',
    variant: 'outline',
    size: 'sm',
    spinner: 12,
    icon: 13,
  },
  {
    site: 'DisconnectedSessionAlert (xs button)',
    variant: 'outline',
    size: 'xs',
    spinner: 14,
    icon: 9.75,
  },
  {
    site: 'SessionChatPane (xs button)',
    variant: 'accent',
    size: 'xs',
    class: 'shrink-0',
    spinner: 12,
    icon: 9.75,
  },
  {
    site: 'RepoCard (!size-3)',
    variant: 'ghost',
    class: 'touch-hit size-[22px] rounded-[4px] p-0 [&_svg]:!size-3',
    spinner: 12,
    icon: 9.75,
  },
  {
    site: 'RunningActionPills (!size-3)',
    variant: 'ghost',
    class: 'touch-hit h-auto rounded-full border px-3 py-1.5 gap-1.5 text-xs [&_svg]:!size-3',
    spinner: 12,
    icon: 9.75,
  },
  {
    site: 'BranchCardPrButton (!size-3.5)',
    variant: 'outline',
    size: 'sm',
    class: 'touch-hit min-w-0 max-w-full !shrink gap-1.5 text-xs font-medium [&_svg]:!size-3.5',
    spinner: 13,
    icon: 11.375,
  },
  {
    site: 'SessionLauncher (!size-3.5)',
    variant: 'ghost',
    size: 'icon',
    class: 'size-7 rounded-md [&_svg]:!size-3.5',
    spinner: 14,
    icon: 11.375,
  },
  {
    site: 'PinnedActionCircleButton (!size-3.5)',
    variant: 'ghost',
    class: 'touch-hit size-7 rounded-full [&_svg]:!size-3.5 border-0',
    spinner: 14,
    icon: 11.375,
  },
];

// The SMIL spinner was one SVG in the outer box, so a host's rule for SVGs
// was the icon's size and its footprint. A button that sizes its SVGs with
// `!important` once left the turning icon a speck circling an empty button:
// the drawing was meant to be laid out several times `size`, the host's rule
// won, and the transform went on scaling it back down. Here every part
// follows whatever the host lays an SVG out at.
describe('Spinner in a host that sizes its SVGs', () => {
  /** The size an SVG is laid out at: a stylesheet's where one sizes it,
   *  else its attributes. */
  function laidOut(svg: SVGSVGElement): [number, number] {
    const computed = getComputedStyle(svg);
    const side = (name: 'width' | 'height') => {
      const css = parseFloat(computed.getPropertyValue(name));
      return Number.isFinite(css) ? css : Number(svg.getAttribute(name));
    };
    return [side('width'), side('height')];
  }

  /** The size the icon is drawn: the drawing as laid out, magnified by the
   *  lens and scaled back by the rotor. The two cancel to the six places of
   *  SCALE_BACK, which is why sizes are compared to a ten-thousandth of a
   *  pixel. */
  function drawn(): [number, number] {
    const lensScale = Number(/transform: scale\(([\d.]+)\);/.exec(rule('.spinner-lens'))![1]);
    const rotorScale = Number(/ scale\(([\d.]+)\) /.exec(rule('.spinner-rotor'))![1]);
    return laidOut(drawing()).map((side) => side * lensScale * rotorScale) as [number, number];
  }

  /** Layout, as the browser would report it: the frame is the first SVG's box. */
  function layOut(): void {
    FakeResizeObserver.report(laidOut(sizer())[0], frame());
    flushSync();
  }

  /** Stamp a host with the rules its classes select, as the app's
   *  stylesheet would apply them. */
  function applyHostRules(host: Element): void {
    const carried = HOST_SVG_RULES.flatMap(([hostClass], index) =>
      host.classList.contains(hostClass) ? [`rule-${index}`] : []
    );
    host.setAttribute('data-svg-rules', carried.join(' '));
  }

  function renderInButton(host: (typeof HOSTS)[number]) {
    mounted.push(
      mount(SpinnerInButton, {
        target,
        props: { variant: host.variant, size: host.size, class: host.class, spinner: host.spinner },
      })
    );
    flushSync();
    applyHostRules(target.querySelector('button')!);
  }

  beforeEach(() => {
    engine('Apple Computer, Inc.');
    FakeResizeObserver.install();
    const sheet = document.createElement('style');
    sheet.textContent = HOST_SVG_RULES.map(([, svgs, px, important], index) => {
      const value = `${px}px${important ? ' !important' : ''}`;
      return `[data-svg-rules~="rule-${index}"] ${svgs} { width: ${value}; height: ${value}; }`;
    }).join('\n');
    document.head.append(sheet);
  });

  afterEach(() => {
    document.head.innerHTML = '';
  });

  it('is its own size where nothing sizes it', () => {
    render({ size: 12 });
    layOut();

    expect(laidOut(sizer())).toEqual([12, 12]);
    for (const side of drawn()) expect(side).toBeCloseTo(12, 4);
  });

  describe.each(HOSTS)('$site, size $spinner', (host) => {
    beforeEach(() => {
      renderInButton(host);
      layOut();
    });

    it('is inside the real button, which carries a rule for its SVGs', () => {
      const button = target.querySelector('button')!;
      expect(button.contains(outer())).toBe(true);
      expect(button.getAttribute('data-svg-rules')).toMatch(/rule-\d/);
    });

    it(`takes up ${host.icon}px, as the SMIL spinner did`, () => {
      // The frame wraps this SVG and nothing else, so this is the footprint.
      expect(laidOut(sizer())).toEqual([host.icon, host.icon]);
    });

    it(`is drawn ${host.icon}px`, () => {
      expect(laidOut(drawing())).toEqual([host.icon, host.icon]);
      const [width, height] = drawn();
      expect(width).toBeCloseTo(host.icon, 4);
      expect(height).toBeCloseTo(host.icon, 4);
    });

    it('still has its arc', () => {
      const paths = [...drawing().querySelectorAll('path')];
      expect(paths.length).toBeGreaterThan(0);
      for (const path of paths) expect(path.getAttribute('d')).toBe('M21 12a9 9 0 1 1-6.219-8.56');
    });

    it('sizes its soft edges for the icon as drawn, not as asked for', () => {
      const unit = Number(soft()[0].style.getPropertyValue('--spinner-unit'));
      expect(unit).toBeCloseTo(48 / host.icon, 6);
    });
  });

  it('follows the host when its rule changes', () => {
    renderInButton(HOSTS[0]);
    layOut();
    expect(drawn()[0]).toBeCloseTo(13, 4);

    const button = target.querySelector('button')!;
    button.classList.add('[&_svg]:!size-3');
    applyHostRules(button);
    layOut();

    expect(laidOut(sizer())).toEqual([9.75, 9.75]);
    expect(drawn()[0]).toBeCloseTo(9.75, 4);
    expect(Number(soft()[0].style.getPropertyValue('--spinner-unit'))).toBeCloseTo(48 / 9.75, 6);
  });

  it('keeps the asked-for size for the soft edges until layout reports, and while it reports none', () => {
    render({ size: 14 });
    const unit = () => Number(soft()[0].style.getPropertyValue('--spinner-unit'));
    expect(unit()).toBeCloseTo(48 / 14, 6);

    // Not rendered: a box inside `display: none` reports 0.
    FakeResizeObserver.report(0, frame());
    flushSync();
    expect(unit()).toBeCloseTo(48 / 14, 6);
  });

  it('watches the frame, on one observer for every spinner, and lets go with the last', () => {
    const first = render();
    render();

    expect(FakeResizeObserver.instances).toHaveLength(1);
    const [observer] = FakeResizeObserver.instances;
    expect([...observer.observed]).toEqual([...target.querySelectorAll('.spinner-frame')]);

    unmount(first);
    unmount(mounted[1]);
    mounted = [];
    flushSync();
    expect(observer.disconnected).toBe(true);
  });

  it('measures nothing where the stroke stays plain', () => {
    engine('Google Inc.');
    render();

    expect(FakeResizeObserver.instances).toHaveLength(0);
  });
});

// WebKit turns one bitmap of the icon, SCALE times its size, on the
// compositor. The soft edges are what that bitmap needs to come out as sharp
// and as steady as a redrawn icon. A paused rotor keeps its layer and is
// resampled all the same, so they are there whether it turns or not.
describe('Spinner soft edges', () => {
  const edges = () =>
    [...soft()[0].querySelectorAll('path')].map((path) => ({
      d: path.getAttribute('d'),
      offset: Number(path.style.getPropertyValue('--spinner-edge')),
      opacity: Number(path.getAttribute('stroke-opacity')),
    }));

  beforeEach(() => engine('Apple Computer, Inc.'));

  it('draws the stroke as six steps across one device pixel', () => {
    render({ size: 12 });

    expect(soft()).toHaveLength(1);
    const steps = edges();
    expect(steps).toHaveLength(SCALE);
    expect(new Set(steps.map((step) => step.d))).toEqual(new Set(['M21 12a9 9 0 1 1-6.219-8.56']));

    // Widest first, evenly spaced and symmetric about the true edge, inside
    // half a device pixel either way.
    const offsets = steps.map((step) => step.offset);
    expect(offsets[0]).toBeGreaterThan(0.4);
    expect(offsets[0]).toBeLessThan(0.5);
    for (let index = 1; index < offsets.length; index++) {
      expect(offsets[index - 1] - offsets[index]).toBeCloseTo(offsets[0] / ((SCALE - 1) / 2), 3);
    }
    offsets.forEach((offset, index) => {
      expect(offset + offsets[offsets.length - 1 - index]).toBeCloseTo(0, 6);
    });

    // The steps the 6x drawing was measured with.
    const measured = [0.4046, 0.2428, 0.0809, -0.0809, -0.2428, -0.4046];
    offsets.forEach((offset, index) => expect(offset).toBeCloseTo(measured[index], 3));
    const opacities = [1 / 6, 1 / 5, 1 / 4, 1 / 3, 1 / 2, 1];
    steps.forEach((step, index) => expect(step.opacity).toBeCloseTo(opacities[index], 3));
  });

  it('stacks the steps so each carries the same weight', () => {
    render();

    // Painted in order, a step shows through whatever the later, narrower
    // ones leave uncovered: 1/6 of the first, 1/5 of the rest, and so on.
    let uncovered = 1;
    const weights = edges().map((step) => {
      const weight = step.opacity * uncovered;
      uncovered -= weight;
      return weight;
    });
    for (const weight of weights) expect(weight).toBeCloseTo(1 / SCALE, 3);
    expect(uncovered).toBeCloseTo(0, 3);
  });

  it.each([10, 12, 14, 24])('measures the steps in view box units for a %ipx icon', (size) => {
    render({ size });

    // 24 units span `size` pixels and the stroke has two edges.
    expect(Number(soft()[0].style.getPropertyValue('--spinner-unit'))).toBeCloseTo(48 / size, 6);
  });

  it('keeps the plain icon in place underneath', () => {
    render();

    expect(plain()).toHaveLength(1);
    expect(soft()[0].nextElementSibling).toBe(plain()[0]);
  });

  it('softens both paths of the refresh icon', () => {
    render({ icon: 'refresh' });

    const steps = edges();
    expect(steps).toHaveLength(2 * SCALE);
    expect(steps.slice(0, 2).map((step) => step.d)).toEqual([
      'M21 12a9 9 0 1 1-9 9 9 9 0 0 1 9-9Z',
      'M21 12v0',
    ]);
    expect(steps[0].offset).toBe(steps[1].offset);
    expect(plain()).toHaveLength(2);
  });

  it('is drawn the same paused as turning: before it starts, off screen and back', () => {
    // A rotor that stops in view must not change weight, edge or place, so
    // nothing in the drawing may depend on whether it is turning.
    render();
    const picture = () => drawing().outerHTML;
    const nodes = {
      rotor: rotor(),
      drawing: drawing(),
      soft: soft()[0],
      paths: [...drawing().querySelectorAll('path')],
    };
    const paused = picture();
    expect(spinning()).toEqual([false]);
    expect(soft()).toHaveLength(1);

    intersect(true);
    expect(spinning()).toEqual([true]);
    expect(picture()).toBe(paused);

    intersect(false);
    expect(spinning()).toEqual([false]);
    expect(picture()).toBe(paused);

    intersect(true);
    showDocument('hidden');
    expect(spinning()).toEqual([false]);
    expect(picture()).toBe(paused);
    showDocument('visible');

    // The same nodes throughout: nothing is redrawn at a pause or a resume,
    // and the animation, and so its phase, stays on the one rotor.
    expect(rotor()).toBe(nodes.rotor);
    expect(drawing()).toBe(nodes.drawing);
    expect(soft()[0]).toBe(nodes.soft);
    expect([...drawing().querySelectorAll('path')]).toEqual(nodes.paths);
  });

  it('is drawn the same when its layer is covered and shown again', () => {
    const layer = renderInLayer();
    intersect(true);
    const turning = drawing().outerHTML;
    const paths = [...drawing().querySelectorAll('path')];

    layer.setLayer({ parked: true });
    flushSync();
    expect(spinning()).toEqual([false]);
    expect(drawing().outerHTML).toBe(turning);

    layer.setLayer({ parked: false });
    flushSync();
    expect(spinning()).toEqual([true]);
    expect(drawing().outerHTML).toBe(turning);
    expect([...drawing().querySelectorAll('path')]).toEqual(paths);
  });

  it.each(['Google Inc.', ''])('leaves the stroke plain for vendor "%s"', (vendor) => {
    // Chromium rasterises the layer at the size it ends up, where the steps
    // would only blur the stroke.
    engine(vendor);
    render();
    intersect(true);

    expect(spinning()).toEqual([true]);
    expect(soft()).toHaveLength(0);
    expect(plain()).toHaveLength(1);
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
    engine('Apple Computer, Inc.');
    const layer = renderInLayer({ count: 2 });
    intersect(true);
    // What the flip may change: the rotor's class.
    const html = (el: HTMLElement) => el.outerHTML.replaceAll(' spinning', '');
    const before = outers().map(html);
    const outerClasses = outers().map((el) => el.className);
    const icons = [...target.querySelectorAll('svg')];
    const paths = [...target.querySelectorAll('path')];

    layer.setLayer({ active: false });
    flushSync();

    // The play state lives on the rotor alone; the outer box, the frame and
    // the icon are not restyled, and nothing is redrawn.
    expect(spinning()).toEqual([false, false]);
    expect(outers().map((el) => el.className)).toEqual(outerClasses);
    expect(outers().map(html)).toEqual(before);
    expect([...target.querySelectorAll('svg')]).toEqual(icons);
    expect([...target.querySelectorAll('path')]).toEqual(paths);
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
  /** The declarations, without the comments that may name anything. */
  const declarations = style.replace(/\/\*[\s\S]*?\*\//g, '');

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

  it('makes the frame exactly the box of the SVG the host sizes', () => {
    expect(rule('.spinner-frame')).toBe(
      'position: relative; display: block; flex: none; width: fit-content;'
    );
    expect(rule('.spinner-box')).toBe('display: block;');
  });

  it('measures the frame with a size container that covers it', () => {
    expect(rule('.spinner-gauge')).toBe('position: absolute; inset: 0; container-type: size;');
  });

  it('starts the rotor, the lens and the drawing on the corner of the frame', () => {
    // No box in the layer has an offset or a size that WebKit could round.
    for (const declaration of [
      'position: absolute;',
      'left: 0;',
      'top: 0;',
      'width: 0;',
      'height: 0;',
      'transform-origin: 0 0;',
    ]) {
      expect(rule('.spinner-rotor')).toContain(declaration);
    }
    expect(rule('.spinner-lens')).toBe(
      `display: block; width: 0; height: 0; transform-origin: 0 0; transform: scale(${SCALE});`
    );
    expect(rule('.spinner-svg')).toBe('display: block; overflow: visible;');
    for (const selector of ['.spinner-rotor', '.spinner-lens', '.spinner-svg']) {
      expect(rule(selector)).not.toMatch(/margin|padding|inset|(?:left|top|right|bottom): [^0]/);
    }
  });

  /** The rotor's transform at an angle: out to the centre, turn, down to a
   *  sixth, back by half the drawing. Halves of the frame as container
   *  units. */
  const turned = (angle: string) =>
    `transform: translate(50cqw, 50cqh) ${angle}scale(${SCALE_BACK}) translate(-${50 * SCALE}cqw, -${50 * SCALE}cqh);`;

  it('turns about the centre of the frame, which it reaches by lengths', () => {
    expect(rule('from')).toBe(turned('rotate(0deg) '));
    expect(rule('to')).toBe(turned('rotate(360deg) '));
  });

  it('animates nothing but the turn', () => {
    const keyframes = /@keyframes spinner-rotate\s*\{([\s\S]*?\})\s*\}/.exec(declarations)![1];
    expect(keyframes.replace(/\s+/g, ' ').trim()).toBe(
      `from { ${turned('rotate(0deg) ')} } to { ${turned('rotate(360deg) ')} }`
    );
    // The two differ in the angle and nothing else.
    expect(rule('from').replace('rotate(0deg)', 'rotate(360deg)')).toBe(rule('to'));
  });

  it('builds the turn from one transform, never the separate properties', () => {
    // The production CSS minifier (Lightning CSS) folds `translate`,
    // `rotate` and `scale` declarations into a `transform` in the same
    // rule: before it they are dropped, after it they are appended in the
    // wrong order. Either puts the icon off its box in a built app while
    // every unminified page still looks right.
    expect(declarations).not.toMatch(/(?:^|[\s;{])(?:translate|rotate|scale)\s*:/);
  });

  it('keeps the drawing down and right of the corner, and the layer with it', () => {
    // A lens that also centred the drawing on the pivot would hang the
    // layer up and left of the icon, where WebKit stops drawing it near
    // the top and left of the window.
    expect(rule('.spinner-lens')).not.toContain('translate');
    expect(rule('.spinner-svg')).not.toMatch(/transform|translate/);
  });

  it('carries no percentage in any transform, and no origin but the corner', () => {
    // WebKit resolves a composited layer's percentages against its box
    // rounded to whole CSS pixels, and rounds its transform origin to a
    // device pixel: at a host's 9.75px or 11.375px either moves the pivot,
    // and the arc orbits.
    const transforms = [...declarations.matchAll(/(?:^|[\s;{])transform\s*:([^;]*);/g)];
    expect(transforms.length).toBeGreaterThan(0);
    for (const [, value] of transforms) expect(value).not.toContain('%');
    const origins = [...declarations.matchAll(/transform-origin\s*:([^;]*);/g)];
    expect(origins.map(([, value]) => value.trim())).toEqual(['0 0', '0 0']);
  });

  it('rests with the icon its own size and in its own place', () => {
    // With no turn, half the frame out and six halves back at a sixth
    // cancel, and so do the lens and the rotor's scale: both to the six
    // places a sixth is written to, which is a ten-thousandth of a percent
    // of the frame and two parts in a million of the icon's size.
    const rotor = rule('.spinner-rotor');
    expect(rotor).toContain(turned(''));
    const [, out, scale, back] =
      /transform: translate\((\d+)cqw, \d+cqh\) scale\(([\d.]+)\) translate\(-(\d+)cqw, -\d+cqh\);/
        .exec(rotor)!
        .map(Number);
    const lensScale = Number(/transform: scale\((\d+)\);/.exec(rule('.spinner-lens'))![1]);
    expect(Math.abs(out - scale * back)).toBeLessThan(0.00011);
    expect(Math.abs(scale * lensScale - 1)).toBeLessThan(0.0000021);
    expect(scale).toBe(SCALE_BACK);
    expect(back).toBe(50 * SCALE);
    expect(lensScale).toBe(SCALE);
  });

  it('measures the soft edges in device pixels', () => {
    expect(rule('.spinner-soft')).toBe('--spinner-device-px: 1;');
    const at = (query: string) =>
      new RegExp(`@media \\(${query}\\)\\s*\\{\\s*\\.spinner-soft\\s*\\{([^}]*)\\}`)
        .exec(style)?.[1]
        .trim();
    expect(at('min-resolution: 1.5dppx')).toBe('--spinner-device-px: 0.5;');
    expect(at('min-resolution: 2.5dppx')).toBe('--spinner-device-px: 0.3333;');
    // Never a negative width: under 9.7px on a 1x display the narrowest
    // step would be one.
    expect(rule('.spinner-soft path')).toBe(
      'stroke-width: max( 0px, calc(2px + var(--spinner-edge) * var(--spinner-unit) * var(--spinner-device-px) * 1px) );'
    );
  });

  it('shows the plain stroke only where there are no soft edges', () => {
    expect(rule('.spinner-soft ~ .spinner-plain')).toBe('display: none;');
  });

  it('draws nothing differently for the spinning class', () => {
    // Only the play state: a paused icon in view must look as it did turning.
    const rules = [...declarations.matchAll(/([^{}]*\.spinning[^{}]*)\{([^}]*)\}/g)];
    expect(rules.map(([, selector, body]) => [selector.trim(), body.trim()])).toEqual([
      ['.spinner-rotor.spinning', 'animation-play-state: running;'],
    ]);
  });

  it('stops turning under reduced motion and paints the plain icon directly', () => {
    const block = style.slice(style.indexOf('@media (prefers-reduced-motion: reduce)'));
    const inBlock = (selector: string) =>
      new RegExp(`\\s${selector.replace(/[.~]/g, '\\$&')}\\s*\\{([^}]*)\\}`)
        .exec(block)?.[1]
        .replace(/\s+/g, ' ')
        .trim();
    // No animation, so no layer and nothing to resample: neither transform
    // is needed and the steps would only blur the stroke.
    expect(inBlock('.spinner-rotor')).toBe('animation: none; transform: none;');
    expect(inBlock('.spinner-lens')).toBe('transform: none;');
    expect(inBlock('.spinner-soft')).toBe('display: none;');
    expect(inBlock('.spinner-soft ~ .spinner-plain')).toBe('display: inline;');
  });

  it('promotes nothing ahead of time and animates nothing in the markup', () => {
    expect(declarations).not.toContain('will-change');
    expect(spinnerSource).not.toContain('<animateTransform');
  });

  it('keeps the outer box and the danger colour as they were', () => {
    expect(rule('.spinner')).toBe(
      'display: inline-flex; align-items: center; justify-content: center; line-height: 0;'
    );
    expect(rule('.spinner.danger .spinner-svg')).toBe('color: var(--ui-danger);');
  });
});
