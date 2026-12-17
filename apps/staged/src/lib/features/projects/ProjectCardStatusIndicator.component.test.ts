import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  FakeIntersectionObserver,
  setDocumentVisibility,
} from '../../shared/testStubs/fakeIntersectionObserver';
import type { ProjectStatus, ProjectStatusKind } from './projectStatus';

// The real indicator over the real Spinner and SineWave, through each busy
// status a card can show. The board's own tests stand the indicator in, so
// this is where its spinner is exercised: which statuses carry one, and that
// pausing it — off screen, hidden document, covered layer — neither remounts
// the status node nor replays its fade. jsdom has no Web Animations, so the
// fades run on a stand-in the test finishes by hand.

vi.mock('../../stores/disconnectedSessions.svelte', () => ({
  disconnectedSessionsStore: { projectReconcileState: () => null },
}));
vi.mock('../../stores/projectsData.svelte', () => ({
  projectsDataStore: { transferringProjects: new Map() },
}));

import StatusIndicatorInLayer from './testStubs/StatusIndicatorInLayer.svelte';

/** One `element.animate()` call: a fade's delay or the fade itself. */
interface FakeAnimation {
  element: Element;
  duration: number;
  finished: boolean;
  cancelled: boolean;
  currentTime: number;
  playState: string;
  effect: unknown;
  onfinish: (() => void) | null;
  cancel(): void;
}
let animations: FakeAnimation[] = [];

/** Run every fade — delay, then the fade proper — through to its end. */
async function finishFades(): Promise<void> {
  // Svelte starts a transition a microtask after the DOM changes, and the
  // fade proper only once its delay animation has finished.
  for (let round = 0; round < 6; round++) {
    await tick();
    for (const animation of animations.filter((a) => !a.finished && !a.cancelled)) {
      animation.finished = true;
      animation.currentTime = animation.duration;
      animation.playState = 'finished';
      animation.onfinish?.();
    }
    flushSync();
  }
}

type Harness = ReturnType<typeof mount> & {
  setStatus(next: ProjectStatus): void;
  setLayerActive(next: boolean): void;
};
let component: Harness | null = null;
let target: HTMLElement;

function status(
  kind: ProjectStatusKind,
  runActionPhase: ProjectStatus['runActionPhase'] = null
): ProjectStatus {
  return { kind, runningCount: kind === 'running' ? 1 : 0, runActionPhase };
}

function render(initial: ProjectStatus): Harness {
  component = mount(StatusIndicatorInLayer, { target, props: { status: initial } }) as Harness;
  flushSync();
  return component;
}

async function setStatus(next: ProjectStatus): Promise<void> {
  component!.setStatus(next);
  flushSync();
  await tick();
}

function intersect(intersecting: boolean): void {
  FakeIntersectionObserver.reportAll(intersecting);
  flushSync();
}

const indicators = () => [...target.querySelectorAll<HTMLElement>('.status-indicator')];
const indicator = () => indicators()[0];
const rotors = () => [...target.querySelectorAll<HTMLElement>('.spinner-rotor')];
/** The size a spinner asks for: its SVG's attributes, which a host may override. */
const iconSize = (rotor: HTMLElement) => {
  const svg = rotor.querySelector('svg')!;
  return [svg.getAttribute('width'), svg.getAttribute('height')];
};
const waves = () => [...target.querySelectorAll<HTMLElement>('.sine-wave-container')];
const spinning = () => rotors().map((el) => el.classList.contains('spinning'));
const kindOf = (el: HTMLElement) => el.className.replace(/\bs-\S+|svelte-\S+/g, '').trim();

