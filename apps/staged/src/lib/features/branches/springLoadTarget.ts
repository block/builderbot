/**
 * Svelte actions that register spring-load targets with the file-drag
 * service (dragDrop.ts): a drag carrying files that rests on a target opens
 * it. See shared/springLoad.ts for the timings and the rules.
 *
 * The hovered target carries `data-spring-loaded` ("on" or "off") while it
 * is highlighted; the component that owns the target paints it, with a
 * `:global([data-spring-loaded='on'])` rule since the attribute is not in
 * its markup.
 */

import type { ActionReturn } from 'svelte/action';
import type { SpringLoadTarget } from '../../shared/springLoad';
import { subscribeSpringLoad } from './dragDrop';

export type SpringLoadTargetOptions = {
  /** Opens the target as its click would. */
  open: () => void;
  /** The target is already open: it neither highlights nor opens. */
  active?: boolean;
  /** The control cannot be used right now. */
  disabled?: boolean;
};

let targetIds = 0;

/** The element is one spring-load target: a button, say. */
export function springLoadTarget(
  element: HTMLElement,
  options: SpringLoadTargetOptions
): ActionReturn<SpringLoadTargetOptions> {
  const key = `spring-load-target:${++targetIds}`;
  let current = options;
  const unsubscribe = subscribeSpringLoad({
    element,
    targetAt: () =>
      current.disabled
        ? null
        : { key, element, active: current.active, open: () => current.open() },
  });
  return {
    update(next) {
      current = next;
    },
    destroy: unsubscribe,
  };
}

/**
 * The element holds any number of spring-load targets, a list of rows, say.
 * `targetAt` resolves the one under the drag from the topmost element at its
 * point, typically with `closest`, and names it by a key that outlives the
 * element (a project id): rows re-sort and re-render under a drag.
 */
export function springLoadTargets(
  element: HTMLElement,
  targetAt: (hit: Element) => SpringLoadTarget | null
): ActionReturn<(hit: Element) => SpringLoadTarget | null> {
  let current = targetAt;
  const unsubscribe = subscribeSpringLoad({ element, targetAt: (hit) => current(hit) });
  return {
    update(next) {
      current = next;
    },
    destroy: unsubscribe,
  };
}
