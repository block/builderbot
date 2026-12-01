import { describe, expect, it } from 'vitest';
import type { ChildSessionInfo, SessionWakeup } from '../../types';
import {
  buildChildSessionBadges,
  CHILD_BADGE_TITLE_MAX_CHARS,
  finishedSecondaryMeta,
  runningChildSessionIds,
  runningSecondaryMeta,
} from './childSessionBadges';

function child(overrides: Partial<ChildSessionInfo> = {}): ChildSessionInfo {
  return {
    sessionId: 'session-1',
    sessionType: 'commit',
    status: 'running',
    title: 'Fix the login flow',
    branchId: 'branch-1',
    ...overrides,
  };
}

describe('buildChildSessionBadges', () => {
  it('keys each badge by its session and carries kind, status and title', () => {
    const badges = buildChildSessionBadges([
      child({ sessionId: 'a', sessionType: 'commit', status: 'running' }),
      child({ sessionId: 'b', sessionType: 'note', status: 'queued', title: 'Research auth' }),
    ]);

    expect(badges).toEqual([
      {
        key: 'a',
        sessionType: 'commit',
        status: 'running',
        label: 'Fix the login flow',
        title: 'Fix the login flow',
      },
      {
        key: 'b',
        sessionType: 'note',
        status: 'queued',
        label: 'Research auth',
        title: 'Research auth',
      },
    ]);
  });

  it('lets a live ACP title replace a commit title, as the branch row does', () => {
    const [badge] = buildChildSessionBadges([child({ title: 'make the change' })], (sessionId) =>
      sessionId === 'session-1' ? 'Refactor the session store' : undefined
    );

    expect(badge.title).toBe('Refactor the session store');
  });

  it('never applies a live title to a note', () => {
    const [badge] = buildChildSessionBadges(
      [child({ sessionType: 'note', title: 'investigate the queue' })],
      () => 'Live title'
    );

    expect(badge.title).toBe('investigate the queue');
  });

  it('asks for the live title of a running child only: the stream holds no other', () => {
    const asked: string[] = [];
    buildChildSessionBadges(
      [
        child({ sessionId: 'running' }),
        child({ sessionId: 'queued', status: 'queued' }),
        child({ sessionId: 'disconnected', status: 'disconnected' }),
      ],
      (sessionId) => {
        asked.push(sessionId);
        return undefined;
      }
    );

    expect(asked).toEqual(['running']);
  });

  it('falls back to the branch row placeholder for an untitled review', () => {
    const [badge] = buildChildSessionBadges([child({ sessionType: 'review', title: null })]);

    expect(badge.title).toBe('Code Review');
    expect(badge.label).toBe('Code Review');
  });

  it('strips embedded context blocks from a prompt-derived commit title', () => {
    const [badge] = buildChildSessionBadges([
      child({ title: 'Fix the login flow <launch-context>repo: block/staged</launch-context>' }),
    ]);

    expect(badge.title).toBe('Fix the login flow');
  });

  it('clips a long label with an ellipsis but keeps the whole title', () => {
    const title = 'Investigate why the branch queue starves reviews behind long commits';
    const [badge] = buildChildSessionBadges([child({ title })]);

    expect(badge.title).toBe(title);
    expect(Array.from(badge.label).length).toBeLessThanOrEqual(CHILD_BADGE_TITLE_MAX_CHARS);
    expect(badge.label.endsWith('…')).toBe(true);
    expect(title.startsWith(badge.label.slice(0, -1))).toBe(true);
  });

  it('collapses a multi-line prompt into one line', () => {
    const [badge] = buildChildSessionBadges([child({ title: 'Fix the\n\n  login flow' })]);

    expect(badge.label).toBe('Fix the login flow');
  });

  it('gives two children in the same repo their own badges', () => {
    const badges = buildChildSessionBadges([
      child({ sessionId: 'a' }),
      child({ sessionId: 'b', sessionType: 'note' }),
    ]);

    expect(badges.map((badge) => badge.key)).toEqual(['a', 'b']);
    expect(badges.map((badge) => badge.sessionType)).toEqual(['commit', 'note']);
  });
});

