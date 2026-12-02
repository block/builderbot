import { describe, expect, it } from 'vitest';
import type { IndependentPhase } from '../../types';
import {
  IMPLEMENTING_IN_PARALLEL,
  INTEGRATING,
  PREPARING_WORKTREE,
  WAITING_FOR_PARALLEL_SLOT,
  WAITING_TO_INTEGRATE,
  isPreparingWorktree,
  queuedCommitMeta,
  runningCommitMeta,
} from './independentSessionCopy';

const SERIAL_QUEUED = 'Waiting for the current session';
const SERIAL_RUNNING = 'Generating commit';

describe('queuedCommitMeta', () => {
  it('says which of the two waits a queued independent session is in', () => {
    expect(queuedCommitMeta('implementing', SERIAL_QUEUED)).toBe(
      'Queued — waiting for a parallel slot'
    );
    expect(queuedCommitMeta('awaiting_integration', SERIAL_QUEUED)).toBe('Waiting to integrate');
  });

  it('leaves a serial session, and a phase that is never queued, with the serial label', () => {
    for (const phase of [null, undefined, 'integrating', 'integrated'] satisfies (
      IndependentPhase | null | undefined
    )[]) {
      expect(queuedCommitMeta(phase, SERIAL_QUEUED)).toBe(SERIAL_QUEUED);
    }
  });
});

describe('runningCommitMeta', () => {
  it('names the part of an independent session that is running', () => {
    expect(runningCommitMeta('implementing', SERIAL_RUNNING)).toBe('Implementing in parallel');
    expect(runningCommitMeta('integrating', SERIAL_RUNNING)).toBe('Integrating');
    // Parked rows are queued, but one caught mid-claim is about to land.
    expect(runningCommitMeta('awaiting_integration', SERIAL_RUNNING)).toBe('Integrating');
  });

  it('leaves a serial session, and one that has landed, with the serial label', () => {
    expect(runningCommitMeta(null, SERIAL_RUNNING)).toBe(SERIAL_RUNNING);
    expect(runningCommitMeta(undefined, SERIAL_RUNNING)).toBe(SERIAL_RUNNING);
    expect(runningCommitMeta('integrated', SERIAL_RUNNING)).toBe(SERIAL_RUNNING);
  });
});

describe('the labels', () => {
  it('are distinct, so no two phases read the same on a row', () => {
    const labels = [
      WAITING_FOR_PARALLEL_SLOT,
      WAITING_TO_INTEGRATE,
      PREPARING_WORKTREE,
      IMPLEMENTING_IN_PARALLEL,
      INTEGRATING,
    ];
    expect(new Set(labels).size).toBe(labels.length);
  });
});

describe('isPreparingWorktree', () => {
  it('is true for a running implementation with no base recorded', () => {
    expect(isPreparingWorktree({ status: 'running', independentPhase: 'implementing' })).toBe(true);
    expect(
      isPreparingWorktree({
        status: 'running',
        independentPhase: 'implementing',
        independentBaseSha: null,
      })
    ).toBe(true);
  });

  it('ends once the base is recorded: the side worktree exists', () => {
    expect(
      isPreparingWorktree({
        status: 'running',
        independentPhase: 'implementing',
        independentBaseSha: 'abc123',
      })
    ).toBe(false);
  });

  it('is false for a queued implementation, which has no worktree being made', () => {
    expect(isPreparingWorktree({ status: 'queued', independentPhase: 'implementing' })).toBe(false);
  });

  it('is false for a serial session and for the landing phases', () => {
    expect(isPreparingWorktree({ status: 'running' })).toBe(false);
    expect(isPreparingWorktree({ status: 'running', independentPhase: null })).toBe(false);
    expect(isPreparingWorktree({ status: 'running', independentPhase: 'integrating' })).toBe(false);
  });
});
