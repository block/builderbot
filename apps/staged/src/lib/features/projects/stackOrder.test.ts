import { describe, expect, it } from 'vitest';
import type { Branch, BranchStack } from '../../types';
import {
  STACK_INDENT_CAP,
  STACK_INDENT_CAP_NARROW,
  branchesInStackOrder,
  keepStackLinks,
  stackRows,
} from './stackOrder';

type Row = Pick<Branch, 'id' | 'createdAt' | 'stack'>;

function link(position: number, parentBranchId: string | null = null, depth = 0): BranchStack {
  return { parentBranchId, externalBase: null, depth, position, cycle: false };
}

function row(id: string, createdAt: number, stack?: BranchStack): Row {
  return { id, createdAt, stack };
}

const ids = (rows: readonly Row[]) => rows.map((r) => r.id);

/**
 * A project as the backend lists it, oldest first: two stacks and two
 * branches in none. `api` (created 2) has `ui` (4) and `docs` (7) on it and
 * `tests` (5) on `ui`; `solo-old` (1) and `solo-new` (6) stand alone;
 * `cache` (3) has `metrics` (8) on it. Positions are what `stack.rs` gives:
 * blocks newest first by their newest member, a parent before its children,
 * children oldest first.
 */
const project: Row[] = [
  row('solo-old', 1, link(7)),
  row('api', 2, link(2)),
  row('cache', 3, link(0)),
  row('ui', 4, link(3, 'api', 1)),
  row('tests', 5, link(4, 'ui', 2)),
  row('solo-new', 6, link(6)),
  row('docs', 7, link(5, 'api', 1)),
  row('metrics', 8, link(1, 'cache', 1)),
];

describe('branchesInStackOrder', () => {
  it('lists the branches by the position the backend gave them', () => {
    expect(ids(branchesInStackOrder(project))).toEqual([
      'cache',
      'metrics',
      'api',
      'ui',
      'tests',
      'docs',
      'solo-new',
      'solo-old',
    ]);
  });

  it('puts every child below its parent, however much newer the child is', () => {
    const order = ids(branchesInStackOrder(project));
    for (const branch of project) {
      const parent = branch.stack?.parentBranchId;
      if (parent) expect(order.indexOf(parent)).toBeLessThan(order.indexOf(branch.id));
    }
  });

  it('keeps a stack in one block, with no other branch inside it', () => {
    const order = ids(branchesInStackOrder(project));
    expect(order.slice(order.indexOf('api'), order.indexOf('api') + 4)).toEqual([
      'api',
      'ui',
      'tests',
      'docs',
    ]);
  });

  it('lists a project with no stacks newest first, as before', () => {
    // Without stacks the backend's positions are the branches newest first.
    const flat = [row('a', 1, link(2)), row('b', 2, link(1)), row('c', 3, link(0))];
    expect(ids(branchesInStackOrder(flat))).toEqual(['c', 'b', 'a']);
  });

  it('lists a list that carries no stack links newest first, then by id', () => {
    const unlinked = [row('b', 5), row('a', 5), row('old', 1), row('new', 9)];
    expect(ids(branchesInStackOrder(unlinked))).toEqual(['new', 'a', 'b', 'old']);
  });

  it('puts a row with no stack link first, above every block', () => {
    const inserted = row('just-added', 0);
    expect(ids(branchesInStackOrder([...project, inserted]))[0]).toBe('just-added');
    // Rows without a link run newest first among themselves.
    expect(ids(branchesInStackOrder([inserted, ...project, row('also-added', 9)]))).toEqual([
      'also-added',
      'just-added',
      'cache',
      'metrics',
      'api',
      'ui',
      'tests',
      'docs',
      'solo-new',
      'solo-old',
    ]);
  });

  it('does not depend on the order it is given the branches in, or change it', () => {
    const reversed = [...project].reverse();
    expect(ids(branchesInStackOrder(reversed))).toEqual(ids(branchesInStackOrder(project)));
    expect(ids(reversed)).toEqual(ids([...project].reverse()));
  });
});

