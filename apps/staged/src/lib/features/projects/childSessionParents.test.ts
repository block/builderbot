import { describe, expect, it } from 'vitest';
import { childSessionParents, recordChildlessParents } from './childSessionParents';

const never = () => false;

describe('childSessionParents', () => {
  it('always asks a running session, and asks a finished one that has not answered yet', () => {
    expect(
      childSessionParents({
        running: ['run-1'],
        finished: ['done-1', 'done-2'],
        isArmed: never,
        childless: new Set(),
      })
    ).toEqual({ all: ['run-1', 'done-1', 'done-2'], finished: ['done-1', 'done-2'] });
  });

  it('leaves a finished session alone once it has answered with no children', () => {
    expect(
      childSessionParents({
        running: [],
        finished: ['done-1', 'done-2'],
        isArmed: never,
        childless: new Set(['done-1']),
      })
    ).toEqual({ all: ['done-2'], finished: ['done-2'] });
  });

  it('keeps asking a session with a wake-up armed, childless or not', () => {
    expect(
      childSessionParents({
        running: [],
        finished: ['waiting', 'done-1'],
        isArmed: (id) => id === 'waiting',
        childless: new Set(['waiting', 'done-1']),
      })
    ).toEqual({ all: ['waiting'], finished: ['waiting'] });
  });

  it('asks a session once when it is listed as both running and finished', () => {
    // The status event that says it runs can land before its note is refetched.
    expect(
      childSessionParents({
        running: ['s-1'],
        finished: ['s-1'],
        isArmed: never,
        childless: new Set(['s-1']),
      })
    ).toEqual({ all: ['s-1'], finished: [] });
  });
});

describe('recordChildlessParents', () => {
  it('adds a finished session that answered with no children and removes one that has some', () => {
    const childless = new Set(['had-none-now-some', 'untouched']);
    recordChildlessParents(childless, ['has-none', 'had-none-now-some'], {
      'had-none-now-some': [{}],
    });
    expect([...childless].sort()).toEqual(['has-none', 'untouched']);
  });

  it('records nothing about a session that was not asked as finished', () => {
    const childless = new Set<string>();
    // A running session with no children is asked again regardless.
    recordChildlessParents(childless, [], {});
    expect(childless.size).toBe(0);
  });
});
