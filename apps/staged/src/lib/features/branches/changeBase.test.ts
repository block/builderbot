import { describe, expect, it } from 'vitest';
import {
  changeBaseCopy,
  changeBaseRefusal,
  retargetBeforePrReason,
  retargetedPrNumber,
} from './changeBase';

describe('retargetedPrNumber', () => {
  it('is the pull request while it may be open', () => {
    expect(retargetedPrNumber({ prNumber: 7, prState: 'OPEN' })).toBe(7);
    // Linked, and its state not fetched yet.
    expect(retargetedPrNumber({ prNumber: 7, prState: null })).toBe(7);
  });

  it('is none for a merged or closed pull request, or without one', () => {
    expect(retargetedPrNumber({ prNumber: 7, prState: 'MERGED' })).toBeNull();
    expect(retargetedPrNumber({ prNumber: 7, prState: 'closed' })).toBeNull();
    expect(retargetedPrNumber({ prNumber: null, prState: null })).toBeNull();
  });
});

describe('changeBaseRefusal', () => {
  it('takes another branch in either spelling', () => {
    expect(changeBaseRefusal('main', 'origin/feat-a')).toBeNull();
    expect(changeBaseRefusal(' origin/main ', 'feat-a')).toBeNull();
  });

  it('refuses a blank base', () => {
    for (const blank of ['', '   ', 'origin/']) {
      expect(changeBaseRefusal(blank, 'origin/feat-a')).toBe(
        'Enter the branch to base this branch on.'
      );
    }
  });

  it('refuses the base the branch already has, in either spelling', () => {
    for (const same of ['feat-a', 'origin/feat-a', ' feat-a ']) {
      expect(changeBaseRefusal(same, 'origin/feat-a')).toBe(
        "This branch is already based on 'feat-a'."
      );
    }
    expect(changeBaseRefusal('origin/main', 'main')).toBe(
      "This branch is already based on 'main'."
    );
  });
});

describe('changeBaseCopy', () => {
  it('says the pull request is retargeted first, and that nothing is rebased', () => {
    expect(changeBaseCopy('change', 7)).toEqual({
      title: 'Change Base',
      submit: 'Change Base',
      submitting: 'Changing...',
      consequences: [
        'PR #7 is retargeted on GitHub first. If GitHub refuses, the base is not changed.',
        'The branch is not rebased. Its diff and commit list are then read against the new base.',
      ],
    });
  });

  it('says only the base in Staged changes for a branch with no open pull request', () => {
    expect(changeBaseCopy('change', null).consequences[0]).toBe(
      'This branch has no open pull request, so only its base in Staged changes. Nothing is pushed.'
    );
  });

  it('promises the restack when the dialog is opened from a merged parent', () => {
    expect(changeBaseCopy('retarget-and-restack', 7)).toEqual({
      title: 'Retarget and Restack',
      submit: 'Retarget and Restack',
      submitting: 'Retargeting...',
      consequences: [
        'PR #7 is retargeted on GitHub first. If GitHub refuses, the base is not changed.',
        'Then the branch is restacked: its own commits are rebased onto the new base, and the commits it has from its merged parent are left behind.',
      ],
    });
  });

  it('does not promise a restack the branch cannot have right now', () => {
    expect(changeBaseCopy('retarget-and-restack', null, 'Branch has a detached HEAD')).toEqual({
      title: 'Change Base',
      submit: 'Change Base',
      submitting: 'Changing...',
      consequences: [
        'This branch has no open pull request, so only its base in Staged changes. Nothing is pushed.',
        'It cannot be restacked right now: Branch has a detached HEAD.',
      ],
    });
  });
});

describe('retargetBeforePrReason', () => {
  it('says why a pull request was not created, after what the chip says', () => {
    expect(
      retargetBeforePrReason('feat-a (PR #101) has been merged. This branch is still based on it.')
    ).toBe(
      'feat-a (PR #101) has been merged. This branch is still based on it. Retarget and restack it first, then create its pull request.'
    );
  });
});
