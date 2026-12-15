import { describe, expect, it } from 'vitest';
import { BASE_CHANGE_FROM_GITHUB, describeBranchBaseChange } from './branchBaseChange';
import type { BranchBaseChangedEvent } from '../../types';

function baseChange(overrides: Partial<BranchBaseChangedEvent> = {}): BranchBaseChangedEvent {
  return {
    branchId: 'branch-b',
    prNumber: 12,
    from: 'feat-a',
    to: 'main',
    source: BASE_CHANGE_FROM_GITHUB,
    ...overrides,
  };
}

describe('describeBranchBaseChange', () => {
  it('says which pull request moved, where to, and what the branch was based on', () => {
    expect(describeBranchBaseChange(baseChange(), 'feat-b')).toEqual({
      title: 'PR #12 now targets main',
      description: 'feat-b was based on feat-a. Its base changed to main to match GitHub.',
    });
  });

  it('names a base with a slash in it as GitHub does', () => {
    const notice = describeBranchBaseChange(
      baseChange({ from: 'feature/login', to: 'release/2.0' }),
      'feature/login-form'
    );

    expect(notice?.title).toBe('PR #12 now targets release/2.0');
    expect(notice?.description).toBe(
      'feature/login-form was based on feature/login. Its base changed to release/2.0 to match GitHub.'
    );
  });

  it('still reads as a sentence for a branch whose list is not loaded', () => {
    expect(describeBranchBaseChange(baseChange(), null)?.description).toBe(
      'The branch was based on feat-a. Its base changed to main to match GitHub.'
    );
  });

  it('says nothing for a change GitHub did not make', () => {
    // Nothing sends another source today. A change the user makes in Staged
    // would be one they asked for, and "to match GitHub" would be untrue.
    expect(describeBranchBaseChange(baseChange({ source: 'user' }), 'feat-b')).toBeNull();
  });
});
