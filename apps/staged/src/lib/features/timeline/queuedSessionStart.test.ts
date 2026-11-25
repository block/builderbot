import { describe, expect, it } from 'vitest';
import {
  canStartQueuedSessionNow,
  queuedCommitKind,
  type QueuedSessionKind,
} from './queuedSessionStart';

const allKinds: QueuedSessionKind[] = ['commit', 'note', 'review'];
const readOnlyKinds: QueuedSessionKind[] = ['note', 'review'];

const idle = {
  commitSessionRunning: false,
  gitActionRunning: false,
  worktreeOperationRunning: false,
  provisioning: false,
};

/** A reset-to-origin or discard sets both flags, as `BranchTimeline` derives them. */
const worktreeOperation = { gitActionRunning: true, worktreeOperationRunning: true };

describe('canStartQueuedSessionNow', () => {
  it('offers Start now for every kind on an idle branch', () => {
    for (const kind of allKinds) {
      expect(canStartQueuedSessionNow({ kind, ...idle })).toBe(true);
    }
  });

  it('offers Start now for notes and reviews while a commit session holds the worktree', () => {
    for (const kind of readOnlyKinds) {
      expect(canStartQueuedSessionNow({ kind, ...idle, commitSessionRunning: true })).toBe(true);
    }
  });

  it('withholds Start now for a commit while a commit session holds the worktree', () => {
    expect(canStartQueuedSessionNow({ kind: 'commit', ...idle, commitSessionRunning: true })).toBe(
      false
    );
  });

  it('offers Start now for notes and reviews while a push or pull is in flight', () => {
    for (const kind of readOnlyKinds) {
      expect(canStartQueuedSessionNow({ kind, ...idle, gitActionRunning: true })).toBe(true);
    }
  });

  it('withholds Start now for a commit while a push or pull is in flight', () => {
    expect(canStartQueuedSessionNow({ kind: 'commit', ...idle, gitActionRunning: true })).toBe(
      false
    );
  });

  it('offers Start now for notes and reviews while a push or pull runs beside a commit session', () => {
    for (const kind of readOnlyKinds) {
      expect(
        canStartQueuedSessionNow({
          kind,
          ...idle,
          commitSessionRunning: true,
          gitActionRunning: true,
        })
      ).toBe(true);
    }
  });

  it('withholds Start now for every kind while a reset-to-origin or discard is in flight', () => {
    for (const kind of allKinds) {
      expect(canStartQueuedSessionNow({ kind, ...idle, ...worktreeOperation })).toBe(false);
    }
  });

  it('withholds Start now for every kind while a reset-to-origin or discard runs beside a commit session', () => {
    for (const kind of allKinds) {
      expect(
        canStartQueuedSessionNow({
          kind,
          ...idle,
          ...worktreeOperation,
          commitSessionRunning: true,
        })
      ).toBe(false);
    }
  });

  it('withholds Start now for every kind while the branch is provisioning', () => {
    for (const kind of allKinds) {
      expect(canStartQueuedSessionNow({ kind, ...idle, provisioning: true })).toBe(false);
    }
  });
});

// An independent commit session that has yet to implement its change starts
// in a side worktree of its own. What is going on in the branch's worktree is
// no reason to withhold "Start now" from it; the cap on parallel sessions is.
describe('canStartQueuedSessionNow for an independent implementation', () => {
  const kind: QueuedSessionKind = 'independent-implement';

  it('is offered on an idle branch', () => {
    expect(canStartQueuedSessionNow({ kind, ...idle, parallelSlotFree: true })).toBe(true);
  });

  it('is offered beside a writer in the branch worktree', () => {
    expect(
      canStartQueuedSessionNow({
        kind,
        ...idle,
        commitSessionRunning: true,
        parallelSlotFree: true,
      })
    ).toBe(true);
    expect(
      canStartQueuedSessionNow({ kind, ...idle, gitActionRunning: true, parallelSlotFree: true })
    ).toBe(true);
  });

  it('is offered while a reset-to-origin or discard runs in the branch worktree', () => {
    expect(
      canStartQueuedSessionNow({ kind, ...idle, ...worktreeOperation, parallelSlotFree: true })
    ).toBe(true);
  });

  it('is withheld once the parallel slots are taken, however idle the branch', () => {
    expect(canStartQueuedSessionNow({ kind, ...idle, parallelSlotFree: false })).toBe(false);
    expect(
      canStartQueuedSessionNow({
        kind,
        ...idle,
        commitSessionRunning: true,
        parallelSlotFree: false,
      })
    ).toBe(false);
  });

  it('is withheld while the branch is provisioning', () => {
    expect(
      canStartQueuedSessionNow({ kind, ...idle, provisioning: true, parallelSlotFree: true })
    ).toBe(false);
  });

  it('is offered when the caller does not know the cap', () => {
    expect(canStartQueuedSessionNow({ kind, ...idle })).toBe(true);
  });

  it('does not let a free slot start a serial row past a writer', () => {
    expect(
      canStartQueuedSessionNow({
        kind: 'commit',
        ...idle,
        commitSessionRunning: true,
        parallelSlotFree: true,
      })
    ).toBe(false);
  });
});

describe('queuedCommitKind', () => {
  it('reads a queued row that has yet to implement as an independent implementation', () => {
    expect(queuedCommitKind('implementing')).toBe('independent-implement');
  });

  it('reads every other queued commit row as a commit waiting for the branch worktree', () => {
    // A session waiting to land is a writer like any serial commit session.
    expect(queuedCommitKind('awaiting_integration')).toBe('commit');
    expect(queuedCommitKind('integrating')).toBe('commit');
    expect(queuedCommitKind('integrated')).toBe('commit');
    expect(queuedCommitKind(null)).toBe('commit');
    expect(queuedCommitKind(undefined)).toBe('commit');
  });
});
