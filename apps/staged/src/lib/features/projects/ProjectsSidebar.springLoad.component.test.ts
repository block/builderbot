// A file drag from the OS that rests on a project's row in the sidebar opens
// that project, as a click on the row would, so the drag can carry on to one
// of the project's branch cards. Mounts the real sidebar over the real
// file-drag service and dwell tracker, with the stores behind the rows stood
// in for; the native event source is fed the `enter` / `over` / `leave`
// payloads Tauri's webview listener delivers. jsdom lays nothing out, so the
// test says what is under the drag (`under`).
import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Project } from '../../types';
import {
  SPRING_LOAD_ATTRIBUTE,
  SPRING_LOAD_DELAY_MS,
  SPRING_LOAD_GRACE_MS,
} from '../../shared/springLoad';

const webview = vi.hoisted(() => ({
  handler: null as ((event: { payload: unknown }) => void) | null,
}));
const data = vi.hoisted(() => ({
  projects: [] as Project[],
  deleting: new Map<string, string>(),
}));
const nav = vi.hoisted(() => ({
  projectLayer: null as { kind: 'project'; projectId: string } | null,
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
vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: (handler: (event: { payload: unknown }) => void) => {
      webview.handler = handler;
      return Promise.resolve(() => {
        webview.handler = null;
      });
    },
  }),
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
    get deletingProjectNames() {
      return data.deleting;
    },
    transferringProjects: new Map(),
    loading: false,
    loaded: true,
    error: null,
    isProjectDeleting: (projectId: string) => data.deleting.has(projectId),
    isProjectHydrated: () => true,
    ensureProjectsHydrated: async () => {},
    ensureHomeReposLoaded: async () => {},
  },
}));
vi.mock('../layout/navigation.svelte', () => ({
  navigation: {
    get projectLayer() {
      return nav.projectLayer;
    },
  },
  selectProject: nav.selectProject,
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
vi.mock('./ProjectTransferMenuItem.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./PinnedRepoCards.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));

import ProjectsSidebar from './ProjectsSidebar.svelte';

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

const FILES = ['/tmp/screenshot.png'];
/** How often the native handler is taken to repeat `over` under a still drag. */
const REPEAT_MS = 50;

let component: ReturnType<typeof mount> | null = null;
let host: HTMLElement;
/** What the drag is over, as `document.elementFromPoint` answers. */
let under: Element | null;
let point: { x: number; y: number };

async function mountSidebar() {
  component = mount(ProjectsSidebar, { target: host });
  flushSync();
  await tick();
  flushSync();
  // The service registers its listener behind a dynamic import.
  await vi.waitFor(() => expect(webview.handler).not.toBeNull());
}

function row(projectId: string): HTMLElement {
  const found = host.querySelector<HTMLElement>(`.project-row[data-project-id="${projectId}"]`);
  if (!found) throw new Error(`no row for ${projectId}`);
  return found;
}

function send(payload: unknown) {
  expect(webview.handler).not.toBeNull();
  webview.handler!({ payload });
  flushSync();
}
/** A drag enters the window over `element`. */
function dragOnto(element: Element | null, paths: string[] = FILES) {
  under = element;
  send({ type: 'enter', paths, position: point });
}
/** The drag moves on to `element`, a pixel along. */
function moveOnto(element: Element | null) {
  under = element;
  point = { x: point.x + 1, y: point.y };
  send({ type: 'over', position: point });
}
/** The drag rests where it is, reported every REPEAT_MS. */
function hold(ms: number) {
  for (let left = ms; left > 0; left -= REPEAT_MS) {
    vi.advanceTimersByTime(Math.min(left, REPEAT_MS));
    send({ type: 'over', position: point });
  }
}
function highlight(element: HTMLElement): string | null {
  return element.getAttribute(SPRING_LOAD_ATTRIBUTE);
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
  nav.projectLayer = { kind: 'project', projectId: 'p1' };
  nav.selectProject.mockClear();
  under = null;
  point = { x: 40, y: 40 };
  document.elementFromPoint = () => under;
  host = document.createElement('div');
  document.body.appendChild(host);
});

afterEach(() => {
  // End the drag, so the service starts the next test with none in progress.
  webview.handler?.({ payload: { type: 'leave' } });
  if (component) unmount(component);
  component = null;
  host.remove();
  delete (document as Partial<Document>).elementFromPoint;
  delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
  vi.useRealTimers();
});

describe('ProjectsSidebar project rows under a file drag', () => {
  it('opens the project of a row a file drag has rested on', async () => {
    await mountSidebar();
    const p2 = row('p2');

    // The drag is over the row's name, a child of the row.
    dragOnto(p2.querySelector('*') ?? p2);
    expect(highlight(p2)).toBeNull();
    hold(SPRING_LOAD_GRACE_MS);
    expect(highlight(p2)).toBe('on');
    hold(SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS - REPEAT_MS);
    expect(nav.selectProject).not.toHaveBeenCalled();

    hold(REPEAT_MS);
    expect(nav.selectProject).toHaveBeenCalledExactlyOnceWith('p2');
    expect(highlight(p2)).toBeNull();
  });

  it('does nothing on the row of the project that is already open', async () => {
    await mountSidebar();
    const p1 = row('p1');
    expect(p1.classList.contains('active')).toBe(true);

    dragOnto(p1);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(highlight(p1)).toBeNull();
    expect(nav.selectProject).not.toHaveBeenCalled();
  });

  it('does nothing on the row of a project that is being deleted', async () => {
    data.deleting = new Map([['p2', 'Project p2']]);
    await mountSidebar();
    const p2 = row('p2');

    dragOnto(p2);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(highlight(p2)).toBeNull();
    expect(nav.selectProject).not.toHaveBeenCalled();
  });

  it('gives each row the drag moves to its own full delay', async () => {
    await mountSidebar();
    const p2 = row('p2');
    const p3 = row('p3');

    dragOnto(p2);
    hold(SPRING_LOAD_DELAY_MS - 100);
    moveOnto(p3);
    expect(highlight(p2)).toBeNull();
    hold(SPRING_LOAD_DELAY_MS - REPEAT_MS);
    expect(nav.selectProject).not.toHaveBeenCalled();
    hold(REPEAT_MS);
    expect(nav.selectProject).toHaveBeenCalledExactlyOnceWith('p3');
  });

  it('opens nothing between the rows or for a drag with no files', async () => {
    await mountSidebar();
    const body = host.querySelector<HTMLElement>('.sidebar-body')!;

    // The list's padding, and its section heading.
    dragOnto(body);
    hold(2 * SPRING_LOAD_DELAY_MS);
    send({ type: 'leave' });

    // A text selection dragged across a row.
    dragOnto(row('p2'), []);
    hold(2 * SPRING_LOAD_DELAY_MS);
    expect(highlight(row('p2'))).toBeNull();
    expect(nav.selectProject).not.toHaveBeenCalled();
  });
});
