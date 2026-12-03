import { describe, expect, it } from 'vitest';
import type { SessionWakeup } from '../../types';
import {
  isWaitingOnWakeup,
  liveWakeupTargetCount,
  STOP_WAITING_TITLE,
  stillRunningLabel,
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

describe('the notice copy', () => {
  /** Words for how Staged ends a wait, which the notice does not show. */
  const INTERNALS = /\bturns?\b|check[- ]?in|\bStaged\b/i;

  it('is the wait label alone, whatever the mode, count or check-in', () => {
    const past = Date.now() - 60 * 60_000;
    const ahead = Date.now() + 90 * 60_000;
    for (const mode of ['all', 'any'] as const) {
      for (const targetSessionIds of [[], ['a'], ['a', 'b', 'c']]) {
        for (const checkInAt of [null, past, ahead]) {
          const label = wakeupWaitLabel(wakeup({ mode, targetSessionIds, checkInAt }));
          expect(label).toMatch(/^Waiting on (any of )?(\d+ )?repo sessions?$/);
          expect(label).not.toMatch(INTERNALS);
        }
      }
    }
  });

  it('says in plain words what Stop waiting does and what it leaves running', () => {
    expect(STOP_WAITING_TITLE).toBe(
      'Stop waiting: this session will not continue when the repo sessions finish. They keep running.'
    );
    expect(STOP_WAITING_TITLE).not.toMatch(INTERNALS);
  });
});
