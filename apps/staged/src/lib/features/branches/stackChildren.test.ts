import { describe, expect, it } from 'vitest';
import type { Branch, BranchStack } from '../../types';
import {
  deletedParentCopy,
  deletedParentImpact,
  stackChildren,
  stackDescendants,
  stackParentOf,
  type ChildRetargetOutcome,
} from './stackChildren';

type TestBranch = Pick<
  Branch,
  'id' | 'branchName' | 'baseBranch' | 'prNumber' | 'prState' | 'createdAt' | 'stack'
>;

function link(parentBranchId: string | null, position: number, depth = 0): BranchStack {
  return { parentBranchId, externalBase: null, depth, position, cycle: false };
}

function branch(
  id: string,
  parentBranchId: string | null,
  position: number,
  overrides: Partial<TestBranch> = {}
): TestBranch {
  return {
    id,
    branchName: id,
    baseBranch: parentBranchId ? `origin/${parentBranchId}` : 'origin/main',
    prNumber: null,
    prState: null,
    createdAt: position,
    stack: link(parentBranchId, position),
    ...overrides,
  };
}

// main ← a ← b ← d
//          ← c
// main ← solo
const a = branch('a', null, 0);
const b = branch('b', 'a', 1);
const d = branch('d', 'b', 2);
const c = branch('c', 'a', 3);
const solo = branch('solo', null, 4);
// Listed out of order, as the store may list them.
const project = [solo, d, c, a, b];

const ids = (branches: { id: string }[]) => branches.map((each) => each.id);

describe('stackChildren', () => {
  it('is the branches stacked directly on a branch, in the list order', () => {
    expect(ids(stackChildren(a, project))).toEqual(['b', 'c']);
    expect(ids(stackChildren(b, project))).toEqual(['d']);
  });

  it('is empty for a branch nothing is stacked on', () => {
    expect(stackChildren(d, project)).toEqual([]);
    expect(stackChildren(solo, project)).toEqual([]);
  });

  it('is empty for a list that carries no stack links', () => {
    const bare = project.map((each) => ({ ...each, stack: undefined }));
    expect(stackChildren(a, bare)).toEqual([]);
  });
});

describe('stackDescendants', () => {
  it('is every branch stacked on a branch at any depth, parents first', () => {
    expect(ids(stackDescendants(a, project))).toEqual(['b', 'd', 'c']);
    expect(ids(stackDescendants(b, project))).toEqual(['d']);
    expect(stackDescendants(c, project)).toEqual([]);
  });

  it('leaves out the branches under it and the branches of other stacks', () => {
    expect(ids(stackDescendants(b, project))).not.toContain('a');
    expect(ids(stackDescendants(a, project))).not.toContain('solo');
  });

  it('ends on links that lead back to the branch, and never lists the branch', () => {
    // The backend drops one edge of a loop. A list that kept both is still
    // walked once.
    const x = branch('x', 'y', 0);
    const y = branch('y', 'x', 1);
    expect(ids(stackDescendants(x, [x, y]))).toEqual(['y']);
    const self = branch('self', 'self', 0);
    expect(stackDescendants(self, [self])).toEqual([]);
    expect(stackChildren(self, [self])).toEqual([]);
  });
});

describe('stackParentOf', () => {
  it('is the project branch a branch is stacked on', () => {
    expect(stackParentOf(d, project)?.id).toBe('b');
    expect(stackParentOf(b, project)?.id).toBe('a');
  });

  it('is null for a root and for a parent the list does not have', () => {
    expect(stackParentOf(a, project)).toBeNull();
    expect(stackParentOf(d, [d, c])).toBeNull();
  });

  it("reads the link off the list's row when the branch came without one", () => {
    expect(stackParentOf({ id: 'd' }, project)?.id).toBe('b');
  });
});

describe('deletedParentImpact', () => {
  it('is null for a branch nothing is stacked on', () => {
    expect(deletedParentImpact(d, project)).toBeNull();
    expect(deletedParentImpact(solo, project)).toBeNull();
  });

  it('lists the branches stacked directly on it, with their pull requests', () => {
    const withPr = { ...b, prNumber: 102 };
    expect(deletedParentImpact(a, [solo, d, c, a, withPr])).toEqual({
      children: [
        { id: 'b', branchName: 'b', prNumber: 102 },
        { id: 'c', branchName: 'c', prNumber: null },
      ],
      baseName: 'a',
      retarget: null,
    });
  });

  it("names the base by the children's base, not the branch's name in the project", () => {
    // A de-duplicated checkout: `feature-x-2` here, `feature-x` on origin.
    const parent = branch('p', null, 0, { branchName: 'feature-x-2' });
    const child = branch('k', 'p', 1, { baseBranch: 'origin/feature-x' });
    expect(deletedParentImpact(parent, [parent, child])?.baseName).toBe('feature-x');
  });

  it('offers a retarget onto its own base once its pull request is merged', () => {
    const merged = { ...a, prNumber: 101, prState: 'MERGED' };
    expect(deletedParentImpact(merged, [merged, b, c])?.retarget).toEqual({
      base: 'main',
      mergedPrNumber: 101,
    });
    // A branch in the middle of a stack sends its children one level down.
    const mergedMiddle = { ...b, prNumber: 102, prState: 'merged' };
    expect(deletedParentImpact(mergedMiddle, [a, mergedMiddle, d])?.retarget?.base).toBe('a');
  });

  it('offers none for an open, closed or missing pull request', () => {
    for (const prState of ['OPEN', 'CLOSED', null]) {
      const parent = { ...a, prNumber: prState ? 101 : null, prState };
      expect(deletedParentImpact(parent, [parent, b])?.retarget).toBeNull();
    }
  });

  it('offers none when its own base is the base its children already have', () => {
    const looped = { ...a, baseBranch: 'origin/a', prNumber: 101, prState: 'MERGED' };
    expect(deletedParentImpact(looped, [looped, b])?.retarget).toBeNull();
  });
});

