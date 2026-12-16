import { describe, expect, it } from 'vitest';
import {
  failedArtifactSubtitle,
  formatPauseTime,
  formatRateLimitResetTime,
  rateLimitPausedSubtitle,
  stoppedPipelineReason,
} from './sessionFailureCopy';
import {
  RECONCILE_MAY_STILL_RUN,
  RECONCILE_NO_WORKSPACE,
  RECONCILE_PROMPT_NOT_RECEIVED,
  RECONCILE_TURN_UNDETERMINED,
  RECONCILE_WORKSTATION_GONE,
} from '../../shared/disconnectedSession';

/** A local wall-clock time, so "today" does not depend on the machine's time zone. */
function local(month: number, day: number, hour: number, minute = 0): Date {
  return new Date(2026, month - 1, day, hour, minute);
}

const timeOnly = (date: Date) =>
  date.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });
const dateAndTime = (date: Date) =>
  date.toLocaleString([], { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });

describe('formatPauseTime', () => {
  const now = local(11, 23, 14);

  it('gives the time alone for a time later today', () => {
    const reset = local(11, 23, 17, 30);
    expect(formatPauseTime(reset, now)).toBe(timeOnly(reset));
    expect(formatPauseTime(reset.getTime(), now)).toBe(timeOnly(reset));
    // Earlier today too: the day is what matters, not the direction.
    expect(formatPauseTime(local(11, 23, 0, 5), now)).toBe(timeOnly(local(11, 23, 0, 5)));
  });

  it('puts the date ahead of the time for a weekly reset days away', () => {
    const reset = local(11, 27, 9);
    const formatted = formatPauseTime(reset, now);
    expect(formatted).toBe(dateAndTime(reset));
    expect(formatted).not.toBe(timeOnly(reset));
    expect(formatted).toContain('27');
  });

  it('dates a time just past midnight, hours away', () => {
    const reset = local(11, 24, 0, 30);
    expect(formatPauseTime(reset, local(11, 23, 23, 50))).toBe(dateAndTime(reset));
  });

  it('dates the same day of another month, and a day already gone', () => {
    expect(formatPauseTime(local(12, 23, 14), now)).toBe(dateAndTime(local(12, 23, 14)));
    expect(formatPauseTime(local(11, 22, 14), now)).toBe(dateAndTime(local(11, 22, 14)));
  });
});

describe('formatRateLimitResetTime', () => {
  const now = local(11, 23, 14);

  it('shows the date only when the reset is not today', () => {
    const today = local(11, 23, 17, 30);
    const nextWeek = local(11, 27, 9);
    expect(formatRateLimitResetTime(today.toISOString(), now)).toBe(timeOnly(today));
    expect(formatRateLimitResetTime(nextWeek.toISOString(), now)).toBe(dateAndTime(nextWeek));
  });

  it('is null without a usable time', () => {
    expect(formatRateLimitResetTime(null, now)).toBeNull();
    expect(formatRateLimitResetTime('', now)).toBeNull();
    expect(formatRateLimitResetTime('5:30pm (America/Los_Angeles)', now)).toBeNull();
  });

  it('reads the clock when no moment is given', () => {
    const inFiveDays = new Date(Date.now() + 5 * 24 * 60 * 60 * 1000);
    expect(formatRateLimitResetTime(inFiveDays.toISOString())).toBe(dateAndTime(inFiveDays));
    expect(rateLimitPausedSubtitle(inFiveDays.toISOString())).toBe(
      `Paused by API limit — resets around ${dateAndTime(inFiveDays)}`
    );
  });
});

