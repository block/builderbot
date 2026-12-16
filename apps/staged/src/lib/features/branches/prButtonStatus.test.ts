import { describe, expect, it } from 'vitest';
import type { BranchStack } from '../../types';
import {
  NEEDS_RESTACK,
  prBlockedBy,
  prOffersRestack,
  prStatusActionTitle,
  prStatusText,
  type PrOffersRestackInput,
  type PrStatusFields,
} from './prButtonStatus';
import type { RestackAction, StackParent } from './stackFlags';

function pr(overrides: Partial<PrStatusFields> = {}): PrStatusFields {
  return {
    prNumber: 42,
    state: 'OPEN',
    draft: false,
    checks: null,
    reviewDecision: null,
    mergeable: null,
    ...overrides,
  };
}

// What `restackAction` gives for a branch that carries commits of its
// parent. Only its presence is read here.
const restack: RestackAction = {
  title: 'Restack onto main: rebase this branch',
  squashBlockedReason: 'Restack first.',
};

describe('prStatusText', () => {
  // The statuses a pull request had before stacks, which a restack does not
  // change: only a conflict is renamed.
  it.each<[string, Partial<PrStatusFields>, string | null]>([
    ['no pull request', { prNumber: null, mergeable: false }, null],
    ['merged', { state: 'MERGED', mergeable: false }, 'Merged'],
    ['closed', { state: 'CLOSED', mergeable: false }, 'Closed'],
    ['draft', { draft: true, mergeable: false }, 'Draft'],
    ['checks failing', { checks: 'FAILURE', mergeable: false }, 'Checks failing'],
    ['checks pending', { checks: 'PENDING', mergeable: false }, 'Checks pending'],
    [
      'changes requested',
      { reviewDecision: 'CHANGES_REQUESTED', mergeable: false },
      'Changes requested',
    ],
    ['approved', { reviewDecision: 'APPROVED', mergeable: true }, 'Approved'],
    ['checks passed', { checks: 'SUCCESS', mergeable: true }, 'Open'],
    ['nothing reported', {}, null],
  ])('%s reads the same with and without a restack', (_name, fields, expected) => {
    expect(prStatusText(pr(fields), null)).toBe(expected);
    expect(prStatusText(pr(fields), restack)).toBe(expected);
  });

  it('reads "Approved" for an approved pull request that conflicts, with nothing to restack', () => {
    expect(prStatusText(pr({ reviewDecision: 'APPROVED', mergeable: false }), null)).toBe(
      'Approved'
    );
  });

  // The label read "Approved" while the tooltip's first line read "Needs
  // restack" and the click opened the pull request.
  it('puts a needed restack ahead of "Approved", as the tooltip does', () => {
    const approved = pr({ reviewDecision: 'APPROVED', mergeable: false });

    expect(prStatusText(approved, restack)).toBe(NEEDS_RESTACK);
    expect(prStatusActionTitle(approved, restack)).toBe(NEEDS_RESTACK);
    expect(
      prOffersRestack({
        prState: 'created',
        pushState: 'idle',
        pushAction: 'none',
        statusText: prStatusText(approved, restack),
        canRestack: true,
      })
    ).toBe(true);
  });

  it('keeps the statuses ahead of a conflict ahead of a needed restack', () => {
    for (const fields of [
      { checks: 'FAILURE' },
      { checks: 'PENDING' },
      { reviewDecision: 'CHANGES_REQUESTED' },
    ]) {
      const blocked = pr({ ...fields, mergeable: false });
      expect(prStatusText(blocked, restack)).not.toBe(NEEDS_RESTACK);
      expect(prStatusActionTitle(blocked, restack)).toBe(prStatusText(blocked, restack));
    }
  });

  it('calls a conflict "Has conflicts" on a branch with nothing to restack', () => {
    expect(prStatusText(pr({ mergeable: false }), null)).toBe('Has conflicts');
    expect(prStatusText(pr({ mergeable: false, checks: 'SUCCESS' }), null)).toBe('Has conflicts');
  });

  it('calls a conflict "Needs restack" while the branch carries its parent\'s commits', () => {
    expect(prStatusText(pr({ mergeable: false }), restack)).toBe('Needs restack');
    expect(prStatusText(pr({ mergeable: false, checks: 'SUCCESS' }), restack)).toBe(NEEDS_RESTACK);
  });

  it('does not ask for a restack of a pull request that merges cleanly', () => {
    expect(prStatusText(pr({ mergeable: true, checks: 'SUCCESS' }), restack)).toBe('Open');
    expect(prStatusText(pr({ mergeable: null }), restack)).toBeNull();
  });
});

