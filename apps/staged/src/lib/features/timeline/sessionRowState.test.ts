import { describe, expect, it } from 'vitest';
import { RESUMABLE_REASONS, type CompletionReason, type SessionWakeup } from '../../types';
import {
  branchRowResumeOffer,
  canResumeRow,
  isActiveRowPhase,
  noteRowPhase,
  type SessionRowPhase,
} from './sessionRowState';

const ALL_REASONS: CompletionReason[] = [
  'turn_complete',
  'held_until_cap',
  'hold_stopped',
  'interrupted',
  'project_session_interrupted',
  'crashed',
  'app_quit',
  'unknown',
];

const ARMED: SessionWakeup = {
  armed: true,
  mode: 'all',
  targetSessionIds: ['child-1'],
  checkInAt: null,
  armedAt: 1,
};

describe('noteRowPhase', () => {
  it('reads a queued or running session as queued or running, whatever the content', () => {
    expect(noteRowPhase({ sessionId: 's', sessionStatus: 'queued', content: '' })).toBe('queued');
    expect(noteRowPhase({ sessionId: 's', sessionStatus: 'running', content: '' })).toBe('running');
    expect(noteRowPhase({ sessionId: 's', sessionStatus: 'running', content: 'Body' })).toBe(
      'running'
    );
  });

  it('reads a finished session that wrote no note as failed', () => {
    for (const sessionStatus of ['completed', 'error', 'cancelled', null]) {
      expect(noteRowPhase({ sessionId: 's', sessionStatus, content: '' })).toBe('failed');
      expect(noteRowPhase({ sessionId: 's', sessionStatus, content: '  \n' })).toBe('failed');
    }
    expect(noteRowPhase({ sessionId: 's', sessionStatus: 'completed' })).toBe('failed');
  });

  it('reads a written note as done', () => {
    expect(noteRowPhase({ sessionId: 's', sessionStatus: 'completed', content: 'Body' })).toBe(
      'done'
    );
    expect(noteRowPhase({ sessionId: 's', sessionStatus: 'error', content: 'Body' })).toBe('done');
  });

  it('reads a note with no session as done, even when empty', () => {
    expect(noteRowPhase({ sessionId: null, sessionStatus: null, content: '' })).toBe('done');
    expect(noteRowPhase({ sessionStatus: null, content: 'Body' })).toBe('done');
  });

  it('reads an empty note whose session is waiting on a wake-up as running, not failed', () => {
    const empty = { sessionId: 's', sessionStatus: 'completed', content: '' };
    expect(noteRowPhase(empty, ARMED)).toBe('running');
    expect(noteRowPhase({ ...empty, content: ' \n' }, ARMED)).toBe('running');
    // No wake-up, or one that was cleared: the session ended without a note.
    expect(noteRowPhase(empty)).toBe('failed');
    expect(noteRowPhase(empty, null)).toBe('failed');
    expect(noteRowPhase(empty, { ...ARMED, armed: false })).toBe('failed');
  });

  it('reads a written note whose session is waiting on a wake-up as running, not done', () => {
    const written = { sessionId: 's', sessionStatus: 'completed', content: 'Body' };
    expect(noteRowPhase(written, ARMED)).toBe('running');
    // Once the wake-up is delivered or stopped, the note is a finished one.
    expect(noteRowPhase(written)).toBe('done');
    expect(noteRowPhase(written, { ...ARMED, armed: false })).toBe('done');
  });

  it('has no phase of its own for waiting: a session reads as queued, running, failed or done', () => {
    const phases = new Set<SessionRowPhase>();
    for (const sessionStatus of ['queued', 'running', 'disconnected', 'completed', 'paused']) {
      for (const content of ['', 'Body']) {
        for (const wakeup of [ARMED, null]) {
          phases.add(noteRowPhase({ sessionId: 's', sessionStatus, content }, wakeup));
        }
      }
    }
    expect([...phases].sort()).toEqual(['done', 'failed', 'queued', 'running']);
  });

  it('counts queued and running rows as at work, and no others', () => {
    expect(isActiveRowPhase('queued')).toBe(true);
    expect(isActiveRowPhase('running')).toBe(true);
    expect(isActiveRowPhase('failed')).toBe(false);
    expect(isActiveRowPhase('done')).toBe(false);
  });

  it('lets the session status speak for a wake-up armed in any other status', () => {
    const note = (sessionStatus: string) => ({ sessionId: 's', sessionStatus, content: '' });
    // Armed mid-turn: the session is still running.
    expect(noteRowPhase(note('running'), ARMED)).toBe('running');
    expect(noteRowPhase(note('queued'), ARMED)).toBe('queued');
    // Kept across a rate-limit pause and an app quit, which read as they did.
    expect(noteRowPhase(note('paused'), ARMED)).toBe('failed');
    expect(noteRowPhase(note('cancelled'), ARMED)).toBe('failed');
    expect(noteRowPhase(note('error'), ARMED)).toBe('failed');
  });
});

