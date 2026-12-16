import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, BranchChangedEvent, FileDiff, FileDiffSummary } from '../../types';

/**
 * An open diff viewer and a base that changes under it.
 *
 * A branch-scope diff is taken against the branch's base, and the backend
 * reads the stored base on every call. A viewer that kept the file list it
 * loaded when it opened would show that list beside files diffed against
 * the new base. These tests drive the real state with a fake backend that
 * answers by the base it holds at the time of the call, as the app does.
 *
 * The state uses runes, so this runs in the component project.
 */

const mocks = vi.hoisted(() => ({
  getDiffFiles: vi.fn(),
  getFileDiff: vi.fn(),
  getBranch: vi.fn(),
  invalidateCacheByArgs: vi.fn(),
  listeners: [] as Array<(event: BranchChangedEvent) => void>,
  unlisten: vi.fn(),
}));

vi.mock('../../api/commands', () => ({
  getDiffFiles: mocks.getDiffFiles,
  getFileDiff: mocks.getFileDiff,
  getBranch: mocks.getBranch,
}));
vi.mock('../../cache', () => ({ invalidateCacheByArgs: mocks.invalidateCacheByArgs }));
vi.mock('../../transport', () => ({
  listenToEvent: (_event: string, cb: (event: BranchChangedEvent) => void) => {
    mocks.listeners.push(cb);
    return mocks.unlisten;
  },
}));

import { createDiffViewerState } from './diffViewerState.svelte';

const BRANCH_ID = 'branch-b';

/** The files the branch's diff has against each base. */
const FILES_BY_BASE: Record<string, string[]> = {
  // On its parent: the branch's own two files.
  'feat-a': ['own.ts', 'shared.ts'],
  // On main: the parent's file as well, listed first.
  main: ['parent.ts', 'own.ts', 'shared.ts'],
  // On a base that has one of them already.
  release: ['shared.ts'],
};

/** The backend: one stored base, read on every call. */
let storedBase: string;
/** Each call the state made, in order. */
let calls: string[];

function branch(): Branch {
  return { id: BRANCH_ID, branchName: 'feat-b', baseBranch: `origin/${storedBase}` } as Branch;
}

function summaries(base: string): FileDiffSummary[] {
  return FILES_BY_BASE[base].map((path) => ({ before: path, after: path }));
}

function diffAgainst(base: string, path: string): FileDiff {
  return {
    before: { path, content: { type: 'text', lines: [`${path} on ${base}`] } },
    after: { path, content: { type: 'text', lines: [`${path} on feat-b`] } },
    alignments: [],
  } as unknown as FileDiff;
}

/** Which base a diff the state holds was taken against. */
function baseOf(diff: FileDiff | null | undefined): string | null {
  const line = (diff?.before as { content?: { lines?: string[] } } | null)?.content?.lines?.[0];
  return line ? line.split(' on ')[1] : null;
}

function paths(files: FileDiffSummary[]): string[] {
  return files.map((file) => file.after ?? file.before ?? '');
}

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function settle() {
  for (let i = 0; i < 20; i += 1) await Promise.resolve();
}

/** Any store write on the branch publishes this. */
function publishBranchChanged(branchId: string | null = BRANCH_ID) {
  for (const listener of mocks.listeners) {
    listener({ branchId, projectId: branchId === null ? null : 'project-1' });
  }
}

/** The base is written, by the poll, "Change Base" or "Link anyway". */
async function changeBaseTo(base: string) {
  storedBase = base;
  publishBranchChanged();
  await settle();
}

async function open(
  scope: 'branch' | 'commit' | 'worktree' = 'branch',
  options: Parameters<typeof createDiffViewerState>[3] = {}
) {
  const viewer = createDiffViewerState(
    BRANCH_ID,
    scope,
    scope === 'commit' ? 'c0ffee' : undefined,
    options
  );
  await settle();
  return viewer;
}

