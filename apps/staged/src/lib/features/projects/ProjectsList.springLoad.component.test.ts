// A file drag from the OS that rests on a project's card in the home grid
// opens that project, as a click on the card would, so the drag can carry
// on to one of the project's branch cards. Mounts the real grid over the
// real file-drag service and dwell tracker, with the stores behind the cards
// stood in for and the page's other parts stubbed; the native event source
// is fed what Tauri's webview listener delivers
// (branches/testStubs/nativeFileDrag). This is the grid's wiring: which
// element is a target, which project it opens, and through what.
import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Project } from '../../types';
import { SPRING_LOAD_DELAY_MS, SPRING_LOAD_GRACE_MS } from '../../shared/springLoad';
import {
  nativeFileDrag,
  springLoadHighlight,
  type NativeWebview,
} from '../branches/testStubs/nativeFileDrag';

const webview = vi.hoisted(() => ({ handler: null }) as NativeWebview);
const data = vi.hoisted(() => ({
  projects: [] as Project[],
  deleting: new Map<string, string>(),
}));
const nav = vi.hoisted(() => ({
  selectProject: vi.fn<(projectId: string) => void>(),
}));
const commandsMock = vi.hoisted(() => ({
  getTagState: vi.fn(async () => ({
    data: { groups: [], tags: [], projectTags: [] },
    revalidating: null,
  })),
}));

vi.mock('../../commands', () => commandsMock);
vi.mock('../../api/commands', () => commandsMock);
// The service listens only in the desktop app.
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  isTauri: true,
  listenToEvent: () => () => {},
}));
vi.mock('@tauri-apps/api/webview', async () =>
  (await import('../branches/testStubs/nativeFileDrag')).webviewModuleMock(webview)
);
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
    get deletingProjectNames() {
      return data.deleting;
    },
    transferringProjects: new Map(),
    loading: false,
    loaded: true,
    error: null,
    isProjectDeleting: (projectId: string) => data.deleting.has(projectId),
    isProjectHydrated: () => true,
    ensureLoaded: async () => {},
    ensureProjectsHydrated: async () => {},
    ensureHomeReposLoaded: async () => {},
  },
}));
vi.mock('../layout/navigation.svelte', () => ({
  navigation: { projectLayer: null },
  selectProject: nav.selectProject,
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
vi.mock('../../stores/projectState.svelte', () => ({
  projectStateStore: { isUnread: () => false, getRunningSessionTypes: () => [] },
}));
vi.mock('../../stores/repoBadges.svelte', () => ({ repoBadgeStore: { lookup: () => null } }));
vi.mock('./projectStatus', () => ({
  getProjectStatus: (projectId: string, deleting?: Map<string, string>) => ({
    kind: deleting?.has(projectId) ? 'deleting' : 'idle',
    runningCount: 0,
    runActionPhase: null,
  }),
}));
vi.mock('./workspaceLifecycle.svelte', () => ({
  workspaceLifecycle: { getWorktreeErrors: () => new Map() },
}));
vi.mock('./projectActions.svelte', () => ({
  projectActions: { markProjectUnread: vi.fn(), requestRemoveProject: vi.fn() },
}));
vi.mock('./projectSearchIndex.svelte', () => ({
  projectSearchIndex: { ensureLoaded: () => {}, entries: new Map(), loaded: true },
}));
// The page around the grid: none of it is a spring-load target.
vi.mock('./NewProjectModal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./SplashScreen.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./ProjectCardMenuContent.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock(
  './ProjectCardStatusIndicator.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('./ProjectFilterChips.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./ProjectSortMenu.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./ProjectsViewToggle.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../board/ProjectsBoard.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../board/BoardToolbar.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../layout/TopBarPortal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));

import ProjectsList from './ProjectsList.svelte';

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

const drag = nativeFileDrag(webview);
let component: ReturnType<typeof mount> | null = null;
let host: HTMLElement;

async function mountGrid() {
  component = mount(ProjectsList, { target: host });
  flushSync();
  await tick();
  flushSync();
  await drag.listening();
}

function card(projectId: string): HTMLElement {
  const found = host.querySelector<HTMLElement>(`.project-card[data-project-id="${projectId}"]`);
  if (!found) throw new Error(`no card for ${projectId}`);
  return found;
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] });
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  data.projects = [project('p1'), project('p2'), project('p3')];
  data.deleting = new Map();
  nav.selectProject.mockClear();
  drag.install();
  host = document.createElement('div');
  document.body.appendChild(host);
});

afterEach(() => {
  drag.uninstall();
  if (component) unmount(component);
  component = null;
  host.remove();
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
  vi.useRealTimers();
});

describe('ProjectsList grid cards under a file drag', () => {
  it('opens the project of the card a file drag has rested on', async () => {
    await mountGrid();
    const p2 = card('p2');

    // The drag is over the card's name, inside the card.
    drag.enterOver(p2.querySelector('.card-header span') ?? p2);
    expect(springLoadHighlight(p2)).toBeNull();
    drag.hold(SPRING_LOAD_GRACE_MS);
    expect(springLoadHighlight(p2)).toBe('on');
    expect(springLoadHighlight(card('p1'))).toBeNull();
    drag.hold(SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS - 50);
    expect(nav.selectProject).not.toHaveBeenCalled();

    drag.hold(50);
    expect(nav.selectProject).toHaveBeenCalledExactlyOnceWith('p2');
    expect(springLoadHighlight(p2)).toBeNull();
  });

  it('opens nothing between the cards, and the card the drag is carried to', async () => {
    await mountGrid();

    // The grid's own space is no target.
    drag.enterOver(host.querySelector('.projects-grid'));
    drag.hold(2 * SPRING_LOAD_DELAY_MS);
    expect(nav.selectProject).not.toHaveBeenCalled();

    drag.carryOver(card('p3'));
    drag.hold(SPRING_LOAD_DELAY_MS);
    expect(nav.selectProject).toHaveBeenCalledExactlyOnceWith('p3');
  });

  it('leaves the card of a project that is being deleted shut', async () => {
    await mountGrid();
    // The card goes on confirm, so this is the moment before it does.
    data.deleting.set('p1', 'Project p1');

    drag.enterOver(card('p1'));
    drag.hold(2 * SPRING_LOAD_DELAY_MS);
    expect(springLoadHighlight(card('p1'))).toBeNull();
    expect(nav.selectProject).not.toHaveBeenCalled();
  });
});