describe('buildChildSessionBadges status', () => {
  it('passes a disconnected child through rather than showing it as queued', () => {
    const [badge] = buildChildSessionBadges([child({ status: 'disconnected' })]);
    expect(badge.status).toBe('disconnected');
  });

  it('passes a paused child through: it has not ended, and a parent may be waiting on it', () => {
    const [badge] = buildChildSessionBadges(
      [child({ status: 'paused', title: 'make the change' })],
      () => 'Live title'
    );
    expect(badge.status).toBe('paused');
    // No agent is attached to retitle it.
    expect(badge.title).toBe('make the change');
  });
});

describe('runningChildSessionIds', () => {
  it('collects running children across parents and skips queued ones', () => {
    expect(
      runningChildSessionIds({
        'parent-1': [child({ sessionId: 'a' }), child({ sessionId: 'b', status: 'queued' })],
        'parent-2': [child({ sessionId: 'c' })],
      })
    ).toEqual(['a', 'c']);
  });

  it('skips disconnected children, which have no live agent to retitle them', () => {
    expect(
      runningChildSessionIds({
        'parent-1': [child({ sessionId: 'a', status: 'disconnected' })],
      })
    ).toEqual([]);
  });

  it('skips paused children for the same reason', () => {
    expect(
      runningChildSessionIds({
        'parent-1': [child({ sessionId: 'a', status: 'paused' })],
      })
    ).toEqual([]);
  });
});

describe('runningSecondaryMeta', () => {
  it('shows the live hint when nothing is in flight', () => {
    expect(runningSecondaryMeta([], 'Reading the migration')).toBe('Reading the migration');
  });

  it('falls back to a placeholder before the first hint arrives', () => {
    expect(runningSecondaryMeta([], undefined)).toBe('Generating note');
  });

  it('yields the meta line to child badges', () => {
    const badges = buildChildSessionBadges([child()]);
    expect(runningSecondaryMeta(badges, 'Reading the migration')).toBeUndefined();
  });
});

describe('finishedSecondaryMeta', () => {
  const armed: SessionWakeup = {
    armed: true,
    mode: 'all',
    targetSessionIds: ['a', 'b', 'c'],
    checkInAt: null,
    armedAt: 1,
  };
  const badges = (...ids: string[]) =>
    buildChildSessionBadges(ids.map((sessionId) => child({ sessionId })));

  it('says nothing for a finished session with no children going and no wake-up', () => {
    expect(finishedSecondaryMeta('completed', null, [])).toBeUndefined();
    expect(finishedSecondaryMeta('error', undefined, [])).toBeUndefined();
  });

  it('counts the children a session left running when it did not ask to be woken', () => {
    expect(finishedSecondaryMeta('completed', null, badges('a'))).toBe(
      '1 repo session still running'
    );
    expect(finishedSecondaryMeta('completed', null, badges('a', 'b'))).toBe(
      '2 repo sessions still running'
    );
    // Whatever way the session ended: the children are going all the same.
    expect(finishedSecondaryMeta('cancelled', null, badges('a'))).toBe(
      '1 repo session still running'
    );
  });

  it('says what a waiting session waits on, counting the named sessions still in flight', () => {
    expect(finishedSecondaryMeta('completed', armed, badges('a', 'b', 'c'))).toBe(
      'Waiting on 3 repo sessions'
    );
    // One of the three has ended.
    expect(finishedSecondaryMeta('completed', armed, badges('a', 'c'))).toBe(
      'Waiting on 2 repo sessions'
    );
    // A child it did not name is badged but not waited on.
    expect(finishedSecondaryMeta('completed', armed, badges('a', 'x'))).toBe(
      'Waiting on 1 repo session'
    );
  });

  it('says a waiting session waits even when none of its children is known in flight', () => {
    expect(finishedSecondaryMeta('completed', armed, [])).toBe('Waiting on 3 repo sessions');
  });

  it('reads an armed wake-up on a session that is not completed as no wait', () => {
    // Kept across a rate-limit pause: the row is the pause's, and the
    // children are simply still running.
    expect(finishedSecondaryMeta('paused', armed, badges('a'))).toBe(
      '1 repo session still running'
    );
    expect(finishedSecondaryMeta('paused', armed, [])).toBeUndefined();
  });
});
