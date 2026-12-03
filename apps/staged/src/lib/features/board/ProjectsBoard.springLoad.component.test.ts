// A file drag from the OS that rests on a board card opens the card's
// project, as a click on it would, so the drag can carry on to one of the
// project's branch cards. Mounts the real board over the real file-drag
// service and dwell tracker, with the stores behind the cards stood in for;
// the native event source is fed what Tauri's webview listener delivers
// (branches/testStubs/nativeFileDrag). This is the board's wiring: which
// element is a target, which project it opens, and through what.
import { flushSync, mount, tick, unmount } from 'svelte';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Project, TagState } from '../../types';
import { SPRING_LOAD_DELAY_MS, SPRING_LOAD_GRACE_MS } from '../../shared/springLoad';
import { tagState } from '../tags/testStubs/tagFixtures';
import {
  nativeFileDrag,
  springLoadHighlight,
  type NativeWebview,
} from '../branches/testStubs/nativeFileDrag';

const webview = vi.hoisted(() => ({ handler: null }) as NativeWebview);
const backend = vi.hoisted(() => ({ state: null as unknown as TagState }));
const projects = vi.hoisted(() => [] as Project[]);
const deleting = vi.hoisted(() => new Set<string>());
const commandsMock = vi.hoisted(() => ({
  getTagState: vi.fn(async () => ({ data: structuredClone(backend.state), revalidating: null })),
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
    get liveProjects() {
      return projects;
    },
    branchesByProject: new Map(),
    reposByProject: new Map(),
    deletingProjectNames: new Map(),
    transferringProjects: new Map(),
    isProjectDeleting: (projectId: string) => deleting.has(projectId),
    isProjectHydrated: () => true,
  },
}));
vi.mock('../projects/projectActions.svelte', () => ({
  projectActions: { markProjectUnread: vi.fn(), requestRemoveProject: vi.fn() },
}));
vi.mock('../projects/projectStatus', () => ({
  getProjectStatus: () => ({ kind: 'idle', runningCount: 0, runActionPhase: null }),
}));
vi.mock('../projects/workspaceLifecycle.svelte', () => ({
  workspaceLifecycle: { getWorktreeErrors: () => new Map() },
}));
vi.mock('../../stores/projectState.svelte', () => ({
  projectStateStore: { isUnread: () => false },
}));
vi.mock(
  '../projects/ProjectTransferMenuItem.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('../../stores/repoBadges.svelte', () => ({ repoBadgeStore: { lookup: () => null } }));
vi.mock(
  '../projects/ProjectCardStatusIndicator.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('../layout/navigation.svelte', () => ({ openSettings: vi.fn() }));

import { tagsStore } from '../../stores/tags.svelte';
import ProjectsBoard from './ProjectsBoard.svelte';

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
const onOpen = vi.fn<(projectId: string) => void>();
let component: ReturnType<typeof mount> | null = null;
let root: HTMLElement;

/** The Status board (idea, doing, done) over p1 (Done), p2 (no status) and p3 (Idea). */
async function mountBoard() {
  backend.state = tagState([
    { projectId: 'p1', tagId: 'done' },
    { projectId: 'p3', tagId: 'idea' },
  ]);
  await tagsStore.load({ force: true });
  projects.splice(0, projects.length, project('p1'), project('p2'), project('p3'));
  root = document.createElement('div');
  document.body.appendChild(root);
  component = mount(ProjectsBoard, {
    target: root,
    props: {
      group: tagsStore.catalog.groupsById.get('status') ?? null,
      projects: [...projects],
      searchRank: null,
      onOpen,
    },
  });
  for (let i = 0; i < 3; i++) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    await tick();
    flushSync();
  }
  await drag.listening();
  // The dwell runs on timers; the mount above needed the real ones.
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] });
}

function card(projectId: string): HTMLElement {
  const found = root.querySelector<HTMLElement>(`[data-board-card="${projectId}"]`);
  if (!found) throw new Error(`No card ${projectId}`);
  return found;
}

beforeAll(() => {
  window.matchMedia = ((query: string) => ({
    matches: false,
    media: query,
    addEventListener: () => {},
    removeEventListener: () => {},
  })) as unknown as typeof window.matchMedia;
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  Element.prototype.scrollIntoView ??= () => {};
});

afterAll(() => {
  delete (window as Partial<Window>).matchMedia;
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
});

beforeEach(() => {
  onOpen.mockClear();
  deleting.clear();
  drag.install();
});

afterEach(() => {
  drag.uninstall();
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
  vi.useRealTimers();
});

describe('ProjectsBoard cards under a file drag', () => {
  it('opens the project of the card a file drag has rested on', async () => {
    await mountBoard();
    const p3 = card('p3');

    // The drag is over the card's name, inside the card.
    drag.enterOver(p3.querySelector('span') ?? p3);
    expect(springLoadHighlight(p3)).toBeNull();
    drag.hold(SPRING_LOAD_GRACE_MS);
    expect(springLoadHighlight(p3)).toBe('on');
    expect(springLoadHighlight(card('p1'))).toBeNull();
    drag.hold(SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS - 50);
    expect(onOpen).not.toHaveBeenCalled();

    drag.hold(50);
    expect(onOpen).toHaveBeenCalledExactlyOnceWith('p3');
    expect(springLoadHighlight(p3)).toBeNull();
  });

  it('opens nothing between the cards, and the card the drag is carried to', async () => {
    await mountBoard();

    // A column's own space is no target.
    drag.enterOver(card('p1').closest('[data-board-column]'));
    drag.hold(2 * SPRING_LOAD_DELAY_MS);
    expect(onOpen).not.toHaveBeenCalled();

    drag.carryOver(card('p2'));
    drag.hold(SPRING_LOAD_DELAY_MS);
    expect(onOpen).toHaveBeenCalledExactlyOnceWith('p2');
  });

  it('leaves the card of a project that is being deleted shut', async () => {
    await mountBoard();
    deleting.add('p1');

    drag.enterOver(card('p1'));
    drag.hold(2 * SPRING_LOAD_DELAY_MS);
    expect(springLoadHighlight(card('p1'))).toBeNull();
    expect(onOpen).not.toHaveBeenCalled();
  });
});
