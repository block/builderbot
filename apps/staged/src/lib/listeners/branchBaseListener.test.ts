import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, BranchBaseChangedEvent } from '../types';

/**
 * The `branch-base-changed` listener: a base the PR status poll moved to
 * follow GitHub is applied without asking, so it is announced with a toast
 * in every client, whichever view is open.
 */

let callback: ((event: BranchBaseChangedEvent) => void) | undefined;
let listenedEvent: string | undefined;
let transportUnlisten: ReturnType<typeof vi.fn>;
let info: ReturnType<typeof vi.fn>;
let branchesByProject: Map<string, Branch[]>;

function branch(id: string, branchName: string): Branch {
  return { id, branchName } as Branch;
}

function baseChange(overrides: Partial<BranchBaseChangedEvent> = {}): BranchBaseChangedEvent {
  return {
    branchId: 'branch-b',
    prNumber: 12,
    from: 'feat-a',
    to: 'main',
    source: 'github',
    ...overrides,
  };
}

async function startListening() {
  const { listenForBranchBaseChanges } = await import('./branchBaseListener');
  return listenForBranchBaseChanges();
}

beforeEach(() => {
  vi.resetModules();
  callback = undefined;
  listenedEvent = undefined;
  transportUnlisten = vi.fn();
  info = vi.fn();
  branchesByProject = new Map([
    ['project-1', [branch('branch-a', 'feat-a'), branch('branch-b', 'feat-b')]],
    ['project-2', [branch('branch-c', 'other')]],
  ]);

  vi.doMock('../transport', () => ({
    listenToEvent: (event: string, cb: (event: BranchBaseChangedEvent) => void) => {
      listenedEvent = event;
      callback = cb;
      return transportUnlisten;
    },
  }));
  vi.doMock('svelte-sonner', () => ({ toast: { info } }));
  vi.doMock('../stores/projectsData.svelte', () => ({
    projectsDataStore: {
      get branchesByProject() {
        return branchesByProject;
      },
    },
  }));
});

afterEach(() => {
  vi.doUnmock('../transport');
  vi.doUnmock('svelte-sonner');
  vi.doUnmock('../stores/projectsData.svelte');
});

describe('listenForBranchBaseChanges', () => {
  it('listens for the event the backend sends and hands back its unlisten', async () => {
    const unlisten = await startListening();

    expect(listenedEvent).toBe('branch-base-changed');
    unlisten();
    expect(transportUnlisten).toHaveBeenCalledTimes(1);
  });

  it('announces a base that followed GitHub, naming the branch', async () => {
    await startListening();

    callback?.(baseChange());

    expect(info).toHaveBeenCalledTimes(1);
    expect(info).toHaveBeenCalledWith('PR #12 now targets main', {
      id: 'branch-base-changed:branch-b',
      description: 'feat-b was based on feat-a. Its base changed to main to match GitHub.',
      duration: 12_000,
    });
  });

  it('finds the branch in whichever project has it', async () => {
    await startListening();

    callback?.(baseChange({ branchId: 'branch-c', from: 'develop' }));

    expect(info.mock.calls[0][1].description).toBe(
      'other was based on develop. Its base changed to main to match GitHub.'
    );
  });

  it('announces a branch this client has not loaded, without a name', async () => {
    branchesByProject = new Map();
    await startListening();

    callback?.(baseChange());

    expect(info).toHaveBeenCalledTimes(1);
    expect(info.mock.calls[0][0]).toBe('PR #12 now targets main');
    expect(info.mock.calls[0][1].description).toBe(
      'The branch was based on feat-a. Its base changed to main to match GitHub.'
    );
  });

  it('replaces the toast for a branch whose base moves again', async () => {
    await startListening();

    callback?.(baseChange());
    callback?.(baseChange({ from: 'main', to: 'release' }));
    callback?.(baseChange({ branchId: 'branch-c' }));

    // Sonner shows one toast per id, so the same id is the replacement.
    expect(info.mock.calls.map(([, options]) => options.id)).toEqual([
      'branch-base-changed:branch-b',
      'branch-base-changed:branch-b',
      'branch-base-changed:branch-c',
    ]);
  });

  it('shows nothing for a change from a source it does not know', async () => {
    await startListening();

    callback?.(baseChange({ source: 'user' }));

    expect(info).not.toHaveBeenCalled();
  });
});