describe('deletedParentCopy', () => {
  const one = deletedParentImpact(a, [a, b])!;
  const two = deletedParentImpact(a, project)!;
  const merged = { ...a, prNumber: 101, prState: 'MERGED' };
  const oneMerged = deletedParentImpact(merged, [merged, b])!;
  const twoMerged = deletedParentImpact(merged, [merged, b, c])!;
  const ok: ChildRetargetOutcome = { ok: true };
  const refused: ChildRetargetOutcome = { ok: false, error: 'GitHub said no' };

  it('says the stacked branches stay based on a branch the project loses', () => {
    expect(deletedParentCopy(one)).toEqual({
      heading: '1 branch is stacked on this branch:',
      consequences: ['It stays based on a, which will no longer be in this project.'],
      hint: null,
      retargetLabel: null,
    });
    expect(deletedParentCopy(two)).toMatchObject({
      heading: '2 branches are stacked on this branch:',
      consequences: ['They stay based on a, which will no longer be in this project.'],
      retargetLabel: null,
    });
  });

  it('offers the retarget for a merged branch, and says what is left otherwise', () => {
    expect(deletedParentCopy(oneMerged)).toEqual({
      heading: '1 branch is stacked on this branch:',
      consequences: [
        "This branch's pull request (#101) is merged, so it can be retargeted to main first. Left as it is, it stays based on a, which will no longer be in this project.",
      ],
      hint: 'Retargeting changes the base to main in Staged, after it retargets an open pull request on GitHub. Nothing is rebased.',
      retargetLabel: 'Retarget to main',
    });
    expect(deletedParentCopy(twoMerged).consequences).toEqual([
      "This branch's pull request (#101) is merged, so they can be retargeted to main first. Left as they are, they stay based on a, which will no longer be in this project.",
    ]);
  });

  it('keeps the offer while a retarget is under way and has refused nothing', () => {
    const midway = deletedParentCopy(twoMerged, new Map<string, ChildRetargetOutcome>([['b', ok]]));
    expect(midway).toEqual(deletedParentCopy(twoMerged));
  });

  it('says to restack before the delete once they are retargeted', () => {
    expect(
      deletedParentCopy(oneMerged, new Map<string, ChildRetargetOutcome>([['b', ok]]))
    ).toEqual({
      heading: '1 branch is stacked on this branch:',
      consequences: [
        'It is now based on main. A card that then shows "contains merged #101" still has this branch\'s commits. Restack it before deleting this branch: the restack finds those commits from this branch\'s merged pull request.',
      ],
      hint: null,
      retargetLabel: null,
    });
    const both = deletedParentCopy(
      twoMerged,
      new Map<string, ChildRetargetOutcome>([
        ['b', ok],
        ['c', ok],
      ])
    );
    expect(both.consequences).toHaveLength(1);
    expect(both.consequences[0]).toMatch(/^They are now based on main\. /);
    expect(both.retargetLabel).toBeNull();
  });

  it('offers a retry for the ones the app refused', () => {
    expect(
      deletedParentCopy(oneMerged, new Map<string, ChildRetargetOutcome>([['b', refused]]))
    ).toMatchObject({
      consequences: [
        'It could not be retargeted. It stays based on a, which will no longer be in this project.',
      ],
      hint: null,
      retargetLabel: 'Retry',
    });
    const mixed = deletedParentCopy(
      twoMerged,
      new Map<string, ChildRetargetOutcome>([
        ['b', ok],
        ['c', refused],
      ])
    );
    expect(mixed.consequences).toEqual([
      '1 of 2 could not be retargeted. It stays based on a, which will no longer be in this project.',
      expect.stringMatching(
        /^1 is now based on main\. A card that then shows "contains merged #101"/
      ),
    ]);
    expect(mixed.retargetLabel).toBe('Retry');
  });
});
