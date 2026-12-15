import { describe, expect, it, vi } from 'vitest';
import type { BranchGitState } from '../../types';
import {
  classifyCompletedPushSession,
  classifyPipelinePushCompletion,
  classifyPolledSession,
  createPollFailureTracker,
  createQueuedSessionCanceller,
  divergedPushTargetRef,
  headerBranchLabel,
  headerBranchTitle,
  pushTargetBranchName,
  pushTargetRef,
  renamePushTargetRef,
  extractPrNumber,
  extractPrUrl,
  countGitActionsInFlight,
  isGitActionInFlight,
  isImageAttachmentFile,
  isImageFile,
  isMaybeTextFile,
  isPushRejectedNonFastForward,
  MAX_CONSECUTIVE_POLL_FAILURES,
  stackBaseCapsule,
} from './branchCardHelpers';
import type { BranchStack, PipelineExecution } from '../../types';

describe('extractPrUrl', () => {
  it('returns the canonical GitHub PR URL from a PR_URL marker', () => {
    expect(
      extractPrUrl([
        {
          role: 'assistant',
          content: 'PR_URL: https://github.com/block/builderbot/pull/123?expand=1',
        },
      ])
    ).toBe('https://github.com/block/builderbot/pull/123');
  });

  it('ignores placeholder PR_URL markers that do not contain a real PR number', () => {
    expect(
      extractPrUrl([
        {
          role: 'assistant',
          content: 'Return the required line exactly like this: PR_URL: https://github.com/...',
        },
      ])
    ).toBeNull();
  });

  it('strips surrounding markdown punctuation from fallback URL matches', () => {
    expect(
      extractPrUrl([
        {
          role: 'assistant',
          content: 'Created it successfully: <https://github.com/block/builderbot/pull/456>.',
        },
      ])
    ).toBe('https://github.com/block/builderbot/pull/456');
  });
});

describe('extractPrNumber', () => {
  it('reads the PR number from a canonical URL', () => {
    expect(extractPrNumber('https://github.com/block/builderbot/pull/456')).toBe(456);
  });
});

describe('file type helpers', () => {
  it('recognizes backend-supported image extensions', () => {
    for (const extension of ['png', 'jpg', 'jpeg', 'gif', 'webp']) {
      const filePath = `/tmp/image.${extension}`;

      expect(isImageFile(filePath)).toBe(true);
      expect(isImageAttachmentFile(filePath)).toBe(true);
      expect(isMaybeTextFile(filePath)).toBe(false);
    }
  });

  it('attaches PDFs through the image store rather than reading them as text', () => {
    for (const filePath of ['/tmp/report.pdf', '/tmp/Scan.PDF']) {
      expect(isImageFile(filePath)).toBe(false);
      expect(isImageAttachmentFile(filePath)).toBe(true);
      expect(isMaybeTextFile(filePath)).toBe(false);
    }
  });

  it('treats unsupported image formats as maybe-text files', () => {
    for (const extension of ['svg', 'bmp', 'tiff', 'ico', 'heic', 'avif']) {
      const filePath = `/tmp/image.${extension}`;

      expect(isImageFile(filePath)).toBe(false);
      expect(isImageAttachmentFile(filePath)).toBe(false);
      expect(isMaybeTextFile(filePath)).toBe(true);
    }
  });
});

describe('isPushRejectedNonFastForward', () => {
  it('recognizes the legacy assistant marker', () => {
    expect(
      isPushRejectedNonFastForward([
        {
          role: 'assistant',
          content: 'PUSH_REJECTED: NON_FAST_FORWARD',
        },
      ])
    ).toBe(true);
  });

  it('recognizes git non-fast-forward output from tool results', () => {
    expect(
      isPushRejectedNonFastForward([
        {
          role: 'tool_result',
          content: '! [rejected] feature -> feature (non-fast-forward)',
        },
      ])
    ).toBe(true);
  });

  it('ignores user prompt text that mentions non-fast-forward pushes', () => {
    expect(
      isPushRejectedNonFastForward([
        {
          role: 'user',
          content: 'If this push is non-fast-forward, do not force push.',
        },
      ])
    ).toBe(false);
  });
});

