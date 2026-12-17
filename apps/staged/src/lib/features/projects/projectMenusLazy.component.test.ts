// The home grid and the sidebar mount one context menu per project, and
// both ask for it to be mounted on first use (`ContextMenu.Root lazy`): a
// closed menu that is mounted parks anchor nodes in the portal target, a set
// per project, and that is what made a long list slow to build and to tear
// down. Mounts the real grid and the real sidebar over stood-in stores and
// counts what is parked: it must not grow with the number of projects, and
// a card's or a row's first right-click must still bring its menu up. The
// board's cards have the same guard in ProjectsBoard.component.test.ts, and
// the wrapper its own in context-menu-lazy.component.test.ts.
import { flushSync, mount, tick, unmount, type Component } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Project } from '../../types';

// The projects, held in `$state` (see the store's mock) so the lists built
// from them follow a change between two mounts.
const data = vi.hoisted(() => ({ live: { projects: [] as Project[] } }));
const commandsMock = vi.hoisted(() => ({
  getTagState: vi.fn(async () => ({
    data: { groups: [], tags: [], projectTags: [] },
    revalidating: null,
  })),
}));

vi.mock('../../commands', () => commandsMock);
vi.mock('../../api/commands', () => commandsMock);
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  listenToEvent: () => () => {},
}));
vi.mock('../../shared/persistentStore', () => ({
  getStoreValue: vi.fn(async () => undefined),
  setStoreValue: vi.fn(async () => {}),
}));
vi.mock('../../stores/projectsData.svelte', async () => {
  const { reactiveProps } = await import('../sessions/testStubs/reactiveProps.svelte');
  data.live = reactiveProps({ projects: [] as Project[] });
  return { projectsDataStore: projectsDataStoreMock() };
});
function projectsDataStoreMock() {
  return {
    get projects() {
      return data.live.projects;
    },
    get liveProjects() {
      return data.live.projects;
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
    ensureLoaded: async () => {},
    ensureProjectsHydrated: async () => {},
    ensureHomeReposLoaded: async () => {},
  };
}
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
vi.mock('../../stores/repoBadges.svelte', () => ({ repoBadgeStore: { lookup: () => null } }));
vi.mock('./projectStatus', () => ({
  getProjectStatus: () => ({ kind: 'idle', runningCount: 0, runActionPhase: null }),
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
// The page around the cards and rows. The menus are the real ones, but for
// Transfer, which reads the workspace.
vi.mock('./ProjectTransferMenuItem.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./NewProjectModal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./SplashScreen.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock(
  './ProjectCardStatusIndicator.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('./ProjectFilterChips.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./ProjectSortMenu.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./ProjectsViewToggle.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./PinnedRepoCards.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../board/ProjectsBoard.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../board/BoardToolbar.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../layout/TopBarPortal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));

import ProjectsList from './ProjectsList.svelte';
import ProjectsSidebar from './ProjectsSidebar.svelte';
import { projectsListViewState } from './projectsListViewState.svelte';

function project(index: number): Project {
  return {
    id: `p${index}`,
    name: `Project ${index}`,
    githubRepo: null,
    location: 'local',
    subpath: null,
    createdAt: 1,
    updatedAt: 1,
  };
}

let component: ReturnType<typeof mount> | null = null;
let host: HTMLElement | null = null;

async function settle() {
  for (let i = 0; i < 3; i++) {
    // Long enough for the animation frame bits-ui ends a presence on.
    await new Promise((resolve) => setTimeout(resolve, 20));
    await tick();
    flushSync();
  }
}

/** Mount `view` over `count` projects. */
async function show(view: Component, count: number): Promise<HTMLElement> {
  data.live.projects = Array.from({ length: count }, (_, index) => project(index + 1));
  host = document.createElement('div');
  document.body.appendChild(host);
  component = mount(view, { target: host });
  await settle();
  return host;
}

async function clear() {
  if (component) await unmount(component);
  component = null;
  host?.remove();
  host = null;
  await settle();
}

/**
 * What the mounted view keeps in the portal target (`body` here,
 * `#portal-root` in the app): the anchor nodes bits-ui's portal leaves there
 * for each mounted menu, open or closed. The view's own menus (the sidebar's
 * filter, say) park theirs however many projects there are.
 */
function parked(): number {
  return [...document.body.childNodes].filter((node) => node.nodeType !== Node.ELEMENT_NODE).length;
}

const menus = () => document.querySelectorAll<HTMLElement>('[data-slot="context-menu-content"]');

function itemNames(menu: HTMLElement): string[] {
  return [...menu.querySelectorAll<HTMLElement>('[role="menuitem"]')].map(
    (el) => el.textContent?.trim() ?? ''
  );
}

function rightClick(el: Element) {
  el.dispatchEvent(
    new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 40, clientY: 40 })
  );
}

beforeEach(() => {
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
});

afterEach(async () => {
  await clear();
  projectsListViewState.searchQuery = '';
  vi.restoreAllMocks();
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
});

describe.each([
  { surface: 'the home grid', view: ProjectsList as Component, each: '.project-card' },
  { surface: 'the sidebar', view: ProjectsSidebar as Component, each: '.project-row' },
])('project context menus on $surface', ({ view, each }) => {
  it('parks nothing per project until a menu is opened', async () => {
    const few = await show(view, 3);
    expect(few.querySelectorAll(each)).toHaveLength(3);
    const withFew = parked();
    await clear();

    const many = await show(view, 12);
    expect(many.querySelectorAll(each)).toHaveLength(12);

    // Nine more projects, and nothing more parked for them.
    expect(parked()).toBe(withFew);
    expect(menus()).toHaveLength(0);
  });

  it('mounts a project’s menu on its first right-click, and only that one', async () => {
    const root = await show(view, 3);
    const closed = parked();

    /** Right-click the `index`th project, check its menu, and close it again. */
    async function openAndClose(index: number) {
      rightClick(root.querySelectorAll(each)[index]);
      await settle();
      expect(menus()).toHaveLength(1);
      expect(menus()[0].getAttribute('data-state')).toBe('open');
      expect(itemNames(menus()[0])).toEqual(['Mark as Unread', 'Tags', 'Remove Project']);
      menus()[0].dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
      );
      await vi.waitFor(() => expect(menus()).toHaveLength(0));
      await settle();
    }

    // Closed again, the menu is parked where nothing was before: it had not
    // been mounted with its card or row.
    await openAndClose(1);
    const one = parked() - closed;
    expect(one).toBeGreaterThan(0);

    // And the next project's is another, not one that was already there.
    await openAndClose(2);
    expect(parked() - closed).toBe(2 * one);
  });
});