describe('failedArtifactSubtitle', () => {
  it('explains project-session interruptions', () => {
    expect(failedArtifactSubtitle('project_session_interrupted', 'commit')).toBe(
      'Session stopped by project session — no commit created'
    );
  });

  it('keeps direct interruptions generic in timeline rows', () => {
    expect(failedArtifactSubtitle('interrupted', 'note')).toBe('Session stopped — no note created');
  });

  it('says "yet" for a detached remote session only while Staged is still working on its note', () => {
    expect(failedArtifactSubtitle('detached', 'note', { isPollingForNote: true })).toBe(
      'Lost the remote session — no note created yet'
    );
    expect(failedArtifactSubtitle('detached', 'note', { isPollingForNote: false })).toBe(
      'Lost the remote session — no note created'
    );
    expect(failedArtifactSubtitle('detached', 'note')).toBe(
      'Lost the remote session — no note created'
    );
  });

  it('names a truncated background wait', () => {
    expect(failedArtifactSubtitle('held_until_cap', 'commit')).toBe(
      'Session stopped waiting on background work — no commit created'
    );
    expect(failedArtifactSubtitle('hold_stopped', 'commit')).toBe(
      'Session stopped waiting on background work — no commit created'
    );
  });

  it('names a lost workspace agent', () => {
    expect(failedArtifactSubtitle('remote_agent_lost', 'commit')).toBe(
      'Workspace agent lost — no commit created'
    );
  });

  it('says a deleted workstation, not a crash, ended the session', () => {
    expect(
      failedArtifactSubtitle('crashed', 'commit', { errorMessage: RECONCILE_WORKSTATION_GONE })
    ).toBe('Workstation deleted — no commit created');
    expect(
      failedArtifactSubtitle('crashed', 'review', { errorMessage: RECONCILE_WORKSTATION_GONE })
    ).toBe('Workstation deleted — no comments created');
  });

  it('reads a turn Staged couldn’t follow as an interruption, not a Stop', () => {
    for (const message of [
      RECONCILE_TURN_UNDETERMINED,
      RECONCILE_NO_WORKSPACE,
      RECONCILE_PROMPT_NOT_RECEIVED,
    ]) {
      expect(failedArtifactSubtitle('interrupted', 'note', { errorMessage: message })).toBe(
        'Session interrupted — no note created'
      );
    }
  });

  it('keeps a Stop the workstation didn’t confirm a Stop', () => {
    expect(
      failedArtifactSubtitle('interrupted', 'commit', { errorMessage: RECONCILE_MAY_STILL_RUN })
    ).toBe('Session stopped — no commit created');
  });

  it('falls back to the reason for any other message', () => {
    expect(
      failedArtifactSubtitle('crashed', 'commit', {
        errorMessage: 'Blox process exited with code 1',
      })
    ).toBe('Session crashed — no commit created');
  });

  it('explains API limit failures', () => {
    expect(failedArtifactSubtitle('rate_limited', 'review')).toBe(
      'Paused by API limit — no comments yet'
    );
  });

  it('includes API limit reset time when available', () => {
    const resetTime = formatRateLimitResetTime('2026-06-24T15:45:00Z');

    expect(resetTime).toBeTruthy();
    expect(
      failedArtifactSubtitle('rate_limited', 'commit', {
        rateLimitResetsAt: '2026-06-24T15:45:00Z',
      })
    ).toBe(`Paused by API limit — resets around ${resetTime}`);
  });

  it('keeps the API limit copy for an API-limit kind', () => {
    expect(failedArtifactSubtitle('rate_limited', 'note', { rateLimitKind: 'five_hour' })).toBe(
      'Paused by API limit — no note yet'
    );
    expect(failedArtifactSubtitle('rate_limited', 'note', { rateLimitKind: null })).toBe(
      'Paused by API limit — no note yet'
    );
  });

  // The row cannot know whether the scheduler gave up on the pause or will
  // not resume it by itself, so it must not say the session resumes.
  it('names a network pause without promising a resume, whatever the artifact', () => {
    for (const kind of ['commit', 'note', 'review'] as const) {
      const subtitle = failedArtifactSubtitle('rate_limited', kind, { rateLimitKind: 'network' });
      expect(subtitle).toBe('Paused: network unavailable.');
      expect(subtitle).not.toMatch(/resume/i);
    }
  });

  it('does not date a network pause by a provider reset time', () => {
    expect(
      failedArtifactSubtitle('rate_limited', 'commit', {
        rateLimitKind: 'network',
        rateLimitResetsAt: '2026-06-24T15:45:00Z',
      })
    ).toBe('Paused: network unavailable.');
  });

  it('reads the network kind only on a rate-limit pause', () => {
    expect(failedArtifactSubtitle('crashed', 'commit', { rateLimitKind: 'network' })).toBe(
      'Session crashed — no commit created'
    );
  });
});

