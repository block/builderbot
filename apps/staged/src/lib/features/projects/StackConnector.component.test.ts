// Mounts the connector an indented branch card gets in the project's list,
// over the rails `stackRows` works out for a stack deeper than the list
// indents: one column per indent step, three at most (one where the list is
// narrow), each drawn as the kind of rail it is.
import { flushSync, mount, unmount } from 'svelte';
import { afterEach, describe, expect, it } from 'vitest';
import type { Branch, BranchStack } from '../../types';
import StackConnector from './StackConnector.svelte';
import {
  STACK_INDENT_CAP,
  STACK_INDENT_CAP_NARROW,
  branchesInStackOrder,
  stackRows,
  type StackRail,
} from './stackOrder';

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

function railsOf(id: string, maxIndent?: number): StackRail[] {
  const row = stackRows(branchesInStackOrder(chain), maxIndent).find((r) => r.branch.id === id);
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
    expect(render(railsOf('d1')).columns).toEqual(['elbow']);
  });

  it('draws the columns of the steps above the row before its own turn', () => {
    expect(render(railsOf('d2')).columns).toEqual(['none', 'elbow']);
  });

  it('stops at three columns however deep the branch is in its stack', () => {
    const deepest = render(railsOf('d5'));
    expect(deepest.columns).toHaveLength(STACK_INDENT_CAP);
    expect(deepest.columns).toEqual(['none', 'none', 'elbow']);
  });

  it('carries the third rail on through the rows that share it', () => {
    // d3 is at the cap and d4 is past it: both sit at the third step, on one
    // rail that runs to the last of them.
    expect(render(railsOf('d3')).columns).toEqual(['none', 'none', 'tee']);
    unmount(component!);
    expect(render(railsOf('d4')).columns).toEqual(['none', 'none', 'tee']);
  });

  it('draws one column where the list is narrow', () => {
    expect(render(railsOf('d5', STACK_INDENT_CAP_NARROW)).columns).toEqual(['elbow']);
    unmount(component!);
    expect(render(railsOf('d2', STACK_INDENT_CAP_NARROW)).columns).toEqual(['tee']);
  });

  it('is hidden from assistive technology: the base capsule says the relation', () => {
    expect(render(railsOf('d1')).connector.getAttribute('aria-hidden')).toBe('true');
  });
});
