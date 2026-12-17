// The sidebar's project rows carry their own copy of the status markup, with
// a 12px spinner. Mounts the real sidebar over the real Spinner, with the
// stores behind the rows stood in for, to pin which rows spin and that a row
// scrolled out of the list, or hidden by a search, stops turning and picks up
// again without its row or status node being rebuilt. jsdom lays nothing out,
// so the test says what is in the viewport, as WebKit's observer would.
import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Project } from '../../types';
import { FakeIntersectionObserver } from '../../shared/testStubs/fakeIntersectionObserver';
import type { ProjectStatus, ProjectStatusKind } from './projectStatus';

const data = vi.hoisted(() => ({
  projects: [] as Project[],
  statuses: new Map<string, ProjectStatus>(),
}));

const commandsMock = vi.hoisted(() => ({
  getTagState: vi.fn(async () => ({
    data: { groups: [], tags: [], projectTags: [] },
    revalidating: null,
  })),
  // What a search reads besides names: nothing here, so names decide.
  getProjectSearchIndex: vi.fn(async () => []),
}));

vi.mock('../../commands', () => commandsMock);
vi.mock('../../api/commands', () => commandsMock);
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  isTauri: false,
  listenToEvent: () => () => {},
}));
vi.mock('../../shared/persistentStore', () => ({
  getStoreValue: vi.fn(async () => undefined),
  setStoreValue: vi.fn(async () => {}),
}));
vi.mock('../../stores/projectsData.svelte', () => ({
  projectsDataStore: {
    get projects() {
      return data.projects;
    },
    get liveProjects() {
      return data.projects;
    },
    homeRepos: [],
    branchesByProject: new Map(),
    reposByProject: new Map(),
    repoCountsByProject: new Map(),
    deletingProjectNames: new Map(),
    transferringProjects: new Map(),
    loading: false,
    loaded: true,
    error: null,
    isProjectDeleting: () => false,
    isProjectHydrated: () => true,
    ensureProjectsHydrated: async () => {},
    ensureHomeReposLoaded: async () => {},
  },
}));
vi.mock('../layout/navigation.svelte', () => ({
  navigation: { projectLayer: null },
  selectProject: vi.fn(),
  selectBoard: vi.fn(),
  goHome: vi.fn(),
  showAllRepos: vi.fn(),
  openSettings: vi.fn(),
  onViewHidden: () => {},
  followWhileVisible: (read: () => string) => ({
    get current() {
      return read();
    },
  }),
}));
vi.mock('../../stores/projectRunActions.svelte', () => ({
  projectRunActionsStore: { hydrateFromProjectBranches: async () => {} },
}));
vi.mock('./projectStatus', () => ({
  getProjectStatus: (projectId: string) =>
    data.statuses.get(projectId) ?? { kind: 'idle', runningCount: 0, runActionPhase: null },
}));
vi.mock('./workspaceLifecycle.svelte', () => ({
  workspaceLifecycle: { getWorktreeErrors: () => new Map() },
}));
vi.mock('./projectActions.svelte', () => ({
  projectActions: { markProjectUnread: vi.fn(), requestRemoveProject: vi.fn() },
}));
vi.mock('./ProjectTransferMenuItem.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./PinnedRepoCards.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));

import ProjectsSidebar from './ProjectsSidebar.svelte';
import { projectsListViewState } from './projectsListViewState.svelte';

function project(id: string): Project {
  return {
    id,
    name: `Project ${id}`,
    githubRepo: null,
    location: 'local',
    subpath: null,
    createdAt: 1,
    updatedAt: 1,
  };
}

function status(
  kind: ProjectStatusKind,
  runActionPhase: ProjectStatus['runActionPhase'] = null
): ProjectStatus {
  return { kind, runningCount: kind === 'running' ? 1 : 0, runActionPhase };
}

let component: ReturnType<typeof mount> | null = null;
let host: HTMLElement;
let fades: Element[] = [];

async function mountSidebar() {
  component = mount(ProjectsSidebar, { target: host });
  flushSync();
  await tick();
  flushSync();
}

async function search(query: string) {
  projectsListViewState.searchQuery = query;
  flushSync();
  await tick();
  flushSync();
}

function row(projectId: string): HTMLElement {
  const found = host.querySelector<HTMLElement>(`.project-row[data-project-id="${projectId}"]`);
  if (!found) throw new Error(`no row for ${projectId}`);
  return found;
}
const statusNode = (projectId: string) =>
  row(projectId).querySelector<HTMLElement>('.row-status > *');
const rotor = (projectId: string) => row(projectId).querySelector<HTMLElement>('.spinner-rotor');
const wave = (projectId: string) =>
  row(projectId).querySelector<HTMLElement>('.sine-wave-container');
const spins = (projectId: string) => rotor(projectId)?.classList.contains('spinning') ?? null;
/** The stationary box a row's spinner is watched by. */
const box = (projectId: string) => row(projectId).querySelector<HTMLElement>('.spinner')!;
/** Whether a search has taken the row out of the list. */
const hiddenBySearch = (projectId: string) => row(projectId).closest('[hidden]') !== null;

function sight(intersecting: boolean, ...projectIds: string[]) {
  FakeIntersectionObserver.report(intersecting, ...projectIds.map(box));
  flushSync();
}

beforeEach(() => {
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  FakeIntersectionObserver.install();
  // The wave draws on animation frames; nothing here watches it move.
  vi.stubGlobal('requestAnimationFrame', () => 1);
  vi.stubGlobal('cancelAnimationFrame', () => {});
  // jsdom has no Web Animations: a fade that starts is counted, not run.
  fades = [];
  Element.prototype.animate = function (this: Element) {
    fades.push(this);
    return { cancel() {}, onfinish: null, currentTime: 0, effect: {} } as unknown as Animation;
  };
  data.projects = [project('p1'), project('p2'), project('p3')];
  data.statuses = new Map();
  projectsListViewState.searchQuery = '';
  host = document.createElement('div');
  document.body.appendChild(host);
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  flushSync();
  host.remove();
  projectsListViewState.searchQuery = '';
  delete (Element.prototype as Partial<Element>).animate;
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
  vi.unstubAllGlobals();
});

describe('ProjectsSidebar row status spinner', () => {
  it.each(['running', 'backgroundHold', 'transferring', 'runAction'] as const)(
    'gives a %s project a 12px spinner and an idle one none',
    async (kind) => {
      data.statuses.set('p1', status(kind));
      await mountSidebar();

      // The size it asks for: its SVG's attributes, which a host may override.
      const svg = rotor('p1')!.querySelector('svg')!;
      expect([svg.getAttribute('width'), svg.getAttribute('height')]).toEqual(['12', '12']);
      expect(wave('p1')).toBeNull();
      expect(rotor('p2')).toBeNull();
      expect(rotor('p3')).toBeNull();
    }
  );

  it('shows the wave beside the spinner while a run action runs under a busy project', async () => {
    data.statuses.set('p1', status('running', 'running'));
    data.statuses.set('p2', status('idle', 'running'));
    await mountSidebar();

    expect(wave('p1')).not.toBeNull();
    expect(rotor('p1')).not.toBeNull();
    // A run action on its own is the wave alone.
    expect(wave('p2')).not.toBeNull();
    expect(rotor('p2')).toBeNull();
  });

  it('holds each row still until that row is seen', async () => {
    data.statuses.set('p1', status('running'));
    data.statuses.set('p3', status('backgroundHold'));
    await mountSidebar();
    expect([spins('p1'), spins('p3')]).toEqual([false, false]);

    // p3 is below the fold of the list.
    sight(true, 'p1');
    sight(false, 'p3');
    expect([spins('p1'), spins('p3')]).toEqual([true, false]);

    sight(true, 'p3');
    expect([spins('p1'), spins('p3')]).toEqual([true, true]);
  });

  it('pauses a row scrolled out of the list and resumes it on the same nodes', async () => {
    data.statuses.set('p1', status('running'));
    await mountSidebar();
    sight(true, 'p1');
    const before = { row: row('p1'), status: statusNode('p1'), rotor: rotor('p1') };

    sight(false, 'p1');
    expect(spins('p1')).toBe(false);
    sight(true, 'p1');
    expect(spins('p1')).toBe(true);

    expect(row('p1')).toBe(before.row);
    expect(statusNode('p1')).toBe(before.status);
    expect(rotor('p1')).toBe(before.rotor);
    expect(fades).toEqual([]);
  });

  it('pauses the spinner of a row a search hides and resumes it when the search is cleared', async () => {
    data.statuses.set('p1', status('running'));
    data.statuses.set('p2', status('running'));
    await mountSidebar();
    sight(true, 'p1', 'p2');
    const before = { row: row('p1'), status: statusNode('p1'), rotor: rotor('p1') };

    await search('p2');
    expect(hiddenBySearch('p1')).toBe(true);
    expect(hiddenBySearch('p2')).toBe(false);
    // The hidden row is display: none, which the observer reports as gone.
    sight(false, 'p1');
    expect([spins('p1'), spins('p2')]).toEqual([false, true]);

    await search('');
    expect(hiddenBySearch('p1')).toBe(false);
    sight(true, 'p1');
    expect([spins('p1'), spins('p2')]).toEqual([true, true]);

    // The row was hidden, not rebuilt, and its status did not fade in again.
    expect(row('p1')).toBe(before.row);
    expect(statusNode('p1')).toBe(before.status);
    expect(rotor('p1')).toBe(before.rotor);
    expect(fades).toEqual([]);
  });

  it('watches one box per spinning row and none once the sidebar is gone', async () => {
    data.statuses.set('p1', status('running'));
    data.statuses.set('p2', status('transferring'));
    await mountSidebar();
    const watched = () =>
      FakeIntersectionObserver.live.flatMap((observer) =>
        [...observer.observed].filter((element) => element.classList.contains('spinner'))
      );
    expect(watched()).toEqual([box('p1'), box('p2')]);

    unmount(component!);
    component = null;
    flushSync();
    expect(watched()).toEqual([]);
  });
});