describe('stackRows', () => {
  const rails = (rows: readonly Row[], maxIndent?: number) =>
    Object.fromEntries(
      stackRows(branchesInStackOrder(rows), maxIndent).map((r) => [r.branch.id, r.rails])
    );

  it('gives each row its parent and leaves a branch in no stack unindented', () => {
    const rows = stackRows(branchesInStackOrder(project));
    expect(rows.map((r) => [r.branch.id, r.parent?.id ?? null, r.rails.length])).toEqual([
      ['cache', null, 0],
      ['metrics', 'cache', 1],
      ['api', null, 0],
      ['ui', 'api', 1],
      ['tests', 'ui', 2],
      ['docs', 'api', 1],
      ['solo-new', null, 0],
      ['solo-old', null, 0],
    ]);
  });

  it('runs a rail from a parent to its last child, past the rows in between', () => {
    expect(rails(project)).toEqual({
      cache: [],
      metrics: ['elbow'],
      api: [],
      // `ui` is not the last child of `api`: its rail carries on to `docs`,
      // through the row of `tests`.
      ui: ['tee'],
      tests: ['through', 'elbow'],
      docs: ['elbow'],
      'solo-new': [],
      'solo-old': [],
    });
  });

  it('leaves the column of a finished rail empty', () => {
    // root → a → b, with nothing after `a` under the root.
    const chain = [
      row('root', 1, link(0)),
      row('a', 2, link(1, 'root', 1)),
      row('b', 3, link(2, 'a', 2)),
    ];
    expect(rails(chain)).toEqual({ root: [], a: ['elbow'], b: ['none', 'elbow'] });
  });

  const deep = [
    row('d0', 1, link(0)),
    row('d1', 2, link(1, 'd0', 1)),
    row('d2', 3, link(2, 'd1', 2)),
    row('d3', 4, link(3, 'd2', 3)),
    row('d4', 5, link(4, 'd3', 4)),
    row('d5', 6, link(5, 'd4', 5)),
    row('other', 0, link(6)),
  ];

  it('indents three steps at most; deeper rows share the third rail', () => {
    expect(STACK_INDENT_CAP).toBe(3);
    expect(rails(deep)).toEqual({
      d0: [],
      d1: ['elbow'],
      d2: ['none', 'elbow'],
      d3: ['none', 'none', 'tee'],
      d4: ['none', 'none', 'tee'],
      d5: ['none', 'none', 'elbow'],
      other: [],
    });
  });

  it('indents one step where the list is narrow', () => {
    expect(STACK_INDENT_CAP_NARROW).toBe(1);
    expect(rails(deep, STACK_INDENT_CAP_NARROW)).toEqual({
      d0: [],
      d1: ['tee'],
      d2: ['tee'],
      d3: ['tee'],
      d4: ['tee'],
      d5: ['elbow'],
      other: [],
    });
    // The capped rail still stops at the end of its own stack.
    expect(rails(project, STACK_INDENT_CAP_NARROW)).toMatchObject({
      ui: ['tee'],
      tests: ['tee'],
      docs: ['elbow'],
      'solo-new': [],
    });
  });

  it('draws nothing with no indent allowed', () => {
    expect(Object.values(rails(project, 0)).every((r) => r.length === 0)).toBe(true);
  });

  it('does not indent a row whose parent the list lacks', () => {
    // The parent was dropped from the list by a delete; the children's links
    // still name it until the list is read again.
    const orphaned = project.filter((b) => b.id !== 'api');
    const rows = stackRows(branchesInStackOrder(orphaned));
    expect(rows.map((r) => [r.branch.id, r.parent?.id ?? null, r.rails])).toEqual([
      ['cache', null, []],
      ['metrics', 'cache', ['elbow']],
      ['ui', null, []],
      ['tests', 'ui', ['elbow']],
      ['docs', null, []],
      ['solo-new', null, []],
      ['solo-old', null, []],
    ]);
  });

  it('does not indent a row under a parent that is listed somewhere else', () => {
    // `api` lost its link and sorts first, away from its block: `solo-top`
    // is the row above `ui` now, and no connector may lead to it.
    const split = [
      row('api', 2),
      row('solo-top', 9, link(0)),
      row('ui', 4, link(1, 'api', 1)),
      row('tests', 5, link(2, 'ui', 2)),
    ];
    const rows = stackRows(branchesInStackOrder(split));
    expect(rows.map((r) => [r.branch.id, r.parent?.id ?? null, r.rails])).toEqual([
      ['api', null, []],
      ['solo-top', null, []],
      // `ui` still knows its parent, for the capsule, but is not drawn under
      // the card above it. Its own child is.
      ['ui', 'api', []],
      ['tests', 'ui', ['elbow']],
    ]);
  });
});

describe('keepStackLinks', () => {
  const shown = [row('a', 1, link(1)), row('b', 2, link(0, 'a', 1))];

  it('gives a branch that came without a link the one the list shown has', () => {
    const renamed = { ...row('b', 2), branchName: 'renamed' };
    const next = keepStackLinks(shown, [shown[0], renamed]);

    expect(next[0]).toBe(shown[0]);
    expect(next[1]).toEqual({ ...renamed, stack: shown[1].stack });
    // The branch as the command returned it is not written to.
    expect(renamed.stack).toBeUndefined();
  });

  it('returns the list it was given when every branch has a link', () => {
    const next = [shown[0], { ...shown[1], stack: link(5) }];
    expect(keepStackLinks(shown, next)).toBe(next);
  });

  it('returns the list it was given when there is no link to keep', () => {
    const next = [shown[0], row('new', 3)];
    expect(keepStackLinks(shown, next)).toBe(next);
    expect(keepStackLinks([], [row('a', 1)])).toEqual([row('a', 1)]);
  });

  it('never replaces a link the incoming branch carries', () => {
    const moved = row('b', 2, link(0));
    expect(keepStackLinks(shown, [row('a', 1), moved])[1]).toBe(moved);
  });
});