describe('canResumeRow', () => {
  const row = (overrides: {
    completionReason?: string | null;
    phase?: SessionRowPhase;
    sessionId?: string | null;
    deleting?: boolean;
  }) => ({ sessionId: 's', completionReason: 'crashed', phase: 'failed' as const, ...overrides });

  it('offers Resume for exactly the resumable completion reasons', () => {
    for (const reason of ALL_REASONS) {
      expect(canResumeRow(row({ completionReason: reason })), reason).toBe(
        RESUMABLE_REASONS.has(reason)
      );
    }
    expect(canResumeRow(row({ completionReason: null }))).toBe(false);
  });

  it('offers Resume on a done row whose background wait was cut short', () => {
    expect(canResumeRow(row({ completionReason: 'hold_stopped', phase: 'done' }))).toBe(true);
    expect(canResumeRow(row({ completionReason: 'held_until_cap', phase: 'done' }))).toBe(true);
    expect(canResumeRow(row({ completionReason: 'turn_complete', phase: 'done' }))).toBe(false);
  });

  it('withholds Resume while the session is queued or running', () => {
    expect(canResumeRow(row({ phase: 'queued' }))).toBe(false);
    expect(canResumeRow(row({ phase: 'running' }))).toBe(false);
  });

  it('withholds Resume while the session is waiting to be woken', () => {
    // A turn held to its cap is resumable, and still waiting: Staged resumes
    // it itself when the repo sessions end. A waiting session reads as
    // running, written note or not.
    for (const content of ['', 'Body']) {
      const phase = noteRowPhase({ sessionId: 's', sessionStatus: 'completed', content }, ARMED);
      expect(canResumeRow(row({ completionReason: 'held_until_cap', phase }))).toBe(false);
    }
  });

  it('withholds Resume while the row is being deleted', () => {
    expect(canResumeRow(row({ deleting: true }))).toBe(false);
  });

  it('withholds Resume from a row with no session', () => {
    expect(canResumeRow(row({ sessionId: null }))).toBe(false);
    expect(canResumeRow(row({ sessionId: undefined }))).toBe(false);
  });
});

