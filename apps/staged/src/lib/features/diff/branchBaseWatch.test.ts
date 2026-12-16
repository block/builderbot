import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, BranchChangedEvent } from '../../types';

/**
 * The watch an open diff viewer keeps on its branch's base: the branch is
 * read when the viewer opens and after each `branch-changed` that can be
 * about it, and a base that differs from the one last seen is reported.
 */

let callback: ((event: BranchChangedEvent) => void) | undefined;
let listenedEvent: string | undefined;
let transportUnlisten: ReturnType<typeof vi.fn>;
let getBranch: ReturnType<typeof vi.fn>;

function branch(baseBranch: string, overrides: Partial<Branch> = {}): Branch {
  return { id: 'branch-b', branchName: 'feat-b', baseBranch, ...overrides } as Branch;
}

function changed(branchId: string | null = 'branch-b'): BranchChangedEvent {
  return { branchId, projectId: branchId === null ? null : 'project-1' };
}

/** A read the test settles itself. */
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function settle() {
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
}

async function watch(branchId = 'branch-b') {
  const { watchBranchBase } = await import('./branchBaseWatch');
  const onBranch = vi.fn();
  const onBaseChanged = vi.fn();
  const stop = watchBranchBase(branchId, { onBranch, onBaseChanged });
  return { stop, onBranch, onBaseChanged };
}

beforeEach(() => {
  vi.resetModules();
  callback = undefined;
  listenedEvent = undefined;
  transportUnlisten = vi.fn();
  getBranch = vi.fn();

  vi.doMock('../../transport', () => ({
    listenToEvent: (event: string, cb: (event: BranchChangedEvent) => void) => {
      listenedEvent = event;
      callback = cb;
      return transportUnlisten;
    },
  }));
  vi.doMock('../../api/commands', () => ({ getBranch }));
  vi.spyOn(console, 'warn').mockImplementation(() => {});
});

afterEach(() => {
  vi.doUnmock('../../transport');
  vi.doUnmock('../../api/commands');
  vi.restoreAllMocks();
});

