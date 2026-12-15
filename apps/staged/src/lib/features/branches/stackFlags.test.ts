import { describe, expect, it } from 'vitest';
import type { BranchStack, BranchStackGitState, StackParentCommits } from '../../types';
import { stackChips, stackStaleNotice } from './stackFlags';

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

  it('says "needs restack" when the parent has commits the branch lacks', () => {
    const chips = stackChips(
      { stack: stacked },
      openParent,
      { ...clear, needsRestack: true },
      'feat-auth-api'
    );

    expect(chips).toEqual([
      {
        kind: 'needs-restack',
        label: 'needs restack',
        title: 'feat-auth-api has commits this branch is not based on.',
      },
    ]);
  });

  it('says "parent rewritten" in place of "needs restack", with what the branch still has', () => {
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
    ).toEqual(['cycle', 'parent merged', 'needs restack']);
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
      tail: " (merged as #101). They stay in this branch's diff, commit list and pull request until it is restacked.",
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
      tail: ", which was rewritten. They stay in this branch's diff, commit list and pull request until it is restacked.",
    });
  });
});