// An independent commit session keeps its phase when it stops or fails, so
// the row can say which part did not finish.
// A queued restack that "Restack children" put behind another branch's push
// is skipped when that push does not happen. It never started, and the
// reason the backend wrote on it is the whole story.
describe('failedArtifactSubtitle for a session that was skipped', () => {
  it('says what the session was waiting on', () => {
    for (const reason of [
      "Skipped because the push of 'feat-a' failed.",
      "Skipped because the push of 'feat-b' was skipped.",
      'Skipped because the rebase failed.',
    ]) {
      expect(failedArtifactSubtitle(null, 'commit', { errorMessage: reason })).toBe(reason);
    }
  });

  it('leaves every other error message to the completion reason', () => {
    expect(failedArtifactSubtitle(null, 'commit', { errorMessage: 'exit status 1' })).toBe(
      'Session finished — no commit created'
    );
    expect(
      failedArtifactSubtitle('interrupted', 'commit', { errorMessage: 'It was skipped because' })
    ).toBe('Session stopped — no commit created');
  });
});

describe('failedArtifactSubtitle for an independent commit session', () => {
  const implementing = { independentPhase: 'implementing' } as const;
  const landingPhases = ['awaiting_integration', 'integrating'] as const;

  it('names the implementation when it ended before anything was committed', () => {
    expect(failedArtifactSubtitle('crashed', 'commit', implementing)).toBe(
      'Implementation crashed — no commit created'
    );
    expect(failedArtifactSubtitle('interrupted', 'commit', implementing)).toBe(
      'Implementation stopped — no commit created'
    );
    expect(failedArtifactSubtitle('app_quit', 'commit', implementing)).toBe(
      'Implementation interrupted — no commit created'
    );
    expect(failedArtifactSubtitle('project_session_interrupted', 'commit', implementing)).toBe(
      'Implementation stopped by project session — no commit created'
    );
    expect(failedArtifactSubtitle('turn_complete', 'commit', implementing)).toBe(
      'Implementation finished — no commit created'
    );
    for (const reason of ['held_until_cap', 'hold_stopped']) {
      expect(failedArtifactSubtitle(reason, 'commit', implementing)).toBe(
        'Implementation stopped waiting on background work — no commit created'
      );
    }
  });

  it('says a failed landing left the commit off the branch, not that none was created', () => {
    for (const independentPhase of landingPhases) {
      // A landing refused before its turn, or one that did not pass its
      // checks, ends as an error with its turn complete.
      for (const reason of ['turn_complete', 'unknown', null, undefined]) {
        expect(failedArtifactSubtitle(reason, 'commit', { independentPhase })).toBe(
          'Integration failed — commit not on the branch'
        );
      }
      expect(failedArtifactSubtitle('crashed', 'commit', { independentPhase })).toBe(
        'Integration crashed — commit not on the branch'
      );
      expect(failedArtifactSubtitle('interrupted', 'commit', { independentPhase })).toBe(
        'Integration stopped — commit not on the branch'
      );
      expect(failedArtifactSubtitle('app_quit', 'commit', { independentPhase })).toBe(
        'Integration interrupted — commit not on the branch'
      );
      expect(
        failedArtifactSubtitle('project_session_interrupted', 'commit', { independentPhase })
      ).toBe('Integration stopped by project session — commit not on the branch');
    }
  });

  it('keeps the pause copy, saying what a landing has yet to do when no reset time is known', () => {
    const resetsAt = '2026-11-23T03:30:00Z';
    expect(
      failedArtifactSubtitle('rate_limited', 'commit', {
        independentPhase: 'integrating',
        rateLimitResetsAt: resetsAt,
      })
    ).toBe(rateLimitPausedSubtitle(resetsAt));
    expect(
      failedArtifactSubtitle('rate_limited', 'commit', { independentPhase: 'integrating' })
    ).toBe('Paused by API limit — commit not on the branch yet');
    expect(failedArtifactSubtitle('rate_limited', 'commit', implementing)).toBe(
      'Paused by API limit — no commit yet'
    );
    expect(
      failedArtifactSubtitle('rate_limited', 'commit', {
        independentPhase: 'integrating',
        rateLimitKind: 'network',
      })
    ).toBe('Paused: network unavailable.');
  });

  it('leaves a serial session, and a landed one, with the serial copy', () => {
    for (const independentPhase of [null, undefined, 'integrated'] as const) {
      expect(failedArtifactSubtitle('crashed', 'commit', { independentPhase })).toBe(
        'Session crashed — no commit created'
      );
      expect(failedArtifactSubtitle('turn_complete', 'commit', { independentPhase })).toBe(
        'Session finished — no commit created'
      );
      expect(failedArtifactSubtitle('rate_limited', 'commit', { independentPhase })).toBe(
        'Paused by API limit — no commit yet'
      );
    }
  });
});