describe('classifyPipelinePushCompletion', () => {
  function pipeline(overrides: Partial<PipelineExecution> = {}): PipelineExecution {
    return {
      completedWithoutAi: false,
      currentStep: 0,
      steps: [],
      ...overrides,
    };
  }

  it('classifies a failed pipeline push with non-fast-forward output as rejected', () => {
    expect(
      classifyPipelinePushCompletion(
        pipeline({
          steps: [
            {
              label: 'Push',
              stepType: 'command',
              status: 'failed',
              output: '! [rejected] feature -> feature (non-fast-forward)',
              error: null,
              startedAt: 1,
              completedAt: 2,
            },
          ],
        })
      )
    ).toBe('rejected_non_fast_forward');
  });

  it('classifies a pipeline that completed without AI as succeeded', () => {
    expect(
      classifyPipelinePushCompletion(
        pipeline({
          completedWithoutAi: true,
          steps: [
            {
              label: 'Push',
              stepType: 'command',
              status: 'succeeded',
              output: 'To github.com:block/builderbot.git',
              error: null,
              startedAt: 1,
              completedAt: 2,
            },
          ],
        })
      )
    ).toBe('succeeded');
  });

  it('treats non-fast-forward as succeeded when AI handled recovery', () => {
    // A force-push with --force-with-lease can fail with output containing
    // "non-fast-forward" on some git server implementations. If AI ran after
    // the failure and the session completed, the push was handled successfully.
    expect(
      classifyPipelinePushCompletion(
        pipeline({
          steps: [
            {
              label: 'Push',
              stepType: 'command',
              status: 'failed',
              output: '! [rejected] feature -> feature (non-fast-forward)',
              error: null,
              startedAt: 1,
              completedAt: 2,
            },
          ],
        }),
        [
          {
            role: 'assistant',
            content: 'The force push failed because the remote ref moved. Retrying...',
          },
        ]
      )
    ).toBe('succeeded');
  });

  it('falls back to messages for AI handoff sessions', () => {
    expect(
      classifyCompletedPushSession(
        pipeline({
          steps: [
            {
              label: 'Push',
              stepType: 'command',
              status: 'failed',
              output: 'pre-push hook failed',
              error: 'Command failed with exit code 1',
              startedAt: 1,
              completedAt: 2,
            },
          ],
        }),
        [
          {
            role: 'assistant',
            content: 'Fixed the hook failure and pushed successfully.',
          },
        ]
      )
    ).toBe('succeeded');
  });
});

describe('isGitActionInFlight', () => {
  it('reports a push or pull that is running or waiting on the branch queue', () => {
    expect(isGitActionInFlight({ push: { state: 'pushing' } })).toBe(true);
    expect(isGitActionInFlight({ push: { state: 'queued' } })).toBe(true);
    expect(isGitActionInFlight({ pull: { state: 'pulling' } })).toBe(true);
    expect(isGitActionInFlight({ pull: { state: 'queued' } })).toBe(true);
    expect(isGitActionInFlight({ immediatePull: true })).toBe(true);
  });

  it('ignores finished push state, which no longer blocks anything', () => {
    expect(isGitActionInFlight({ push: { state: 'done' } })).toBe(false);
    expect(isGitActionInFlight({ push: { state: 'error' } })).toBe(false);
    expect(isGitActionInFlight({ push: { state: 'idle' } })).toBe(false);
  });

  it('reports an idle branch when neither store has an entry', () => {
    expect(isGitActionInFlight({})).toBe(false);
    expect(isGitActionInFlight({ push: null, pull: null, immediatePull: false })).toBe(false);
  });
});

describe('countGitActionsInFlight', () => {
  it('counts a push and a pull separately, and an immediate pull as the pull', () => {
    expect(countGitActionsInFlight({ push: { state: 'pushing' } })).toBe(1);
    expect(countGitActionsInFlight({ pull: { state: 'queued' } })).toBe(1);
    expect(countGitActionsInFlight({ immediatePull: true })).toBe(1);
    expect(countGitActionsInFlight({ push: { state: 'queued' }, pull: { state: 'pulling' } })).toBe(
      2
    );
    // An inline pull and its store entry are one action, not two.
    expect(countGitActionsInFlight({ pull: { state: 'pulling' }, immediatePull: true })).toBe(1);
  });

  it('counts nothing for finished or absent state', () => {
    expect(countGitActionsInFlight({})).toBe(0);
    expect(countGitActionsInFlight({ push: { state: 'done' }, pull: null })).toBe(0);
  });
});

