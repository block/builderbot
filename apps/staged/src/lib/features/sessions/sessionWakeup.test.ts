import { describe, expect, it } from 'vitest';
import type { SessionWakeup } from '../../types';
import { formatPauseTime } from '../timeline/sessionFailureCopy';
import {
  isWaitingOnWakeup,
  liveWakeupTargetCount,
  stillRunningLabel,
  wakeupNotice,
  wakeupWaitLabel,
} from './sessionWakeup';

function wakeup(overrides: Partial<SessionWakeup> = {}): SessionWakeup {
  return {
    armed: true,
    mode: 'all',
    targetSessionIds: ['a', 'b', 'c'],
    checkInAt: null,
    armedAt: 1_000,
    ...overrides,
  };
}

const CLEARED: SessionWakeup = {
  armed: false,
  mode: null,
  targetSessionIds: [],
  checkInAt: null,
  armedAt: null,
};

describe('isWaitingOnWakeup', () => {
  it('reads a completed session with an armed wake-up as waiting', () => {
    expect(isWaitingOnWakeup('completed', wakeup())).toBe(true);
  });

  it('reads no wake-up, or a cleared one, as not waiting', () => {
    expect(isWaitingOnWakeup('completed', null)).toBe(false);
    expect(isWaitingOnWakeup('completed', undefined)).toBe(false);
    expect(isWaitingOnWakeup('completed', CLEARED)).toBe(false);
  });

  it('is waiting in no other status: the wake-up is armed, the session is doing something else', () => {
    // Armed mid-turn, kept across a reply, a rate-limit pause and an app
    // quit; removed on Stop and on failure, where the row is briefly both.
    for (const status of ['queued', 'running', 'disconnected', 'paused', 'cancelled', 'error']) {
      expect(isWaitingOnWakeup(status, wakeup()), status).toBe(false);
    }
    expect(isWaitingOnWakeup(null, wakeup())).toBe(false);
  });
});

describe('liveWakeupTargetCount', () => {
  it('counts the named sessions that are among the in-flight children', () => {
    expect(liveWakeupTargetCount(wakeup(), ['a', 'c'])).toBe(2);
    expect(liveWakeupTargetCount(wakeup(), [])).toBe(0);
  });

  it('leaves out in-flight children the wake-up did not name', () => {
    expect(liveWakeupTargetCount(wakeup({ targetSessionIds: ['a'] }), ['a', 'x', 'y'])).toBe(1);
  });
});

describe('wakeupWaitLabel', () => {
  it('counts every named session until the in-flight ones are known', () => {
    expect(wakeupWaitLabel(wakeup())).toBe('Waiting on 3 repo sessions');
    expect(wakeupWaitLabel(wakeup({ targetSessionIds: ['a'] }))).toBe('Waiting on 1 repo session');
  });

  it('counts the named sessions still in flight once they are known', () => {
    expect(wakeupWaitLabel(wakeup(), 2)).toBe('Waiting on 2 repo sessions');
    expect(wakeupWaitLabel(wakeup(), 1)).toBe('Waiting on 1 repo session');
  });

  it('does not say it waits on none: with no target in flight it counts them all', () => {
    // Every target has ended and the wake-up is about to be delivered, or
    // the targets are between states the children query does not return.
    expect(wakeupWaitLabel(wakeup(), 0)).toBe('Waiting on 3 repo sessions');
  });

  it('says a wake-up for the first to end waits on any of them', () => {
    expect(wakeupWaitLabel(wakeup({ mode: 'any' }))).toBe('Waiting on any of 3 repo sessions');
    expect(wakeupWaitLabel(wakeup({ mode: 'any' }), 2)).toBe('Waiting on any of 2 repo sessions');
    expect(wakeupWaitLabel(wakeup({ mode: 'any', targetSessionIds: ['a'] }))).toBe(
      'Waiting on 1 repo session'
    );
  });

  it('drops the count for a wake-up that names nothing', () => {
    expect(wakeupWaitLabel(wakeup({ targetSessionIds: [] }))).toBe('Waiting on repo sessions');
  });
});

describe('stillRunningLabel', () => {
  it('counts the repo sessions a finished session left going', () => {
    expect(stillRunningLabel(1)).toBe('1 repo session still running');
    expect(stillRunningLabel(4)).toBe('4 repo sessions still running');
  });
});

describe('wakeupNotice', () => {
  const now = new Date(2026, 11, 1, 9, 0);

  it('says what is waited on and what happens when it ends', () => {
    expect(wakeupNotice(wakeup(), undefined, now).message).toBe(
      'Waiting on 3 repo sessions. Staged starts a new turn here when they end.'
    );
    expect(wakeupNotice(wakeup(), 1, now).message).toBe(
      'Waiting on 1 repo session. Staged starts a new turn here when it ends.'
    );
    expect(wakeupNotice(wakeup({ mode: 'any' }), undefined, now).message).toBe(
      'Waiting on any of 3 repo sessions. Staged starts a new turn here when the first one ends.'
    );
  });

  it('dates the check-in, and leaves it out when none is set', () => {
    const checkInAt = new Date(2026, 11, 1, 13, 0).getTime();
    expect(wakeupNotice(wakeup({ checkInAt }), undefined, now).checkIn).toBe(
      `If that has not happened, Staged checks in around ${formatPauseTime(checkInAt, now)}.`
    );
    expect(wakeupNotice(wakeup(), undefined, now).checkIn).toBeNull();
  });
});
