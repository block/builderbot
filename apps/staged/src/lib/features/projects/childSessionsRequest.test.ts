import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ChildSessionInfo } from '../../types';

type Answer = Record<string, ChildSessionInfo[]>;

const listChildSessionsByParent = vi.fn<(parentSessionIds: string[]) => Promise<Answer>>();

function child(sessionId: string): ChildSessionInfo {
  return { sessionId } as ChildSessionInfo;
}

beforeEach(() => {
  vi.resetModules();
  listChildSessionsByParent.mockReset();
  vi.doMock('../../commands', () => ({ listChildSessionsByParent }));
});

afterEach(() => {
  vi.doUnmock('../../commands');
});

describe('loadChildSessions', () => {
  it('asks for the sections that ask in one tick in one request', async () => {
    listChildSessionsByParent.mockResolvedValue({ p1: [child('c1')], p3: [child('c3')] });
    const { loadChildSessions } = await import('./childSessionsRequest');

    const [first, second] = await Promise.all([
      loadChildSessions(['p1', 'p2']),
      loadChildSessions(['p3']),
    ]);

    expect(listChildSessionsByParent.mock.calls).toEqual([[['p1', 'p2', 'p3']]]);
    expect(first).toEqual({ p1: [child('c1')] });
    expect(second).toEqual({ p3: [child('c3')] });
  });

  // The backend refuses a request that names more parents than its limit.
  it('asks about more parents than one request may name in several requests', async () => {
    const { MAX_KEYS_PER_REQUEST } = await import('../../shared/tickBatch');
    const parents = Array.from({ length: MAX_KEYS_PER_REQUEST + 1 }, (_, n) => `p${n}`);
    const last = parents[parents.length - 1];
    listChildSessionsByParent.mockImplementation(async (parentSessionIds) => {
      if (parentSessionIds.length > MAX_KEYS_PER_REQUEST) {
        throw new Error(`parentSessionIds names ${parentSessionIds.length} ids`);
      }
      return Object.fromEntries(
        parentSessionIds
          .filter((id) => id === 'p0' || id === last)
          .map((id) => [id, [child(`child-of-${id}`)]])
      );
    });
    const { loadChildSessions } = await import('./childSessionsRequest');

    const children = await loadChildSessions(parents);

    expect(listChildSessionsByParent.mock.calls.map(([ids]) => ids.length)).toEqual([
      MAX_KEYS_PER_REQUEST,
      1,
    ]);
    expect(children).toEqual({
      p0: [child('child-of-p0')],
      [last]: [child(`child-of-${last}`)],
    });
  });
});