describe('createPollFailureTracker', () => {
  it('tolerates failures until the budget is exhausted', () => {
    const tracker = createPollFailureTracker(3);
    expect(tracker.recordFailure()).toBe(false);
    expect(tracker.recordFailure()).toBe(false);
    expect(tracker.recordFailure()).toBe(true);
  });

  it('resets the count on a success, so intermittent failures never give up', () => {
    const tracker = createPollFailureTracker(3);
    for (let attempt = 0; attempt < 10; attempt += 1) {
      expect(tracker.recordFailure()).toBe(false);
      expect(tracker.recordFailure()).toBe(false);
      tracker.recordSuccess();
    }
  });

  it('honors a custom failure budget', () => {
    expect(createPollFailureTracker(1).recordFailure()).toBe(true);

    const patient = createPollFailureTracker(5);
    expect([1, 2, 3, 4].map(() => patient.recordFailure())).toEqual([false, false, false, false]);
    expect(patient.recordFailure()).toBe(true);
  });

  it('defaults to the shared consecutive-failure budget', () => {
    const tracker = createPollFailureTracker();
    for (let attempt = 1; attempt < MAX_CONSECUTIVE_POLL_FAILURES; attempt += 1) {
      expect(tracker.recordFailure()).toBe(false);
    }
    expect(tracker.recordFailure()).toBe(true);
  });
});

describe('classifyPolledSession', () => {
  it('treats a missing session as gone, so the poller drops its store entry', () => {
    expect(classifyPolledSession(null)).toBe('gone');
    expect(classifyPolledSession(undefined)).toBe('gone');
  });

  it('keeps waiting while the session sits on the branch queue', () => {
    expect(classifyPolledSession({ status: 'queued' })).toBe('waiting');
  });

  it('keeps waiting on a disconnected session, which is neither finished nor failed', () => {
    expect(classifyPolledSession({ status: 'disconnected' })).toBe('waiting');
  });

  it('reports a drained session as active', () => {
    expect(classifyPolledSession({ status: 'running' })).toBe('active');
  });

  it('reports every terminal status as finished', () => {
    expect(classifyPolledSession({ status: 'completed' })).toBe('finished');
    expect(classifyPolledSession({ status: 'error' })).toBe('finished');
    expect(classifyPolledSession({ status: 'cancelled' })).toBe('finished');
  });
});

describe('createQueuedSessionCanceller', () => {
  it('clears the state only after the backend confirms the cancellation', async () => {
    let confirmCancel: () => void = () => {};
    const cancel = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          confirmCancel = resolve;
        })
    );
    const clearState = vi.fn();
    const onError = vi.fn();
    const run = createQueuedSessionCanceller({ cancel, clearState, onError });

    const pending = run('session-1');
    await Promise.resolve();
    expect(cancel).toHaveBeenCalledWith('session-1');
    expect(clearState).not.toHaveBeenCalled();

    confirmCancel();
    expect(await pending).toBe(true);
    expect(clearState).toHaveBeenCalledTimes(1);
    expect(onError).not.toHaveBeenCalled();
  });

  it('keeps the state when the cancel request never reaches the backend', async () => {
    const failure = new Error('network unreachable');
    const clearState = vi.fn();
    const onError = vi.fn();
    const run = createQueuedSessionCanceller({
      cancel: () => Promise.reject(failure),
      clearState,
      onError,
    });

    expect(await run('session-1')).toBe(false);
    expect(clearState).not.toHaveBeenCalled();
    expect(onError).toHaveBeenCalledWith(failure);
  });

  it('ignores a second click while the first cancel is still in flight', async () => {
    let confirmCancel: () => void = () => {};
    const cancel = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          confirmCancel = resolve;
        })
    );
    const run = createQueuedSessionCanceller({ cancel, clearState: () => {}, onError: () => {} });

    const first = run('session-1');
    expect(await run('session-1')).toBe(false);
    expect(cancel).toHaveBeenCalledTimes(1);

    confirmCancel();
    expect(await first).toBe(true);
  });

  it('lets the user retry by clicking again after a failure', async () => {
    const cancel = vi
      .fn<(sessionId: string) => Promise<void>>()
      .mockRejectedValueOnce(new Error('network unreachable'))
      .mockResolvedValueOnce(undefined);
    const clearState = vi.fn();
    const run = createQueuedSessionCanceller({ cancel, clearState, onError: () => {} });

    expect(await run('session-1')).toBe(false);
    expect(await run('session-1')).toBe(true);
    expect(cancel).toHaveBeenCalledTimes(2);
    expect(clearState).toHaveBeenCalledTimes(1);
  });
});

