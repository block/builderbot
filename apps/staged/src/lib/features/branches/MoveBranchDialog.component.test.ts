import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, Project } from '../../types';

// The move dialog's stack warning, in the real dialog chrome: a move takes
// one branch, so a branch in a stack is told which branches stay behind.
// The wording is `moveStackWarning`'s, tested in moveBranchTarget.test.ts;
// this covers that the dialog reads the project's branch list for it, and
// that the move is still offered.

const store = vi.hoisted(() => ({
  projects: [] as Project[],
  branchesByProject: new Map<string, Branch[]>(),
  ensureProjectsHydrated: vi.fn(async () => {}),
}));

vi.mock('../../stores/projectsData.svelte', () => ({
  projectsDataStore: {
    get projects() {
      return store.projects;
    },
    get liveProjects() {
      return store.projects;
    },
    get branchesByProject() {
      return store.branchesByProject;
    },
    // Fetched and empty: a destination with no repos can take any branch.
    reposByProject: new Map([['p2', []]]),
    ensureProjectsHydrated: store.ensureProjectsHydrated,
  },
}));
vi.mock(
  '../projects/ProjectRowContent.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);

import MoveBranchDialog from './MoveBranchDialog.svelte';

function project(id: string, name: string): Project {
  return {
    id,
    name,
    githubRepo: null,
    location: 'local',
    subpath: null,
    createdAt: 0,
    updatedAt: 0,
  };
}

function stacked(id: string, parentBranchId: string | null, position: number): Branch {
  return {
    id,
    projectId: 'p1',
    projectRepoId: 'r1',
    branchName: id,
    baseBranch: parentBranchId ? `origin/${parentBranchId}` : 'origin/main',
    branchType: 'local',
    createdAt: position,
    stack: { parentBranchId, externalBase: null, depth: 0, position, cycle: false },
  } as Branch;
}

const parent = stacked('feat-a', null, 0);
const middle = stacked('feat-b', 'feat-a', 1);
const child = stacked('feat-c', 'feat-b', 2);
const solo = stacked('solo', null, 3);

let component: ReturnType<typeof mount> | null = null;
let target: HTMLElement;

/** bits-ui focuses the dialog on a 0 ms timer after it opens; let it, then render. */
async function settle() {
  await new Promise((resolve) => setTimeout(resolve, 30));
  await tick();
  flushSync();
}

async function openFor(branch: Branch, onMove = vi.fn()) {
  component = mount(MoveBranchDialog, { target, props: { open: true, branch, onMove } });
  flushSync();
  await settle();
  return onMove;
}

function warning(): string | null {
  const found = document.querySelector<HTMLElement>('[data-move-stack-warning]');
  return found ? (found.textContent ?? '').replace(/\s+/g, ' ').trim() : null;
}

beforeEach(() => {
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      disconnect() {}
      unobserve() {}
    }
  );
  store.projects = [project('p1', 'Alpha'), project('p2', 'Beta')];
  store.branchesByProject = new Map([['p1', [solo, child, middle, parent]]]);
  target = document.createElement('div');
  document.body.appendChild(target);
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  target.remove();
  vi.unstubAllGlobals();
});

describe('MoveBranchDialog, for a branch in a stack', () => {
  it('says nothing about stacks for a branch that is in none', async () => {
    await openFor(solo);

    expect(document.querySelector('[role="dialog"]')?.textContent).toContain('Move to Project');
    expect(warning()).toBeNull();
  });

  it('warns that the parent and the children stay behind', async () => {
    await openFor(middle);

    expect(warning()).toBe(
      "This branch is stacked on 'feat-a', which stays in Alpha. 'feat-c' is stacked on this branch. It stays in Alpha, stacked on a branch that project no longer has. Only this branch moves, and it keeps 'feat-a' as its base."
    );
  });

  it("reads the stack off the project's list, not off the branch it was given", async () => {
    // A branch a command returned on its own carries no link.
    await openFor({ ...child, stack: undefined });

    expect(warning()).toContain("This branch is stacked on 'feat-b', which stays in Alpha.");
  });

  it('still moves the branch', async () => {
    const onMove = await openFor(middle);

    const row = document.querySelector<HTMLButtonElement>('[role="radio"]');
    row!.click();
    flushSync();
    const move = [...document.querySelectorAll('button')].find(
      (button) => button.textContent?.trim() === 'Move'
    );
    expect(move?.disabled).toBe(false);
    move!.click();
    flushSync();
    await settle();

    expect(onMove).toHaveBeenCalledExactlyOnceWith('p2');
  });
});