// A sidebar row is its own menu trigger. A trigger renders a
// `display: contents` wrapper round what it is given unless it is handed the
// element through `child`, and with one round every row WebKit took seconds
// to show a few hundred rows again when a search cleared (measured with
// scripts/board-perf: 0.7 s for 200 rows and 2.5 to 3 s for 500, against
// 0.2 s and 0.3 to 0.7 s without). jsdom cannot time that, so these
// hold the structure: no element between the list and a row, the search's
// `hidden` on the row itself, and the menu closing as it did with the
// wrapper.
describe('the sidebar’s project rows', () => {
  const rows = (root: HTMLElement) => [...root.querySelectorAll<HTMLElement>('.project-row')];

  it('are children of the list, with no element round each', async () => {
    const root = await show(ProjectsSidebar as Component, 6);
    const list = root.querySelector<HTMLElement>('.project-rows')!;

    expect(rows(root)).toHaveLength(6);
    expect([...list.children]).toEqual(rows(root));
    for (const row of rows(root)) {
      // The row is the trigger: the menu's slot and bits-ui's marker are on
      // the button, which is still the Tab stop it was.
      expect(row.tagName).toBe('BUTTON');
      expect(row.getAttribute('data-slot')).toBe('context-menu-trigger');
      expect(row.hasAttribute('data-context-menu-trigger')).toBe(true);
      expect(row.tabIndex).toBe(0);
      expect(row.hasAttribute('tabindex')).toBe(false);
    }
    // Nowhere in the sidebar: a `display: contents` trigger is the wrapper.
    expect(root.querySelector('[data-slot="context-menu-trigger"]:not(.project-row)')).toBeNull();
  });

  it('are hidden by a search on the row itself, and shown again when it clears', async () => {
    const root = await show(ProjectsSidebar as Component, 12);

    projectsListViewState.searchQuery = 'Project 1';
    await settle();

    const shown = rows(root).filter((row) => !row.hidden);
    expect(shown.map((row) => row.dataset.projectId).sort()).toEqual(['p1', 'p10', 'p11', 'p12']);
    // Each row carries its own `hidden`; nothing above a row does.
    for (const row of rows(root)) expect(row.closest('[hidden]')).toBe(row.hidden ? row : null);

    projectsListViewState.searchQuery = '';
    await settle();
    expect(root.querySelectorAll('[hidden]')).toHaveLength(0);
  });

  it('keep their menu open, and acting on its project, when a search hides the row', async () => {
    const root = await show(ProjectsSidebar as Component, 12);
    const row = rows(root).find((el) => el.dataset.projectId === 'p2')!;

    rightClick(row);
    await settle();
    projectsListViewState.searchQuery = 'Project 1';
    await settle();

    expect(row.hidden).toBe(true);
    expect(menus()).toHaveLength(1);
    expect(menus()[0].getAttribute('data-state')).toBe('open');
    const { projectActions } = await import('./projectActions.svelte');
    vi.mocked(projectActions.markProjectUnread).mockClear();
    [...menus()[0].querySelectorAll<HTMLElement>('[role="menuitem"]')]
      .find((el) => el.textContent?.trim() === 'Mark as Unread')!
      .dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    await vi.waitFor(() => expect(menus()).toHaveLength(0));
    expect(vi.mocked(projectActions.markProjectUnread).mock.calls.map(([p]) => p.id)).toEqual([
      'p2',
    ]);
  });

  it('give focus back to what had it when their menu closes, not to the row', async () => {
    // jsdom lays nothing out, and an element with no box is no Tab stop to
    // bits-ui, which focuses a trigger on close only when it is one. Give
    // every element a box, as a browser does.
    vi.spyOn(HTMLElement.prototype, 'getClientRects').mockImplementation(
      () => [new DOMRect(0, 0, 10, 10)] as unknown as DOMRectList
    );
    const root = await show(ProjectsSidebar as Component, 3);
    const field = root.querySelector<HTMLInputElement>('.search-field input')!;
    field.focus();

    rightClick(rows(root)[1]);
    await settle();
    expect(menus()[0].contains(document.activeElement)).toBe(true);
    menus()[0].dispatchEvent(
      new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
    );
    await vi.waitFor(() => expect(menus()).toHaveLength(0));
    await settle();

    expect(document.activeElement).toBe(field);
  });
});