/** A git-state payload whose upstream the backend resolved to `ref`;
 *  `exists` is whether that branch is actually on origin. */
function gitState(ref: string, exists = true): Pick<BranchGitState, 'upstream'> {
  return {
    upstream: {
      ref,
      exists,
      sha: null,
      relation: 'inSync',
      ahead: 0,
      behind: 0,
      mergeBaseSha: null,
      behindBase: 0,
    },
  };
}

describe('pushTargetRef / divergedPushTargetRef', () => {
  it('guesses origin/<local name> before the git state has loaded', () => {
    const branch = { branchName: 'feature' };
    expect(pushTargetRef(branch, null)).toBe('origin/feature');
    expect(pushTargetRef(branch, undefined)).toBe('origin/feature');
    expect(pushTargetBranchName(branch, null)).toBe('feature');
    expect(divergedPushTargetRef(branch, null)).toBeNull();
  });

  it('reads the upstream the backend resolved from the checkout', () => {
    // Local `feature-x-2` was picked because `feature-x` was checked out in
    // another project's worktree; the checkout tracks origin/feature-x and
    // the git state says so.
    const branch = { branchName: 'feature-x-2' };
    const state = gitState('origin/feature-x');
    expect(pushTargetRef(branch, state)).toBe('origin/feature-x');
    expect(pushTargetBranchName(branch, state)).toBe('feature-x');
    expect(divergedPushTargetRef(branch, state)).toBe('origin/feature-x');
  });

  it('treats an upstream equal to the local name as not diverged', () => {
    const branch = { branchName: 'feature' };
    expect(pushTargetRef(branch, gitState('origin/feature'))).toBe('origin/feature');
    expect(divergedPushTargetRef(branch, gitState('origin/feature'))).toBeNull();
  });
});

describe('headerBranchLabel / headerBranchTitle', () => {
  it('shows the local name when the push target is not diverged', () => {
    expect(headerBranchLabel('feature', null)).toBe('feature');
    expect(headerBranchTitle('feature', null)).toBe('feature');
  });

  it('shows only the remote branch name for a diverged push target', () => {
    // Local `feature-x-2` is Staged's de-duplicated checkout of
    // origin/feature-x; the user knows the branch as `feature-x`.
    expect(headerBranchLabel('feature-x-2', 'origin/feature-x')).toBe('feature-x');
    expect(headerBranchLabel('feature-x-2', 'origin/feature-x')).not.toContain('feature-x-2');
  });

  it('keeps the local → remote mapping in the tooltip', () => {
    expect(headerBranchTitle('feature-x-2', 'origin/feature-x')).toBe(
      'feature-x-2 → origin/feature-x (pushes to origin/feature-x)'
    );
  });
});