beforeEach(() => {
  storedBase = 'feat-a';
  calls = [];
  mocks.listeners.length = 0;
  mocks.unlisten.mockReset();

  mocks.getBranch.mockReset().mockImplementation(async () => branch());
  mocks.invalidateCacheByArgs
    .mockReset()
    .mockImplementation(async (command: string, args: Record<string, unknown>) => {
      calls.push(`invalidate ${command} ${JSON.stringify(args)}`);
    });
  mocks.getDiffFiles
    .mockReset()
    .mockImplementation(
      async (_branchId: string, _commitSha: string | undefined, scope: string) => {
        calls.push(`files ${scope} on ${storedBase}`);
        return {
          data: { commitSha: 'head-sha', files: summaries(storedBase) },
          revalidating: null,
        };
      }
    );
  mocks.getFileDiff
    .mockReset()
    .mockImplementation(
      async (_branchId: string, _commitSha: string, scope: string, path: string) => {
        calls.push(`diff ${scope} ${path} on ${storedBase}`);
        if (!FILES_BY_BASE[storedBase].includes(path)) throw new Error('File not found in diff');
        return { data: diffAgainst(storedBase, path), revalidating: null };
      }
    );
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe('a branch-scope viewer whose base changes', () => {
  it('reads the file list and the file on screen again, against the new base', async () => {
    const viewer = await open();
    expect(paths(viewer.state.files)).toEqual(['own.ts', 'shared.ts']);
    expect(viewer.state.selectedFile).toBe('own.ts');
    expect(baseOf(viewer.getCurrentDiff())).toBe('feat-a');

    // The parent is merged and GitHub retargets the pull request.
    await changeBaseTo('main');

    // The list is the one against main, which has the parent's file too.
    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);
    // The file on screen is still the one on screen, diffed against main.
    expect(viewer.state.selectedFile).toBe('own.ts');
    expect(baseOf(viewer.getCurrentDiff())).toBe('main');
    expect(viewer.state.loading).toBe(false);
    expect(viewer.state.loadingFile).toBeNull();
    expect(viewer.state.error).toBeNull();

    // Nothing the viewer holds is from the old base, and a file opened now
    // is from the same base as the list.
    await viewer.selectFile('shared.ts');
    await viewer.selectFile('parent.ts');
    expect([...viewer.state.diffCache.values()].map(baseOf)).toEqual(['main', 'main', 'main']);
  });

  it('does not keep a file diffed against the old base in its cache', async () => {
    const viewer = await open();
    await viewer.selectFile('shared.ts');
    await viewer.selectFile('own.ts');
    expect([...viewer.state.diffCache.keys()]).toEqual(['own.ts', 'shared.ts']);

    await changeBaseTo('main');

    // Only the file on screen was read again; the other is asked for when
    // it is opened, and not served from before the change.
    expect([...viewer.state.diffCache.keys()]).toEqual(['own.ts']);
    await viewer.selectFile('shared.ts');
    expect(baseOf(viewer.getCurrentDiff())).toBe('main');
  });

  it('goes from one whole diff to the other, never through a list and a file from two bases', async () => {
    const viewer = await open();

    const list = deferred();
    const file = deferred();
    mocks.getDiffFiles.mockImplementationOnce(async () => {
      await list.promise;
      return { data: { commitSha: 'head-sha', files: summaries('main') }, revalidating: null };
    });
    mocks.getFileDiff.mockImplementationOnce(async (_b: string, _c: string, _s: string, path) => {
      await file.promise;
      return { data: diffAgainst('main', path), revalidating: null };
    });
    await changeBaseTo('main');

    // The new list is out: the old diff is whole on screen.
    expect(paths(viewer.state.files)).toEqual(['own.ts', 'shared.ts']);
    expect(baseOf(viewer.getCurrentDiff())).toBe('feat-a');

    // The new list is in and the file is out: still the old diff, whole.
    list.resolve();
    await settle();
    expect(paths(viewer.state.files)).toEqual(['own.ts', 'shared.ts']);
    expect(baseOf(viewer.getCurrentDiff())).toBe('feat-a');

    file.resolve();
    await settle();
    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);
    expect(baseOf(viewer.getCurrentDiff())).toBe('main');
  });

  it('selects the first file when the new diff no longer has the one on screen', async () => {
    const viewer = await open();
    expect(viewer.state.selectedFile).toBe('own.ts');

    await changeBaseTo('release');

    expect(paths(viewer.state.files)).toEqual(['shared.ts']);
    expect(viewer.state.selectedFile).toBe('shared.ts');
    expect(baseOf(viewer.getCurrentDiff())).toBe('release');
    // The file that is gone was not asked for: the app answers "File not
    // found in diff" for it.
    expect(calls.filter((call) => call.startsWith('diff') && call.endsWith('release'))).toEqual([
      'diff branch shared.ts on release',
    ]);
  });

  it('keeps a selection that is not the first file', async () => {
    const viewer = await open();
    await viewer.selectFile('shared.ts');

    await changeBaseTo('main');

    expect(viewer.state.selectedFile).toBe('shared.ts');
    expect(baseOf(viewer.getCurrentDiff())).toBe('main');
  });

  it('shows no file for a diff that became empty', async () => {
    FILES_BY_BASE.empty = [];
    const viewer = await open();

    await changeBaseTo('empty');
    delete FILES_BY_BASE.empty;

    expect(viewer.state.files).toEqual([]);
    expect(viewer.state.selectedFile).toBeNull();
    expect(viewer.getCurrentDiff()).toBeNull();
    expect(viewer.state.error).toBeNull();
  });

  it('drops the cached copies for the branch before it reads', async () => {
    await open();
    calls = [];

    await changeBaseTo('main');

    expect(calls).toEqual([
      `invalidate get_diff_files {"branchId":"${BRANCH_ID}"}`,
      `invalidate get_file_diff {"branchId":"${BRANCH_ID}"}`,
      'files branch on main',
      'diff branch own.ts on main',
    ]);
  });

  it('passes over a cached copy that is served all the same', async () => {
    const viewer = await open();

    // The cache answers with what it had and revalidates behind it.
    mocks.getDiffFiles.mockImplementationOnce(async () => ({
      data: { commitSha: 'head-sha', files: summaries('feat-a') },
      revalidating: Promise.resolve({ commitSha: 'head-sha', files: summaries('main') }),
    }));
    mocks.getFileDiff.mockImplementationOnce(async (_b: string, _c: string, _s: string, path) => ({
      data: diffAgainst('feat-a', path),
      revalidating: Promise.resolve(diffAgainst('main', path)),
    }));
    await changeBaseTo('main');

    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);
    expect(baseOf(viewer.getCurrentDiff())).toBe('main');
  });

  it('follows only the newest base when two changes arrive together', async () => {
    const viewer = await open();

    const slowList = deferred();
    mocks.getDiffFiles.mockImplementationOnce(async () => {
      const files = summaries(storedBase);
      await slowList.promise;
      return { data: { commitSha: 'head-sha', files }, revalidating: null };
    });
    await changeBaseTo('release');
    // The list against `release` is still out when the base moves again.
    await changeBaseTo('main');
    slowList.resolve();
    await settle();

    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);
    expect(baseOf(viewer.getCurrentDiff())).toBe('main');
  });

  it('reports a reload that failed and shows nothing from the old base', async () => {
    const viewer = await open();

    mocks.getDiffFiles.mockImplementationOnce(async () => {
      throw new Error('workspace unreachable');
    });
    await changeBaseTo('main');

    expect(viewer.state.error).toBe('workspace unreachable');
    expect(viewer.state.files).toEqual([]);
    expect(viewer.state.diffCache.size).toBe(0);
    expect(viewer.state.loading).toBe(false);
  });

  it('drops a first load that was still out, and stops showing it as loading', async () => {
    const firstList = deferred();
    mocks.getDiffFiles.mockImplementationOnce(async () => {
      const files = summaries(storedBase);
      await firstList.promise;
      return { data: { commitSha: 'head-sha', files }, revalidating: null };
    });
    const viewer = await open();
    expect(viewer.state.loading).toBe(true);

    await changeBaseTo('main');
    expect(viewer.state.loading).toBe(false);
    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);

    // The list against the old base lands late and is not shown.
    firstList.resolve();
    await settle();
    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);
    expect(baseOf(viewer.getCurrentDiff())).toBe('main');
  });

  it('is left alone by a branch change that keeps the base', async () => {
    const viewer = await open();
    calls = [];

    // A rename, a pull request status, a session: all publish the branch.
    publishBranchChanged();
    publishBranchChanged(null);
    await settle();

    expect(calls).toEqual([]);
    expect(paths(viewer.state.files)).toEqual(['own.ts', 'shared.ts']);
  });

  it('is left alone by a change to another branch', async () => {
    await open();
    mocks.getBranch.mockClear();

    storedBase = 'main';
    publishBranchChanged('branch-c');
    await settle();

    expect(mocks.getBranch).not.toHaveBeenCalled();
  });
});

