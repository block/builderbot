import { describe, expect, it } from 'vitest';
import type { SessionWakeup } from '../../types';
import type { ChildSessionBadgeProps } from '../timeline/childSessionBadges';
import { formatRateLimitResetTime } from '../timeline/sessionFailureCopy';
import { projectNoteRow, type ProjectNoteRowSource } from './projectNoteRow';

const NOW = 10 * 60_000;

function note(overrides: Partial<ProjectNoteRowSource> = {}): ProjectNoteRowSource {
  return {
    sessionId: 'session-1',
    sessionStatus: 'completed',
    content: 'Body',
    title: 'A finished note',
    completionReason: null,
    createdAt: 0,
    updatedAt: 5 * 60_000,
    completedAt: 5 * 60_000,
    ...overrides,
  };
}

const badge: ChildSessionBadgeProps = {
  key: 'child-1',
  sessionType: 'commit',
  status: 'running',
  label: 'Fix login',
  title: 'Fix login',
};

const armed: SessionWakeup = {
  armed: true,
  mode: 'all',
  targetSessionIds: ['child-1', 'child-9'],
  checkInAt: null,
  armedAt: 1,
};

describe('projectNoteRow', () => {
  it('reads a written note as a note titled by it, dated by when it was written', () => {
    expect(projectNoteRow(note(), { deleting: false, nowMs: NOW })).toEqual({
      type: 'note',
      title: 'A finished note',
      secondaryMeta: '5m ago',
    });
    expect(projectNoteRow(note({ title: '' }), { deleting: false, nowMs: NOW }).title).toBe(
      'Untitled note'
    );
    expect(
      projectNoteRow(note({ updatedAt: 8 * 60_000 }), { deleting: false, nowMs: NOW }).secondaryMeta
    ).toBe('Updated 2m ago');
  });

  it('reads a running note as generating, titled by its live title and subtitled by its hint', () => {
    const running = note({ sessionStatus: 'running', content: '', title: '' });
    expect(projectNoteRow(running, { deleting: false, nowMs: NOW })).toEqual({
      type: 'generating-note',
      title: 'Generating note…',
      secondaryMeta: 'Generating note',
    });
    expect(
      projectNoteRow(running, {
        deleting: false,
        nowMs: NOW,
        liveTitle: 'Plan the rollout',
        liveHint: 'Reading the deploy docs',
      })
    ).toEqual({
      type: 'generating-note',
      title: 'Plan the rollout',
      secondaryMeta: 'Reading the deploy docs',
    });
  });

  it('lets child badges take a running row’s subtitle over', () => {
    const running = note({ sessionStatus: 'running', content: '' });
    expect(
      projectNoteRow(running, {
        deleting: false,
        nowMs: NOW,
        liveHint: 'Reading the deploy docs',
        childBadges: [badge],
      }).secondaryMeta
    ).toBeUndefined();
  });

  it('reads a queued note the way it reads a running one', () => {
    const queued = note({ sessionStatus: 'queued', content: '', title: '' });
    expect(projectNoteRow(queued, { deleting: false, nowMs: NOW, liveHint: 'Starting' })).toEqual({
      type: 'generating-note',
      title: 'Generating note…',
      secondaryMeta: 'Starting',
    });
  });

  it('titles a failed note with its reason-specific failure copy and no subtitle', () => {
    const failed = (reason: string | null) =>
      projectNoteRow(
        note({ sessionStatus: 'error', content: '', title: '', completionReason: reason }),
        { deleting: false, nowMs: NOW }
      );
    expect(failed('crashed')).toEqual({
      type: 'failed-note',
      title: 'Session crashed — no note created',
      secondaryMeta: undefined,
    });
    expect(failed('interrupted').title).toBe('Session stopped — no note created');
    expect(failed(null).title).toBe('Session finished — no note created');
  });

  it('titles a paused note by its kind of pause', () => {
    const paused = (overrides: Partial<ProjectNoteRowSource>) =>
      projectNoteRow(
        note({
          sessionStatus: 'paused',
          content: '',
          title: '',
          completionReason: 'rate_limited',
          ...overrides,
        }),
        { deleting: false, nowMs: NOW }
      );
    const resetsAt = '2026-06-24T15:45:00Z';
    const resetTime = formatRateLimitResetTime(resetsAt);
    expect(paused({ rateLimitKind: 'network' }).title).toBe('Paused: network unavailable.');
    expect(paused({}).title).toBe('Paused by API limit — no note yet');
    // The reset time dates the pause; it is not the session's error message.
    expect(paused({ rateLimitResetsAt: resetsAt }).title).toBe(
      `Paused by API limit — resets around ${resetTime}`
    );
  });

  it('reads an empty note whose session is waiting on repo sessions as running, not failed', () => {
    const empty = note({ content: '', title: '' });
    // With the repo sessions' badges the subtitle is theirs alone.
    expect(
      projectNoteRow(empty, { deleting: false, nowMs: NOW, wakeup: armed, childBadges: [badge] })
    ).toEqual({
      type: 'generating-note',
      title: 'Generating note…',
      secondaryMeta: undefined,
    });
    // Before the badges are read, or with none in flight, it is the
    // placeholder a running row shows.
    expect(projectNoteRow(empty, { deleting: false, nowMs: NOW, wakeup: armed })).toEqual({
      type: 'generating-note',
      title: 'Generating note…',
      secondaryMeta: 'Generating note',
    });
    // The same note with no wake-up ended without writing anything.
    expect(projectNoteRow(empty, { deleting: false, nowMs: NOW }).type).toBe('failed-note');
  });

  it('reads a written note whose session is waiting as running, under the note’s title', () => {
    expect(
      projectNoteRow(note(), { deleting: false, nowMs: NOW, wakeup: armed, childBadges: [badge] })
    ).toEqual({
      type: 'generating-note',
      title: 'A finished note',
      secondaryMeta: undefined,
    });
    // Delivered or stopped, it is the finished note again.
    expect(projectNoteRow(note(), { deleting: false, nowMs: NOW, childBadges: [] })).toEqual({
      type: 'note',
      title: 'A finished note',
      secondaryMeta: '5m ago',
    });
  });

  it('dates a written note whose session is waiting when it has no badges to show', () => {
    // Before the badges are read, or with none in flight. No turn is running
    // and the note is written, so the row does not say one is being generated.
    expect(projectNoteRow(note(), { deleting: false, nowMs: NOW, wakeup: armed })).toEqual({
      type: 'generating-note',
      title: 'A finished note',
      secondaryMeta: '5m ago',
    });
    expect(
      projectNoteRow(note({ updatedAt: 8 * 60_000 }), {
        deleting: false,
        nowMs: NOW,
        wakeup: armed,
        childBadges: [],
      }).secondaryMeta
    ).toBe('Updated 2m ago');
    // Untitled, it is titled as the finished note's row is.
    expect(
      projectNoteRow(note({ title: '' }), { deleting: false, nowMs: NOW, wakeup: armed })
    ).toEqual({
      type: 'generating-note',
      title: 'Untitled note',
      secondaryMeta: '5m ago',
    });
    // A stream title or hint left over from its turn is not shown.
    expect(
      projectNoteRow(note(), {
        deleting: false,
        nowMs: NOW,
        wakeup: armed,
        liveTitle: 'Plan the rollout',
        liveHint: 'Reading the deploy docs',
      })
    ).toEqual({
      type: 'generating-note',
      title: 'A finished note',
      secondaryMeta: '5m ago',
    });
    // Being deleted, it says so like any row.
    expect(
      projectNoteRow(note(), { deleting: true, nowMs: NOW, wakeup: armed }).secondaryMeta
    ).toBe('Deleting...');
  });

  it('never says a waiting session is waiting, in its title or its subtitle', () => {
    const wakeups: SessionWakeup[] = [
      armed,
      { ...armed, mode: 'any' },
      { ...armed, targetSessionIds: [] },
    ];
    for (const wakeup of wakeups) {
      for (const source of [note(), note({ content: '', title: '' })]) {
        for (const childBadges of [[], [badge], [badge, { ...badge, key: 'child-9' }]]) {
          const row = projectNoteRow(source, { deleting: false, nowMs: NOW, wakeup, childBadges });
          expect(row.type).toBe('generating-note');
          expect(row.title).not.toMatch(/waiting/i);
          expect(row.secondaryMeta ?? '').not.toMatch(/waiting/i);
          // Nor that a note it has already written is being generated.
          if (source.content) {
            expect(`${row.title} ${row.secondaryMeta ?? ''}`).not.toMatch(/generating/i);
          }
        }
      }
    }
  });

  it('leaves a session that is not completed to its own status while a wake-up is armed', () => {
    // Kept across a rate-limit pause: the row is the pause's.
    const paused = note({
      sessionStatus: 'paused',
      content: '',
      title: '',
      completionReason: 'rate_limited',
    });
    expect(
      projectNoteRow(paused, { deleting: false, nowMs: NOW, wakeup: armed, childBadges: [badge] })
    ).toEqual({
      type: 'failed-note',
      title: 'Paused by API limit — no note yet',
      secondaryMeta: '1 repo session still running',
    });
  });

  it('counts the repo sessions a finished session left running without asking to be woken', () => {
    expect(
      projectNoteRow(note(), { deleting: false, nowMs: NOW, childBadges: [badge] }).secondaryMeta
    ).toBe('1 repo session still running');
    // A session that wrote nothing keeps its failure copy as the title.
    expect(
      projectNoteRow(
        note({ sessionStatus: 'error', content: '', title: '', completionReason: 'crashed' }),
        { deleting: false, nowMs: NOW, childBadges: [badge, { ...badge, key: 'child-2' }] }
      )
    ).toEqual({
      type: 'failed-note',
      title: 'Session crashed — no note created',
      secondaryMeta: '2 repo sessions still running',
    });
  });

  it('keeps a running row its own while a wake-up is armed mid-turn', () => {
    const running = note({ sessionStatus: 'running', content: '', title: '' });
    expect(
      projectNoteRow(running, { deleting: false, nowMs: NOW, wakeup: armed, liveHint: 'Reading' })
    ).toEqual({
      type: 'generating-note',
      title: 'Generating note…',
      secondaryMeta: 'Reading',
    });
  });

  it('subtitles a deleting row "Deleting..." whatever its phase', () => {
    const live = { deleting: true, nowMs: NOW, liveHint: 'Reading' };
    expect(projectNoteRow(note(), live).secondaryMeta).toBe('Deleting...');
    expect(
      projectNoteRow(note({ sessionStatus: 'running', content: '' }), live).secondaryMeta
    ).toBe('Deleting...');
    expect(
      projectNoteRow(
        note({ sessionStatus: 'error', content: '', completionReason: 'crashed' }),
        live
      ).secondaryMeta
    ).toBe('Deleting...');
  });
});