// A squash its guard refused ends in `error` with its turn complete, and
// its row stays on the timeline. The error is the backend's
// `aborted_pipeline_error`: the step's label, then what the step printed.
describe('failedArtifactSubtitle for a pipeline that stopped itself', () => {
  const refusal =
    "Check for a parent's commits failed:\n\nRestack first: 1 commit(s) up to abc1234 on this branch belong to its parent, and a squash would fold them into the one commit it makes. Rebase this branch, which leaves them behind, then squash.";
  const refused = {
    sessionStatus: 'error',
    pipelineKind: 'squash' as const,
    errorMessage: refusal,
  };

  it("says why in the step's own words, not that the session finished", () => {
    const subtitle = failedArtifactSubtitle('turn_complete', 'commit', refused);
    expect(subtitle).toBe(
      'Restack first: 1 commit(s) up to abc1234 on this branch belong to its parent, and a squash would fold them into the one commit it makes. Rebase this branch, which leaves them behind, then squash.'
    );
    expect(subtitle).not.toContain('Session finished');
  });

  it('puts output of several lines on one', () => {
    expect(
      stoppedPipelineReason('turn_complete', {
        ...refused,
        errorMessage: 'Fast-forward failed:\n\nfatal: Not possible to fast-forward,\n  aborting.\n',
      })
    ).toBe('fatal: Not possible to fast-forward, aborting.');
  });

  it('shows the whole error when a step failed without output', () => {
    expect(
      stoppedPipelineReason('turn_complete', {
        ...refused,
        errorMessage: 'Fetch latest base failed',
      })
    ).toBe('Fetch latest base failed');
  });

  it('is only for a pipeline session that ended in error with its turn complete', () => {
    // An agent that failed the session it was handed.
    expect(failedArtifactSubtitle('crashed', 'commit', refused)).toBe(
      'Session crashed — no commit created'
    );
    // A session that is no pipeline, which a landing's refusal ends this way.
    expect(
      failedArtifactSubtitle('turn_complete', 'commit', { ...refused, pipelineKind: null })
    ).toBe('Session finished — no commit created');
    // A pipeline whose agent finished without committing.
    expect(
      failedArtifactSubtitle('turn_complete', 'commit', { ...refused, sessionStatus: 'completed' })
    ).toBe('Session finished — no commit created');
    // Nothing to show.
    expect(
      failedArtifactSubtitle('turn_complete', 'commit', { ...refused, errorMessage: '  ' })
    ).toBe('Session finished — no commit created');
    expect(
      failedArtifactSubtitle('turn_complete', 'commit', { ...refused, errorMessage: null })
    ).toBe('Session finished — no commit created');
  });

  it('leaves a skipped row to say what it waited on', () => {
    expect(
      failedArtifactSubtitle('turn_complete', 'commit', {
        ...refused,
        errorMessage: 'Skipped because the rebase failed.',
      })
    ).toBe('Skipped because the rebase failed.');
  });
});
