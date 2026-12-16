import { describe, expect, it } from 'vitest';
import type { BranchStack, BranchStackGitState, StackParentCommits } from '../../types';
import { MERGES_LINEARISED, restackAction, stackChips, stackStaleNotice } from './stackFlags';

const root: BranchStack = {
  parentBranchId: null,
  externalBase: null,
  depth: 0,
  position: 0,
  cycle: false,
};
const stacked: BranchStack = { ...root, parentBranchId: 'api', depth: 1, position: 1 };

const clear: BranchStackGitState = {
  needsRestack: false,
  parentRewritten: false,
  containsMergedParent: false,
  parentCommits: null,
};

const mergedCommits: StackParentCommits = {
  tipSha: 'a'.repeat(40),
  count: 3,
  mergedPrNumber: 101,
  mergedBranchName: 'feat-auth-api',
};

const rewrittenCommits: StackParentCommits = {
  tipSha: 'b'.repeat(40),
  count: 1,
  mergedPrNumber: null,
  mergedBranchName: null,
};

const openParent = { prNumber: 101, prState: 'OPEN' };

function labels(...args: Parameters<typeof stackChips>): string[] {
  return stackChips(...args).map((chip) => chip.label);
}

describe('stackChips', () => {
  it('gives a root branch none', () => {
    expect(stackChips({ stack: root }, null, clear, 'main')).toEqual([]);
  });

  it('gives a stack that is in order none', () => {
    expect(stackChips({ stack: stacked }, openParent, clear, 'feat-auth-api')).toEqual([]);
  });

  it('gives none while the list and the git state are still to arrive', () => {
    expect(stackChips({}, null, undefined, 'main')).toEqual([]);
    expect(stackChips({ stack: stacked }, openParent, null, 'feat-auth-api')).toEqual([]);
  });

  it('says "behind parent" when the parent has commits the branch lacks', () => {
    const chips = stackChips(
      { stack: stacked },
      openParent,
      { ...clear, needsRestack: true },
      'feat-auth-api'
    );

    expect(chips).toEqual([
      {
        kind: 'behind-parent',
        label: 'behind parent',
        title:
          'feat-auth-api has commits this branch is not based on. Rebase this branch to take them in.',
      },
    ]);
  });

  // The chip sits beside the card's rebase controls. For a parent that only
  // gained commits those say "Rebase" (`restackAction` is null), Squash is
  // on and a conflict reads "Has conflicts", so a chip that said "needs
  // restack" named an action the card does not have.
  it('does not word a restack on a branch whose controls say Rebase', () => {
    const behind = { ...clear, needsRestack: true };

    expect(restackAction(behind, 'feat-auth-api')).toBeNull();
    const [chip] = stackChips({ stack: stacked }, openParent, behind, 'feat-auth-api');
    expect(chip.kind).toBe('behind-parent');
    expect(`${chip.label} ${chip.title}`).not.toMatch(/restack/i);
    expect(chip.title).toContain('Rebase');
  });

  it('says "parent rewritten" in place of "behind parent", with what the branch still has', () => {
    const chips = stackChips(
      { stack: stacked },
      openParent,
      { ...clear, needsRestack: true, parentRewritten: true, parentCommits: rewrittenCommits },
      'feat-auth-api'
    );

    expect(chips).toEqual([
      {
        kind: 'parent-rewritten',
        label: 'parent rewritten',
        title:
          'feat-auth-api was rewritten after this branch was started on it. This branch still has 1 commit it dropped.',
      },
    ]);
  });

  it('names the merged pull request whose commits the branch contains', () => {
    // GitHub retargeted the branch onto the parent's base, so it is a root.
    const chips = stackChips(
      { stack: root },
      null,
      { ...clear, containsMergedParent: true, parentCommits: mergedCommits },
      'main'
    );

    expect(chips).toEqual([
      {
        kind: 'contains-merged',
        label: 'contains merged #101',
        title: 'This branch still has 3 commits from feat-auth-api, which was merged as PR #101.',
      },
    ]);
  });

  it('puts the merged parent before a rewritten one', () => {
    const state = {
      needsRestack: true,
      parentRewritten: true,
      containsMergedParent: true,
      parentCommits: mergedCommits,
    };

    expect(labels({ stack: stacked }, openParent, state, 'feat-b')).toEqual([
      'contains merged #101',
    ]);
  });

  it('says "parent merged" while the branch is still based on a merged parent', () => {
    const chips = stackChips(
      { stack: stacked },
      { prNumber: 101, prState: 'MERGED' },
      clear,
      'feat-auth-api'
    );

    expect(chips).toEqual([
      {
        kind: 'parent-merged',
        label: 'parent merged',
        title: 'feat-auth-api (PR #101) has been merged. This branch is still based on it.',
      },
    ]);
  });

  it('offers to retarget onto the merged parent’s own base and restack', () => {
    const [chip] = stackChips(
      { stack: stacked },
      { prNumber: 101, prState: 'MERGED', baseBranch: 'origin/main' },
      clear,
      'feat-auth-api'
    );

    expect(chip).toEqual({
      kind: 'parent-merged',
      label: 'parent merged',
      title: 'feat-auth-api (PR #101) has been merged. This branch is still based on it.',
      action: {
        base: 'main',
        label: 'Retarget…',
        title:
          'feat-auth-api (PR #101) has been merged. This branch is still based on it. Retarget this branch to main and restack it.',
      },
    });
  });

  it('offers nothing when the parent’s base is unknown or is the parent itself', () => {
    for (const baseBranch of [undefined, '', 'origin/feat-auth-api', 'feat-auth-api']) {
      const [chip] = stackChips(
        { stack: stacked },
        { prNumber: 101, prState: 'MERGED', baseBranch },
        clear,
        'feat-auth-api'
      );
      expect(chip.label).toBe('parent merged');
      expect(chip.action).toBeUndefined();
    }
  });

  it('offers the action on "parent merged" alone', () => {
    const chips = stackChips(
      { stack: { ...stacked, cycle: true } },
      { prNumber: 101, prState: 'MERGED', baseBranch: 'origin/main' },
      { ...clear, needsRestack: true },
      'feat-auth-api'
    );

    expect(chips.map((chip) => [chip.kind, !!chip.action])).toEqual([
      ['cycle', false],
      ['parent-merged', true],
      ['behind-parent', false],
    ]);
  });

  it('does not say "parent merged" for a closed or open parent, or without the parent', () => {
    for (const prState of ['OPEN', 'CLOSED', null]) {
      expect(labels({ stack: stacked }, { prNumber: 101, prState }, clear, 'feat-a')).toEqual([]);
    }
    expect(labels({ stack: stacked }, null, clear, 'feat-a')).toEqual([]);
  });

  it('says "cycle" for a branch on a loop of bases, first', () => {
    const onLoop: BranchStack = { ...stacked, cycle: true };

    expect(labels({ stack: { ...root, cycle: true } }, null, clear, 'feat-b')).toEqual(['cycle']);
    expect(
      labels(
        { stack: onLoop },
        { prNumber: 7, prState: 'MERGED' },
        { ...clear, needsRestack: true },
        'feat-b'
      )
    ).toEqual(['cycle', 'parent merged', 'behind parent']);
  });
});