describe('prStatusActionTitle', () => {
  it.each<[Partial<PrStatusFields>, string]>([
    [{ state: 'MERGED' }, 'Merged'],
    [{ state: 'CLOSED' }, 'Closed'],
    [{ draft: true }, 'Draft'],
    [{ checks: 'FAILURE' }, 'Checks failing'],
    [{ checks: 'PENDING' }, 'Checks pending'],
    [{ reviewDecision: 'CHANGES_REQUESTED' }, 'Changes requested'],
    [{ reviewDecision: 'APPROVED' }, 'View PR #42'],
    [{ checks: 'SUCCESS' }, 'View PR #42'],
    [{ prNumber: null }, 'View PR'],
  ])('%o → %s, with and without a restack', (fields, expected) => {
    expect(prStatusActionTitle(pr(fields), null)).toBe(expected);
    expect(prStatusActionTitle(pr(fields), restack)).toBe(expected);
  });

  it('names a conflict by its cause', () => {
    expect(prStatusActionTitle(pr({ mergeable: false }), null)).toBe('Has conflicts');
    expect(prStatusActionTitle(pr({ mergeable: false }), restack)).toBe('Needs restack');
  });

  it('says what the label says about a conflict, whatever the review decided', () => {
    for (const reviewDecision of [null, 'APPROVED', 'CHANGES_REQUESTED']) {
      const conflicting = pr({ reviewDecision, mergeable: false });
      const label = prStatusText(conflicting, restack);
      // "Needs restack" is never on one and not the other.
      expect(prStatusActionTitle(conflicting, restack) === NEEDS_RESTACK).toBe(
        label === NEEDS_RESTACK
      );
    }
  });
});

describe('prOffersRestack', () => {
  function offers(overrides: Partial<PrOffersRestackInput> = {}): boolean {
    return prOffersRestack({
      prState: 'created',
      pushState: 'idle',
      pushAction: 'none',
      statusText: NEEDS_RESTACK,
      canRestack: true,
      ...overrides,
    });
  }

  it('offers the restack on a button that reads "Needs restack"', () => {
    expect(offers()).toBe(true);
    // A push that just finished leaves the button on its status.
    expect(offers({ pushState: 'done' })).toBe(true);
  });

  it.each<[string, Partial<PrOffersRestackInput>]>([
    ['another status', { statusText: 'Has conflicts' }],
    ['no status', { statusText: null }],
    ['a card that cannot start a rebase', { canRestack: false }],
    ['a push on offer', { pushAction: 'push' }],
    ['a force push on offer', { pushAction: 'forcePush' }],
    ['a queued push', { pushState: 'queued' }],
    ['a running push', { pushState: 'pushing' }],
    ['a failed push', { pushState: 'error' }],
    ['no pull request', { prState: 'idle' }],
    ['a pull request being created', { prState: 'creating' }],
  ])('leaves the click as it was for %s', (_name, overrides) => {
    expect(offers(overrides)).toBe(false);
  });
});

describe('prBlockedBy', () => {
  const stackedOn = (parentBranchId: string | null): BranchStack => ({
    parentBranchId,
    externalBase: null,
    depth: parentBranchId ? 1 : 0,
    position: 0,
    cycle: false,
  });
  const child = { prNumber: 102, stack: stackedOn('parent') };
  const parent: StackParent = { prNumber: 101, prState: 'OPEN', baseBranch: 'origin/main' };

  it('names the parent pull request while both are open', () => {
    expect(prBlockedBy(child, 'OPEN', parent, 'feat-a')).toEqual({
      prNumber: 101,
      label: 'Blocked by #101',
      title:
        'Blocked by #101: this pull request targets feat-a, so its changes reach main only after PR #101 is merged.',
    });
  });

  it('counts a pull request whose state has not been fetched yet', () => {
    expect(prBlockedBy(child, null, { ...parent, prState: null }, 'feat-a')?.label).toBe(
      'Blocked by #101'
    );
  });

  it("does without the parent's base when the list does not give it", () => {
    expect(prBlockedBy(child, 'OPEN', { prNumber: 101, prState: 'OPEN' }, 'feat-a')?.title).toBe(
      'Blocked by #101: this pull request targets feat-a, so it cannot land until PR #101 is merged.'
    );
  });

  it.each<[string, Parameters<typeof prBlockedBy>]>([
    ['a merged parent', [child, 'OPEN', { ...parent, prState: 'MERGED' }, 'feat-a']],
    ['a closed parent', [child, 'OPEN', { ...parent, prState: 'CLOSED' }, 'feat-a']],
    ['a parent with no pull request', [child, 'OPEN', { ...parent, prNumber: null }, 'feat-a']],
    ['a parent the list does not have', [child, 'OPEN', null, 'feat-a']],
    ['a branch with no pull request', [{ ...child, prNumber: null }, null, parent, 'feat-a']],
    ['a merged pull request', [child, 'MERGED', parent, 'feat-a']],
    ['a closed pull request', [child, 'CLOSED', parent, 'feat-a']],
    [
      'a branch stacked on nothing',
      [{ prNumber: 102, stack: stackedOn(null) }, 'OPEN', parent, 'main'],
    ],
    ['a branch with no stack link', [{ prNumber: 102 }, 'OPEN', parent, 'main']],
  ])('is nothing for %s', (_name, args) => {
    expect(prBlockedBy(...args)).toBeNull();
  });
});
