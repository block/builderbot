// Mounts the connector an indented branch card gets in the project's list,
// over the rails `stackRows` works out for a stack deeper than the list
// indents: one column per indent step, three at most, each drawn as the kind
// of rail it is. Which rail each row gets is `stackRows`'s
// (stackOrder.test.ts).
import { flushSync, mount, unmount } from 'svelte';
import { afterEach, describe, expect, it } from 'vitest';
import type { Branch, BranchStack } from '../../types';
import StackConnector from './StackConnector.svelte';
import { STACK_INDENT_CAP, branchesInStackOrder, stackRows, type StackRail } from './stackOrder';

type Row = Pick<Branch, 'id' | 'createdAt' | 'stack'>;

/** A chain six branches long: each is stacked on the one before it. */
const chain: Row[] = Array.from({ length: 6 }, (_, depth) => {
  const stack: BranchStack = {
    parentBranchId: depth === 0 ? null : `d${depth - 1}`,
    externalBase: null,
    depth,
    position: depth,
    cycle: false,
  };
  return { id: `d${depth}`, createdAt: depth + 1, stack };
});

function railsOf(id: string): StackRail[] {
  const row = stackRows(branchesInStackOrder(chain)).find((r) => r.branch.id === id);
  return row!.rails;
}

let component: ReturnType<typeof mount> | null = null;

function render(rails: StackRail[]) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(StackConnector, { target, props: { rails } });
  flushSync();
  const connector = target.querySelector<HTMLElement>('.stack-connector')!;
  return {
    connector,
    columns: [...connector.querySelectorAll<HTMLElement>('.rail')].map((el) => el.dataset.rail),
  };
}

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
});

describe('StackConnector', () => {
  it('draws one column per indent step, ending in the turn into the card', () => {
    expect(render(railsOf('d2')).columns).toEqual(['none', 'elbow']);
  });

  it('stops at three columns however deep the branch is in its stack', () => {
    const deepest = render(railsOf('d5'));
    expect(deepest.columns).toHaveLength(STACK_INDENT_CAP);
    expect(deepest.columns).toEqual(['none', 'none', 'elbow']);
  });

  it('is hidden from assistive technology: the base capsule says the relation', () => {
    expect(render(railsOf('d1')).connector.getAttribute('aria-hidden')).toBe('true');
  });
});