beforeEach(() => {
  animations = [];
  Element.prototype.animate = function (this: Element, _keyframes, options) {
    const animation: FakeAnimation = {
      element: this,
      duration: (options as KeyframeAnimationOptions).duration as number,
      finished: false,
      cancelled: false,
      currentTime: 0,
      playState: 'running',
      effect: {},
      onfinish: null,
      cancel() {
        animation.cancelled = true;
      },
    };
    animations.push(animation);
    return animation as unknown as Animation;
  };
  FakeIntersectionObserver.install();
  // The wave draws on animation frames; nothing here watches it move.
  vi.stubGlobal('requestAnimationFrame', () => 1);
  vi.stubGlobal('cancelAnimationFrame', () => {});
  target = document.createElement('div');
  document.body.append(target);
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  flushSync();
  document.body.innerHTML = '';
  delete (Element.prototype as Partial<Element>).animate;
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('ProjectCardStatusIndicator', () => {
  describe('which statuses spin', () => {
    it('shows a 14px spinner while sessions run', () => {
      render(status('running'));

      expect(indicators().map(kindOf)).toEqual(['status-indicator spinner']);
      expect(rotors()).toHaveLength(1);
      expect(iconSize(rotors()[0])).toEqual(['14', '14']);
      expect(waves()).toHaveLength(0);
      expect(indicator().title).toBe('');
    });

    it('says what a background hold is waiting on', () => {
      render(status('backgroundHold'));

      expect(indicators().map(kindOf)).toEqual(['status-indicator spinner']);
      expect(rotors()).toHaveLength(1);
      expect(indicator().title).toBe('Waiting on background work');
    });

    it('spins through a transfer, with its title', () => {
      render(status('transferring'));

      expect(indicators().map(kindOf)).toEqual(['status-indicator spinner']);
      expect(rotors()).toHaveLength(1);
      expect(indicator().title).toBe('Transferring…');
    });

    it('spins while a run action builds', () => {
      render(status('runAction', 'building'));

      expect(indicators().map(kindOf)).toEqual(['status-indicator spinner']);
      expect(rotors()).toHaveLength(1);
      expect(waves()).toHaveLength(0);
    });

    it('shows the wave alone while a run action runs and nothing else does', () => {
      render(status('runAction', 'running'));

      expect(indicators().map(kindOf)).toEqual(['status-indicator wave']);
      expect(waves()).toHaveLength(1);
      expect(rotors()).toHaveLength(0);
    });

    it('shows the wave and the spinner while a run action and sessions both run', () => {
      render(status('running', 'running'));

      expect(indicators().map(kindOf)).toEqual(['status-indicator wave-spinner']);
      expect(waves()).toHaveLength(1);
      expect(rotors()).toHaveLength(1);
      expect(iconSize(rotors()[0])).toEqual(['14', '14']);
    });

    it.each(['idle', 'unread', 'disconnected', 'deleting'] as const)(
      'has no spinner when %s',
      (kind) => {
        render(status(kind));

        expect(rotors()).toHaveLength(0);
        expect(waves()).toHaveLength(0);
      }
    );
  });

  describe('pausing the spinner', () => {
    it('starts it once the card is in the viewport', () => {
      render(status('running'));
      expect(spinning()).toEqual([false]);

      intersect(true);

      expect(spinning()).toEqual([true]);
    });

    it('keeps the status node and starts no fade when the card scrolls out and back', () => {
      render(status('running'));
      intersect(true);
      const nodes = { indicator: indicator(), rotor: rotors()[0] };
      const fades = animations.length;

      intersect(false);
      expect(spinning()).toEqual([false]);
      intersect(true);
      expect(spinning()).toEqual([true]);

      expect(indicators()).toEqual([nodes.indicator]);
      expect(rotors()).toEqual([nodes.rotor]);
      expect(animations).toHaveLength(fades);
    });

    it('keeps the status node and starts no fade across a hidden document', () => {
      render(status('backgroundHold'));
      intersect(true);
      const nodes = { indicator: indicator(), rotor: rotors()[0] };
      const fades = animations.length;

      setDocumentVisibility('hidden');
      flushSync();
      expect(spinning()).toEqual([false]);
      setDocumentVisibility('visible');
      flushSync();
      expect(spinning()).toEqual([true]);

      expect(indicators()).toEqual([nodes.indicator]);
      expect(rotors()).toEqual([nodes.rotor]);
      expect(indicator().title).toBe('Waiting on background work');
      expect(animations).toHaveLength(fades);
    });

    it('keeps the status node and starts no fade while its layer is covered', () => {
      const harness = render(status('running', 'running'));
      intersect(true);
      const nodes = { indicator: indicator(), rotor: rotors()[0], wave: waves()[0] };
      const fades = animations.length;

      harness.setLayerActive(false);
      flushSync();
      expect(spinning()).toEqual([false]);
      // Still the busy status, to anything that reads it.
      expect(indicators().map(kindOf)).toEqual(['status-indicator wave-spinner']);

      harness.setLayerActive(true);
      flushSync();
      expect(spinning()).toEqual([true]);

      expect(indicators()).toEqual([nodes.indicator]);
      expect(rotors()).toEqual([nodes.rotor]);
      expect(waves()).toEqual([nodes.wave]);
      expect(animations).toHaveLength(fades);
    });
  });

  describe('status changes', () => {
    it('fades the spinner in when work starts', async () => {
      render(status('idle'));
      expect(indicators()).toHaveLength(0);

      await setStatus(status('running'));

      expect(indicators().map(kindOf)).toEqual(['status-indicator spinner']);
      // The fade is on the indicator; the spinner inside it is not animated
      // by anything but its own stylesheet.
      expect(animations.map((a) => a.element)).toEqual([indicator()]);
      // Paused until the observer has seen it, however far the fade has got.
      expect(spinning()).toEqual([false]);

      intersect(true);
      await finishFades();
      expect(spinning()).toEqual([true]);
      expect(indicators()).toHaveLength(1);
    });

    it('keeps the spinner mounted through its fade out, then lets go of the observer', async () => {
      render(status('running'));
      intersect(true);
      const node = indicator();

      await setStatus(status('idle'));

      // Fading out: still in the document, still turning.
      expect(indicators()).toEqual([node]);
      expect(spinning()).toEqual([true]);

      await finishFades();
      expect(indicators()).toHaveLength(0);
      expect(FakeIntersectionObserver.live).toHaveLength(0);
    });

    it('carries the same spinner on when work restarts before the fade out ends', async () => {
      render(status('running'));
      intersect(true);
      const nodes = { indicator: indicator(), rotor: rotors()[0] };

      await setStatus(status('idle'));
      await setStatus(status('running'));
      await finishFades();

      // One indicator, the one that was fading out, its spinner never
      // remounted — so the turn did not restart from zero.
      expect(indicators()).toEqual([nodes.indicator]);
      expect(rotors()).toEqual([nodes.rotor]);
      expect(spinning()).toEqual([true]);
    });

    it('keeps one spinner going from running to waiting on background work', async () => {
      render(status('running'));
      intersect(true);
      const nodes = { indicator: indicator(), rotor: rotors()[0] };
      const fades = animations.length;

      await setStatus(status('backgroundHold'));
      await finishFades();

      expect(indicators()).toEqual([nodes.indicator]);
      expect(rotors()).toEqual([nodes.rotor]);
      expect(spinning()).toEqual([true]);
      expect(indicator().title).toBe('Waiting on background work');
      expect(animations).toHaveLength(fades);
    });

    it('swaps the wave and spinner for the spinner alone when the run action ends', async () => {
      render(status('running', 'running'));
      intersect(true);
      const before = { indicator: indicator(), rotor: rotors()[0] };

      await setStatus(status('running'));

      // The two overlap while one fades out and the other in.
      expect(indicators().map(kindOf).sort()).toEqual([
        'status-indicator spinner',
        'status-indicator wave-spinner',
      ]);
      expect(rotors()).toHaveLength(2);

      intersect(true);
      await finishFades();

      expect(indicators().map(kindOf)).toEqual(['status-indicator spinner']);
      expect(indicator()).not.toBe(before.indicator);
      expect(rotors()).toHaveLength(1);
      expect(rotors()[0]).not.toBe(before.rotor);
      expect(spinning()).toEqual([true]);
      expect(waves()).toHaveLength(0);
    });

    it('ends with nothing mounted and nothing observed when the work completes', async () => {
      render(status('running', 'running'));
      intersect(true);

      await setStatus(status('running'));
      await setStatus(status('unread'));
      await finishFades();

      expect(indicators().map(kindOf)).toEqual(['status-indicator unread-dot']);
      expect(rotors()).toHaveLength(0);
      expect(waves()).toHaveLength(0);
      expect(FakeIntersectionObserver.live).toHaveLength(0);
    });
  });
});