describe('stackBaseCapsule', () => {
  function stack(extra: Partial<BranchStack> = {}): BranchStack {
    return {
      parentBranchId: null,
      externalBase: null,
      depth: 0,
      position: 0,
      cycle: false,
      ...extra,
    };
  }

  it('leaves the capsule of a root as the plain base', () => {
    expect(stackBaseCapsule({ baseBranch: 'origin/main', stack: stack() }, null)).toBeNull();
  });

  it('leaves the capsule as it is for a branch read without a stack link', () => {
    expect(stackBaseCapsule({ baseBranch: 'origin/feat-auth-api' }, null)).toBeNull();
  });

  it('names the project branch a branch is stacked on, with its pull request', () => {
    const child = {
      baseBranch: 'origin/feat-auth-api',
      stack: stack({ parentBranchId: 'api', depth: 1 }),
    };
    expect(stackBaseCapsule(child, { prNumber: 101 })).toEqual({
      kind: 'parent',
      label: 'feat-auth-api',
      title: 'Stacked on feat-auth-api (PR #101)',
    });
  });

  it('leaves the pull request out for a parent that has none', () => {
    const child = {
      baseBranch: 'origin/feat-auth-api',
      stack: stack({ parentBranchId: 'api', depth: 1 }),
    };
    expect(stackBaseCapsule(child, { prNumber: null })).toEqual({
      kind: 'parent',
      label: 'feat-auth-api',
      title: 'Stacked on feat-auth-api',
    });
    // The parent is not in the list for the moment: still stacked, by name.
    expect(stackBaseCapsule(child, null)?.title).toBe('Stacked on feat-auth-api');
  });

  it("goes by the base's name, which is the parent's name on origin", () => {
    // The parent is the de-duplicated local `feat-auth-api-2`, pushing to
    // origin/feat-auth-api. Its card shows `feat-auth-api`, and so does this.
    const child = { baseBranch: 'feat-auth-api', stack: stack({ parentBranchId: 'api' }) };
    expect(stackBaseCapsule(child, { prNumber: 7 })?.label).toBe('feat-auth-api');
  });

  it('says a base the project does not have is not in the project', () => {
    const child = {
      baseBranch: 'origin/release/2.0',
      stack: stack({ externalBase: 'release/2.0' }),
    };
    expect(stackBaseCapsule(child, null)).toEqual({
      kind: 'external',
      label: 'release/2.0 · not in project',
      title: 'Stacked on release/2.0, a branch this project does not have',
    });
  });
});

describe('renamePushTargetRef', () => {
  it('is silent for a plain branch whose push target follows the rename', () => {
    // Nothing on origin yet (or nothing loaded): the first push after the
    // rename creates `origin/<new name>`, so there is no target to keep.
    expect(renamePushTargetRef({ branchName: 'feature', prNumber: null }, null)).toBeNull();
    expect(
      renamePushTargetRef(
        { branchName: 'feature', prNumber: null },
        gitState('origin/feature', false)
      )
    ).toBeNull();
  });

  it('names the tracked branch for a plain branch that has been pushed', () => {
    // `feature` tracks `origin/feature` from its first `push -u`; renamed to
    // `feature-y` it still pushes to `origin/feature`, so the dialog must
    // say so even though the names match today.
    expect(
      renamePushTargetRef({ branchName: 'feature', prNumber: null }, gitState('origin/feature'))
    ).toBe('origin/feature');
  });

  it('names the current target for a PR branch', () => {
    // `git branch -m` keeps the upstream, so the PR keeps its head; the
    // dialog has to say so even though nothing has diverged yet.
    expect(
      renamePushTargetRef({ branchName: 'feature', prNumber: 42 }, gitState('origin/feature'))
    ).toBe('origin/feature');
    expect(renamePushTargetRef({ branchName: 'feature', prNumber: 42 }, null)).toBe(
      'origin/feature'
    );
  });

  it('names a diverged upstream for a de-duplicated checkout, PR or not', () => {
    const state = gitState('origin/feature-x');
    expect(renamePushTargetRef({ branchName: 'feature-x-2', prNumber: null }, state)).toBe(
      'origin/feature-x'
    );
    expect(renamePushTargetRef({ branchName: 'feature-x-2', prNumber: 7 }, state)).toBe(
      'origin/feature-x'
    );
    // Tracking is configured even if origin has since lost the branch: the
    // next push recreates `origin/feature-x`, not `origin/<new name>`.
    expect(
      renamePushTargetRef(
        { branchName: 'feature-x-2', prNumber: null },
        gitState('origin/feature-x', false)
      )
    ).toBe('origin/feature-x');
  });
});
