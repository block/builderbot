import { describe, expect, it } from 'vitest';
import { itemClickTarget, type ItemClickSource } from './itemClickTarget';

describe('itemClickTarget', () => {
  it('opens a finished row on its artifact, as before', () => {
    expect(
      itemClickTarget({ type: 'commit', phase: 'done', commitSha: 'abc', sessionId: 's' })
    ).toEqual({ kind: 'commit', commitSha: 'abc' });
    expect(itemClickTarget({ type: 'note', phase: 'done', noteId: 'n', sessionId: 's' })).toEqual({
      kind: 'note',
      noteId: 'n',
    });
    // A note the user wrote has no session.
    expect(itemClickTarget({ type: 'note', phase: 'done', noteId: 'n' })).toEqual({
      kind: 'note',
      noteId: 'n',
    });
    expect(
      itemClickTarget({ type: 'review', phase: 'done', reviewId: 'r', sessionId: 's' })
    ).toEqual({ kind: 'review', reviewId: 'r' });
    // An image row carries no phase, and may or may not have come from a session.
    expect(itemClickTarget({ type: 'image', imageId: 'i' })).toEqual({
      kind: 'image',
      imageId: 'i',
    });
    expect(itemClickTarget({ type: 'image', imageId: 'i', sessionId: 's' })).toEqual({
      kind: 'image',
      imageId: 'i',
    });
  });

  it('opens nothing for a finished row that lost its artifact id', () => {
    expect(itemClickTarget({ type: 'commit', phase: 'done', sessionId: 's' })).toBeNull();
    expect(itemClickTarget({ type: 'note', phase: 'done', sessionId: 's' })).toBeNull();
    expect(itemClickTarget({ type: 'review', phase: 'done', sessionId: 's' })).toBeNull();
    expect(itemClickTarget({ type: 'image' })).toBeNull();
  });

  it.each<[string, ItemClickSource['phase']]>([
    ['queued-commit', 'queued'],
    ['queued-note', 'queued'],
    ['queued-review', 'queued'],
    ['pending-commit', 'running'],
    ['generating-note', 'running'],
    ['generating-review', 'running'],
    ['failed-commit', 'failed'],
    ['failed-note', 'failed'],
    ['failed-review', 'failed'],
  ])('opens the session of a %s row', (type, phase) => {
    expect(itemClickTarget({ type, phase, sessionId: 'session-1' })).toEqual({
      kind: 'session',
      sessionId: 'session-1',
    });
  });

  it('opens the session of a note being rewritten, not the note it already has', () => {
    expect(
      itemClickTarget({ type: 'generating-note', phase: 'running', noteId: 'n', sessionId: 's' })
    ).toEqual({ kind: 'session', sessionId: 's' });
  });

  it('opens nothing for a queued, running or failed row without a session', () => {
    expect(itemClickTarget({ type: 'pending-commit', phase: 'running' })).toBeNull();
    expect(itemClickTarget({ type: 'queued-note', phase: 'queued' })).toBeNull();
    expect(itemClickTarget({ type: 'failed-review', phase: 'failed' })).toBeNull();
  });

  it.each([
    'git-info',
    'git-warning',
    'git-merge',
    'git-merge-warning',
    'git-pull',
    'git-push',
    'git-diff',
    'provisioning',
    'load-error',
    'pending-image',
  ])('opens nothing for a %s row, with or without a session', (type) => {
    expect(itemClickTarget({ type })).toBeNull();
    expect(itemClickTarget({ type, sessionId: 's' })).toBeNull();
  });

  it('opens nothing for a row being deleted, whatever it is', () => {
    expect(
      itemClickTarget({ type: 'commit', phase: 'done', commitSha: 'abc', deleting: true })
    ).toBeNull();
    expect(
      itemClickTarget({ type: 'note', phase: 'done', noteId: 'n', deleting: true })
    ).toBeNull();
    expect(itemClickTarget({ type: 'image', imageId: 'i', deleting: true })).toBeNull();
    expect(
      itemClickTarget({ type: 'generating-note', phase: 'running', sessionId: 's', deleting: true })
    ).toBeNull();
    expect(
      itemClickTarget({ type: 'failed-commit', phase: 'failed', sessionId: 's', deleting: true })
    ).toBeNull();
  });
});