describe('stackStaleNotice', () => {
  it('is null for a branch that carries none of a parent', () => {
    expect(stackStaleNotice(null, 'main')).toBeNull();
    expect(stackStaleNotice(undefined, 'main')).toBeNull();
    expect(stackStaleNotice({ ...mergedCommits, count: 0 }, 'main')).toBeNull();
  });

  it('names the merged branch and its pull request', () => {
    expect(stackStaleNotice(mergedCommits, 'main')).toEqual({
      lead: 'Includes 3 commits from',
      source: 'feat-auth-api',
      tail: ' (merged as #101). Restack to remove them.',
    });
  });

  it('counts one commit in the singular', () => {
    expect(stackStaleNotice({ ...mergedCommits, count: 1 }, 'main')?.lead).toBe(
      'Includes 1 commit from'
    );
  });

  it('stands in for a merged branch with no name', () => {
    const notice = stackStaleNotice({ ...mergedCommits, mergedBranchName: null }, 'main');

    expect(notice?.source).toBe('a merged branch');
    expect(notice?.tail).toContain('(merged as #101)');
  });

  it("names the base for a rewritten parent's old commits", () => {
    expect(stackStaleNotice(rewrittenCommits, 'feat-auth-api')).toEqual({
      lead: 'Includes 1 commit from an earlier version of',
      source: 'feat-auth-api',
      tail: ', which was rewritten. Restack to remove them.',
    });
  });
});

describe('restackAction', () => {
  it('is null for a branch whose rebase is a plain one', () => {
    expect(restackAction(null, 'main')).toBeNull();
    expect(restackAction(undefined, 'main')).toBeNull();
    expect(restackAction(clear, 'main')).toBeNull();
    // A parent that only gained commits: the branch has nothing of it to
    // leave behind.
    expect(restackAction({ ...clear, needsRestack: true }, 'feat-auth-api')).toBeNull();
  });

  it("says what stays behind for a merged parent's commits, and holds the squash", () => {
    expect(
      restackAction({ ...clear, containsMergedParent: true, parentCommits: mergedCommits }, 'main')
    ).toEqual({
      title: `Restack onto main: rebase this branch's own commits and leave behind the 3 commits it has from feat-auth-api (merged as #101). ${MERGES_LINEARISED}`,
      squashBlockedReason:
        'Restack first. This branch has 3 commits from feat-auth-api (merged as #101), and a squash would fold them into its one commit.',
    });
  });

  it('stands in for a merged branch with no name', () => {
    const action = restackAction(
      {
        ...clear,
        containsMergedParent: true,
        parentCommits: { ...mergedCommits, mergedBranchName: null },
      },
      'main'
    );

    expect(action?.squashBlockedReason).toContain('from a branch (merged as #101)');
  });

  it("names the base for a rewritten parent's old commits", () => {
    const action = restackAction(
      { ...clear, needsRestack: true, parentRewritten: true, parentCommits: rewrittenCommits },
      'feat-auth-api'
    );

    expect(action?.title).toContain(
      'leave behind the 1 commit it has from an earlier version of feat-auth-api.'
    );
    expect(action?.squashBlockedReason).toBe(
      'Restack first. This branch has 1 commit from an earlier version of feat-auth-api, and a squash would fold them into its one commit.'
    );
  });

  it('still restacks when git gave a flag without the commits', () => {
    const action = restackAction({ ...clear, parentRewritten: true }, 'feat-auth-api');

    expect(action?.title).toContain('leave behind the commits it has from its parent.');
    expect(action?.squashBlockedReason).toBe(
      'Restack first. This branch has commits from its parent, and a squash would fold them into its one commit.'
    );
  });
});
