import { describe, expect, it } from 'vitest';
import {
  describeLinkAnywayBaseChange,
  describePrRejectionReason,
  linkAnywayTitle,
} from './prDetection';
import type { PrRejectionReason, RejectedPrCandidate } from '../../types';

function candidate(reasons: PrRejectionReason[], linkable: boolean): RejectedPrCandidate {
  return {
    prNumber: 12,
    prUrl: 'https://github.com/acme/widgets/pull/12',
    author: 'octocat',
    draft: false,
    reasons,
    linkable,
  };
}

describe('describePrRejectionReason', () => {
  it('explains a closed or merged PR', () => {
    expect(describePrRejectionReason({ kind: 'notOpen', state: 'merged' })).toBe(
      'It is merged; only an open pull request is linked.'
    );
  });

  it('names both the PR base and the branch base', () => {
    expect(
      describePrRejectionReason({ kind: 'wrongBase', expected: 'main', actual: 'develop' })
    ).toBe('It targets develop, but this branch is based on main.');
  });

  it('names the fork the head lives in', () => {
    expect(
      describePrRejectionReason({
        kind: 'wrongHeadRepo',
        expected: ['acme/widgets'],
        actual: 'fork-owner/widgets',
      })
    ).toBe('Its head branch lives in fork-owner/widgets, not acme/widgets.');
  });

  it('lists every acceptable head repository for a fork setup', () => {
    expect(
      describePrRejectionReason({
        kind: 'wrongHeadRepo',
        expected: ['acme/widgets', 'fork-owner/widgets'],
        actual: 'someone-else/widgets',
      })
    ).toBe(
      'Its head branch lives in someone-else/widgets, not acme/widgets or fork-owner/widgets.'
    );
  });

  it('handles a deleted head repository', () => {
    expect(
      describePrRejectionReason({ kind: 'wrongHeadRepo', expected: ['acme/widgets'], actual: null })
    ).toBe('Its head repository no longer exists (this branch pushes to acme/widgets).');
  });
});

describe('describeLinkAnywayBaseChange', () => {
  it('says linking moves the branch onto the base the PR targets', () => {
    expect(
      describeLinkAnywayBaseChange(
        candidate([{ kind: 'wrongBase', expected: 'main', actual: 'feat-a' }], true)
      )
    ).toBe("This PR targets feat-a. Linking it changes this branch's base to feat-a.");
  });

  it('says nothing for a PR that cannot be linked', () => {
    // A closed PR on another base has no "Link anyway" to explain.
    expect(
      describeLinkAnywayBaseChange(
        candidate(
          [
            { kind: 'notOpen', state: 'closed' },
            { kind: 'wrongBase', expected: 'main', actual: 'feat-a' },
          ],
          false
        )
      )
    ).toBeNull();
    expect(
      describeLinkAnywayBaseChange(
        candidate(
          [{ kind: 'wrongHeadRepo', expected: ['acme/widgets'], actual: 'fork/widgets' }],
          false
        )
      )
    ).toBeNull();
  });
});

describe('linkAnywayTitle', () => {
  it('names the PR and both bases', () => {
    expect(
      linkAnywayTitle(candidate([{ kind: 'wrongBase', expected: 'main', actual: 'feat-a' }], true))
    ).toBe("Link PR #12 and change this branch's base from main to feat-a.");
  });

  it('falls back to the link alone when no base differs', () => {
    expect(linkAnywayTitle(candidate([], true))).toBe('Link PR #12 to this branch.');
  });
});