describe('branchRowResumeOffer', () => {
  type Row = Parameters<typeof branchRowResumeOffer>[0];
  const row = (overrides: Partial<Row> = {}): Row => ({
    sessionId: 's',
    completionReason: 'crashed',
    phase: 'failed',
    ...overrides,
  });
  const idle = { worktreeSessionRunning: false, parallelSlotFree: true };
  const busy = { worktreeSessionRunning: true, parallelSlotFree: true };
  const full = { worktreeSessionRunning: false, parallelSlotFree: false };

  it('resumes a serial session unless another session has the branch worktree', () => {
    expect(branchRowResumeOffer(row(), idle)).toBe('resume');
    expect(branchRowResumeOffer(row(), busy)).toBeNull();
    // The parallel slots are nothing to a serial session.
    expect(branchRowResumeOffer(row(), full)).toBe('resume');
    expect(branchRowResumeOffer(row({ completionReason: 'turn_complete' }), idle)).toBeNull();
  });

  it('resumes a stopped implementation beside a busy branch, while a parallel slot is free', () => {
    const implementing = row({ independentPhase: 'implementing' });
    expect(branchRowResumeOffer(implementing, idle)).toBe('resume');
    expect(branchRowResumeOffer(implementing, busy)).toBe('resume');
    expect(branchRowResumeOffer(implementing, full)).toBeNull();
    expect(
      branchRowResumeOffer({ ...implementing, completionReason: 'turn_complete' }, idle)
    ).toBeNull();
  });

  it('offers to retry a landing that stopped or failed, whatever the branch is doing', () => {
    for (const independentPhase of ['awaiting_integration', 'integrating'] as const) {
      for (const branch of [idle, busy, full]) {
        expect(branchRowResumeOffer(row({ independentPhase }), branch)).toBe('retry-integration');
      }
    }
  });

  it('offers the retry for an ending Resume would not take', () => {
    // A landing that did not pass its checks ends with its turn complete.
    for (const completionReason of ALL_REASONS) {
      expect(
        branchRowResumeOffer(row({ independentPhase: 'integrating', completionReason }), busy),
        completionReason
      ).toBe('retry-integration');
    }
    expect(
      branchRowResumeOffer(row({ independentPhase: 'integrating', completionReason: null }), busy)
    ).toBe('retry-integration');
  });

  it('offers no retry while the landing is queued or running', () => {
    for (const phase of ['queued', 'running'] satisfies SessionRowPhase[]) {
      for (const independentPhase of ['awaiting_integration', 'integrating'] as const) {
        expect(branchRowResumeOffer(row({ independentPhase, phase }), idle), phase).toBeNull();
      }
    }
  });

  it('offers the retry on a row that shows the commit of an earlier landing', () => {
    // A session continued after it landed keeps the commit it landed first,
    // so its row reads `done` while its second landing is stopped or failed.
    for (const independentPhase of ['awaiting_integration', 'integrating'] as const) {
      for (const branch of [idle, busy, full]) {
        expect(
          branchRowResumeOffer(
            row({ independentPhase, phase: 'done', completionReason: 'turn_complete' }),
            branch
          )
        ).toBe('retry-integration');
      }
    }
  });

  it('resumes a landed session into a parallel slot, not into the branch worktree', () => {
    // Resuming it starts it over in a new worktree of its own.
    const landed = row({
      independentPhase: 'integrated',
      phase: 'done',
      completionReason: 'interrupted',
    });
    expect(branchRowResumeOffer(landed, idle)).toBe('resume');
    expect(branchRowResumeOffer(landed, busy)).toBe('resume');
    expect(branchRowResumeOffer(landed, full)).toBeNull();
  });

  it('offers nothing on a landed row whose session simply finished', () => {
    const landed = row({ independentPhase: 'integrated', phase: 'done' });
    for (const branch of [idle, busy, full]) {
      expect(
        branchRowResumeOffer({ ...landed, completionReason: 'turn_complete' }, branch)
      ).toBeNull();
    }
    expect(branchRowResumeOffer({ ...landed, completionReason: 'hold_stopped' }, idle)).toBe(
      'resume'
    );
  });

  it('resumes a session implementing again like one implementing for the first time', () => {
    // Its row shows the commit it landed before, so it reads `done`.
    const again = row({
      independentPhase: 'implementing',
      phase: 'done',
      completionReason: 'interrupted',
    });
    expect(branchRowResumeOffer(again, busy)).toBe('resume');
    expect(branchRowResumeOffer(again, full)).toBeNull();
  });

  it('offers nothing for a row with no session or one being deleted', () => {
    expect(branchRowResumeOffer(row({ sessionId: null }), idle)).toBeNull();
    expect(branchRowResumeOffer(row({ deleting: true }), idle)).toBeNull();
    expect(
      branchRowResumeOffer(row({ independentPhase: 'integrating', deleting: true }), idle)
    ).toBeNull();
  });
});