describe('watchBranchBase', () => {
  it('reads the branch when it starts, and that read is the base later ones are compared with', async () => {
    getBranch.mockResolvedValue(branch('origin/feat-a'));
    const { onBranch, onBaseChanged } = await watch();
    await settle();

    expect(listenedEvent).toBe('branch-changed');
    expect(getBranch).toHaveBeenCalledExactlyOnceWith('branch-b');
    expect(onBranch).toHaveBeenCalledExactlyOnceWith(branch('origin/feat-a'));
    expect(onBaseChanged).not.toHaveBeenCalled();
  });

  it('reports a base that changed, with the branch as it is now and the base it had', async () => {
    getBranch.mockResolvedValueOnce(branch('origin/feat-a'));
    const { onBranch, onBaseChanged } = await watch();
    await settle();

    getBranch.mockResolvedValueOnce(branch('origin/main'));
    callback?.(changed());
    await settle();

    expect(onBranch).toHaveBeenLastCalledWith(branch('origin/main'));
    expect(onBaseChanged).toHaveBeenCalledExactlyOnceWith(branch('origin/main'), 'feat-a');

    // The new base is now the one seen: the same base again is no change,
    // and going back is one.
    getBranch.mockResolvedValueOnce(branch('origin/main'));
    callback?.(changed());
    await settle();
    expect(onBaseChanged).toHaveBeenCalledTimes(1);

    getBranch.mockResolvedValueOnce(branch('origin/feat-a'));
    callback?.(changed());
    await settle();
    expect(onBaseChanged).toHaveBeenCalledTimes(2);
    expect(onBaseChanged).toHaveBeenLastCalledWith(branch('origin/feat-a'), 'main');
  });

  it('says nothing for a branch change that leaves the base as it was', async () => {
    getBranch.mockResolvedValueOnce(branch('origin/feat-a'));
    const { onBranch, onBaseChanged } = await watch();
    await settle();

    // A rename, a pull request linked, a status written.
    getBranch.mockResolvedValueOnce(branch('origin/feat-a', { branchName: 'renamed' }));
    callback?.(changed());
    await settle();

    expect(onBranch).toHaveBeenCalledTimes(2);
    expect(onBranch).toHaveBeenLastCalledWith(branch('origin/feat-a', { branchName: 'renamed' }));
    expect(onBaseChanged).not.toHaveBeenCalled();
  });

  it('compares bases by name, so the two spellings of one base are no change', async () => {
    getBranch.mockResolvedValueOnce(branch('main'));
    const { onBaseChanged } = await watch();
    await settle();

    getBranch.mockResolvedValueOnce(branch('origin/main'));
    callback?.(changed());
    await settle();
    getBranch.mockResolvedValueOnce(branch(' origin/main '));
    callback?.(changed());
    await settle();

    expect(getBranch).toHaveBeenCalledTimes(3);
    expect(onBaseChanged).not.toHaveBeenCalled();
  });

  it('does not read for a change to another branch', async () => {
    getBranch.mockResolvedValue(branch('origin/feat-a'));
    const { onBaseChanged } = await watch();
    await settle();

    callback?.(changed('branch-c'));
    await settle();

    expect(getBranch).toHaveBeenCalledTimes(1);
    expect(onBaseChanged).not.toHaveBeenCalled();
  });

  it('reads on the lag recovery, which names no branch', async () => {
    getBranch.mockResolvedValueOnce(branch('origin/feat-a'));
    const { onBaseChanged } = await watch();
    await settle();

    getBranch.mockResolvedValueOnce(branch('origin/main'));
    callback?.(changed(null));
    await settle();

    expect(onBaseChanged).toHaveBeenCalledExactlyOnceWith(branch('origin/main'), 'feat-a');
  });

  it('answers changes that arrive during a read with one more read, and sees the last write', async () => {
    getBranch.mockResolvedValueOnce(branch('origin/feat-a'));
    const { onBaseChanged } = await watch();
    await settle();

    const slow = deferred<Branch | null>();
    getBranch.mockReturnValueOnce(slow.promise);
    callback?.(changed());
    await settle();
    // Three more writes while that read is out.
    getBranch.mockResolvedValueOnce(branch('origin/main'));
    callback?.(changed());
    callback?.(changed());
    callback?.(changed());
    await settle();
    expect(getBranch).toHaveBeenCalledTimes(2);

    // The read that was out answers with the branch as it was before them.
    slow.resolve(branch('origin/feat-a'));
    await settle();

    expect(getBranch).toHaveBeenCalledTimes(3);
    expect(onBaseChanged).toHaveBeenCalledExactlyOnceWith(branch('origin/main'), 'feat-a');
  });

  it('keeps the base it saw through a read that fails or finds no branch', async () => {
    getBranch.mockResolvedValueOnce(branch('origin/feat-a'));
    const { onBranch, onBaseChanged } = await watch();
    await settle();

    getBranch.mockRejectedValueOnce(new Error('backend gone'));
    callback?.(changed());
    await settle();
    getBranch.mockResolvedValueOnce(null);
    callback?.(changed());
    await settle();

    expect(onBranch).toHaveBeenCalledTimes(1);
    expect(onBaseChanged).not.toHaveBeenCalled();

    // The next read that works is still compared with the base seen first.
    getBranch.mockResolvedValueOnce(branch('origin/main'));
    callback?.(changed());
    await settle();
    expect(onBaseChanged).toHaveBeenCalledExactlyOnceWith(branch('origin/main'), 'feat-a');
  });

  it('takes a first read that failed as no base seen, not as a change', async () => {
    getBranch.mockRejectedValueOnce(new Error('backend gone'));
    const { onBranch, onBaseChanged } = await watch();
    await settle();

    getBranch.mockResolvedValueOnce(branch('origin/main'));
    callback?.(changed());
    await settle();

    expect(onBranch).toHaveBeenCalledExactlyOnceWith(branch('origin/main'));
    expect(onBaseChanged).not.toHaveBeenCalled();
  });

  it('stops listening, and drops a read that was out, when it is stopped', async () => {
    getBranch.mockResolvedValueOnce(branch('origin/feat-a'));
    const { stop, onBranch, onBaseChanged } = await watch();
    await settle();

    const slow = deferred<Branch | null>();
    getBranch.mockReturnValueOnce(slow.promise);
    callback?.(changed());
    await settle();

    stop();
    expect(transportUnlisten).toHaveBeenCalledTimes(1);

    slow.resolve(branch('origin/main'));
    await settle();

    expect(onBranch).toHaveBeenCalledTimes(1);
    expect(onBaseChanged).not.toHaveBeenCalled();
  });
});

describe('baseName', () => {
  it('is the base without origin/ and without padding', async () => {
    const { baseName } = await import('./branchBaseWatch');
    expect(baseName('origin/main')).toBe('main');
    expect(baseName('main')).toBe('main');
    expect(baseName(' origin/feat/a ')).toBe('feat/a');
  });
});
