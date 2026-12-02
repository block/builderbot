import { describe, expect, it } from 'vitest';
import {
  canStartQueuedSessionNow,
  queuedCommitKind,
  startInParallelOffer,
  type QueuedSessionKind,
} from './queuedSessionStart';
import { parallelUnavailableReason } from '../sessions/parallelSession';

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

describe('startInParallelOffer', () => {
  const providers = [
    { id: 'claude', label: 'Claude Code', supportsIndependentSessions: true },
    { id: 'amp', label: 'Amp', supportsIndependentSessions: false },
  ];
  /** A serial commit session that has never started, on a branch that can take it. */
  const fresh = {
    independentPhase: null,
    pipelineKind: null,
    resumesConversation: false,
    provisioning: false,
    parallelSlotFree: true,
    remote: false,
    sessionProvider: 'claude',
    providers,
    providersLoaded: true,
  };
  const available = { unavailableReason: null };

  it('is offered on a queued serial commit session that has never started', () => {
    expect(startInParallelOffer(fresh)).toEqual(available);
    // The fields are left off the wire when unset.
    expect(
      startInParallelOffer({
        ...fresh,
        independentPhase: undefined,
        pipelineKind: undefined,
        resumesConversation: undefined,
      })
    ).toEqual(available);
  });

  it('is not on the row of a session that is independent already, in any phase', () => {
    for (const independentPhase of [
      'implementing',
      'awaiting_integration',
      'integrating',
      'integrated',
    ] as const) {
      expect(startInParallelOffer({ ...fresh, independentPhase })).toBeNull();
    }
  });

  it('is not on a queued rebase or squash, which is a commit row too', () => {
    for (const pipelineKind of ['rebase', 'squash', 'push', 'pull'] as const) {
      expect(startInParallelOffer({ ...fresh, pipelineKind })).toBeNull();
    }
  });

  it('is not on a session put back on the queue to resume its conversation', () => {
    expect(startInParallelOffer({ ...fresh, resumesConversation: true })).toBeNull();
  });

  it('is left out while the branch has no worktree yet, as Start now is', () => {
    expect(startInParallelOffer({ ...fresh, provisioning: true })).toBeNull();
    // Whatever else is true of the branch: nothing can start on it.
    expect(startInParallelOffer({ ...fresh, provisioning: true, remote: true })).toBeNull();
  });

  it('is left out while every parallel slot is taken, as for a queued implementation', () => {
    expect(startInParallelOffer({ ...fresh, parallelSlotFree: false })).toBeNull();
    expect(
      canStartQueuedSessionNow({
        kind: 'independent-implement',
        ...idle,
        parallelSlotFree: false,
      })
    ).toBe(false);
  });

  it("is disabled on a remote branch, with the composer switch's reason", () => {
    const offer = startInParallelOffer({ ...fresh, remote: true });
    expect(offer).toEqual({ unavailableReason: 'Not available on a remote branch.' });
    expect(offer?.unavailableReason).toBe(
      parallelUnavailableReason({
        remote: true,
        providerId: 'claude',
        providers,
        providersLoaded: true,
      })
    );
  });

  it('is disabled for an agent that cannot work in a second directory, naming it', () => {
    expect(startInParallelOffer({ ...fresh, sessionProvider: 'amp' })).toEqual({
      unavailableReason: 'Not available with Amp.',
    });
  });

  it('is disabled while the installed agents are still being looked for', () => {
    expect(startInParallelOffer({ ...fresh, providers: [], providersLoaded: false })).toEqual({
      unavailableReason: 'Looking for installed agents…',
    });
  });

  it('is disabled when no agent is installed for a session that names none', () => {
    expect(startInParallelOffer({ ...fresh, sessionProvider: null, providers: [] })).toEqual({
      unavailableReason: 'Not available: no installed agent was found.',
    });
  });

  it('judges a session that names no agent by the first one installed', () => {
    // What such a session runs on, and what the backend pins on it.
    expect(startInParallelOffer({ ...fresh, sessionProvider: null })).toEqual(available);
    expect(startInParallelOffer({ ...fresh, sessionProvider: undefined })).toEqual(available);
    expect(
      startInParallelOffer({
        ...fresh,
        sessionProvider: null,
        providers: [...providers].reverse(),
      })
    ).toEqual({ unavailableReason: 'Not available with Amp.' });
    // The session's own agent decides when it names one, wherever it is in the list.
    expect(startInParallelOffer({ ...fresh, providers: [...providers].reverse() })).toEqual(
      available
    );
  });

  it('says why the mode is unavailable even when the slots are also full', () => {
    // The lasting reason is the one worth reading: a slot coming free would
    // not make the action available.
    expect(startInParallelOffer({ ...fresh, remote: true, parallelSlotFree: false })).toEqual({
      unavailableReason: 'Not available on a remote branch.',
    });
  });
});