describe('the hooks around a base change', () => {
  it('waits for beforeBaseReload before it reads anything', async () => {
    const flushed = deferred();
    const beforeBaseReload = vi.fn(() => flushed.promise);
    const viewer = await open('branch', { beforeBaseReload });
    calls = [];

    await changeBaseTo('main');
    expect(beforeBaseReload).toHaveBeenCalledTimes(1);
    expect(calls).toEqual([]);
    expect(paths(viewer.state.files)).toEqual(['own.ts', 'shared.ts']);

    flushed.resolve();
    await settle();
    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);
  });

  it('reloads all the same when beforeBaseReload fails', async () => {
    const viewer = await open('branch', {
      beforeBaseReload: () => Promise.reject(new Error('comment not saved')),
    });

    await changeBaseTo('main');

    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);
  });

  it('tells onBaseChanged the branch as it is now and the base it had', async () => {
    const onBaseChanged = vi.fn();
    await open('branch', { onBaseChanged });
    expect(onBaseChanged).not.toHaveBeenCalled();

    await changeBaseTo('main');

    expect(onBaseChanged).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ id: BRANCH_ID, baseBranch: 'origin/main' }),
      'feat-a'
    );
  });
});

describe('scopes that do not read the base', () => {
  it.each(['commit', 'worktree'] as const)(
    'does not reload a %s diff, and still says the base changed',
    async (scope) => {
      const onBaseChanged = vi.fn();
      const beforeBaseReload = vi.fn(async () => {});
      const viewer = await open(scope, { onBaseChanged, beforeBaseReload });
      const before = [...viewer.state.diffCache.values()];
      calls = [];

      await changeBaseTo('main');

      expect(onBaseChanged).toHaveBeenCalledTimes(1);
      expect(beforeBaseReload).not.toHaveBeenCalled();
      expect(calls).toEqual([]);
      expect([...viewer.state.diffCache.values()]).toEqual(before);
    }
  );

  it('reads the branch diff against the new base when the viewer switches to it later', async () => {
    const viewer = await open('commit');
    await changeBaseTo('main');

    await viewer.switchContext('branch');
    await settle();

    expect(paths(viewer.state.files)).toEqual(['parent.ts', 'own.ts', 'shared.ts']);
    expect(baseOf(viewer.getCurrentDiff())).toBe('main');
  });
});

describe('the branch the viewer holds', () => {
  it('is the branch as last read', async () => {
    const viewer = createDiffViewerState(BRANCH_ID, 'branch');
    expect(viewer.state.branch).toBeNull();
    await settle();
    expect(viewer.state.branch?.baseBranch).toBe('origin/feat-a');

    await changeBaseTo('main');
    expect(viewer.state.branch?.baseBranch).toBe('origin/main');
  });

  it('is not read again once the viewer is disposed', async () => {
    const viewer = await open();
    calls = [];
    mocks.getBranch.mockClear();

    viewer.dispose();
    expect(mocks.unlisten).toHaveBeenCalledTimes(1);

    // A listener the transport has not dropped yet still does nothing.
    const slow = deferred<Branch | null>();
    mocks.getBranch.mockImplementationOnce(() => slow.promise);
    await changeBaseTo('main');
    slow.resolve(branch());
    await settle();

    expect(calls).toEqual([]);
    expect(paths(viewer.state.files)).toEqual(['own.ts', 'shared.ts']);
  });
});
