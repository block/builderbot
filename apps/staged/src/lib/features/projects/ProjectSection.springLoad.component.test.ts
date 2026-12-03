// A file drag from the OS that rests on the project's New project note
// button opens the new-session dialog, as a click on the button would, so
// the drag can carry on and drop into it. Mounts the real section over the
// real file-drag service and dwell tracker, with the leaves stubbed as in
// ProjectSection.component.test.ts; the native event source is fed what
// Tauri's webview listener delivers (branches/testStubs/nativeFileDrag).
// This is the button's wiring: that it is a target, and what it opens.
import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Project, ProjectNote } from '../../types';
import { SPRING_LOAD_DELAY_MS, SPRING_LOAD_GRACE_MS } from '../../shared/springLoad';
import {
  nativeFileDrag,
  springLoadHighlight,
  type NativeWebview,
} from '../branches/testStubs/nativeFileDrag';

const webview = vi.hoisted(() => ({ handler: null }) as NativeWebview);
const commandMocks = vi.hoisted(() => ({
  listProjectNotes: vi.fn(async (_projectId: string): Promise<ProjectNote[]> => []),
  getProjectNoteBySession: vi.fn(async (_sessionId: string): Promise<ProjectNote | null> => null),
  listChildSessions: vi.fn(async (_sessionId: string) => []),
  listChildNotes: vi.fn(async (_projectNoteId: string) => []),
  getSessionWakeup: vi.fn(async (_sessionId: string) => ({
    armed: false,
    mode: null,
    targetSessionIds: [],
    checkInAt: null,
    armedAt: null,
  })),
}));

vi.mock('../branches/BranchCard.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock(
  '../timeline/TimelineRow.svelte',
  () => import('../sessions/testStubs/TimelineRowStub.svelte')
);
vi.mock(
  '../../shared/ConfirmDeleteDialog.svelte',
  () => import('../sessions/testStubs/ConfirmDeleteDialogStub.svelte')
);
vi.mock(
  '../timeline/TimelineContextMenu.svelte',
  () => import('../sessions/testStubs/TimelineContextMenuStub.svelte')
);
vi.mock('../notes/NoteModal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./SuggestedRepos.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./ProjectTagPills.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('$lib/components/ui/dialog', () =>
  import('../sessions/testStubs/dialogMock').then((m) => m.dialogModuleMock())
);
vi.mock(
  '../sessions/HashtagInput.svelte',
  () => import('../sessions/testStubs/PromptInputStub.svelte')
);
vi.mock(
  '../sessions/ImageAttachment.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('../agents/AcpConfigPicker.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../agents/agent.svelte', () => ({ agentState: { providers: [] } }));
vi.mock('../settings/preferences.svelte', () => ({ getPreferredAgent: () => undefined }));
vi.mock('../timeline/liveSessionHints', () => ({
  createLiveSessionRows: () => ({
    sync: () => {},
    hint: () => undefined,
    title: () => undefined,
    destroy: () => {},
  }),
}));
vi.mock('../sessions/hashtagItems', () => ({
  buildProjectHashtagItems: async () => [],
  projectNotesToHashtagItems: () => [],
}));
// The service listens only in the desktop app.
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  isTauri: true,
  listenToEvent: () => () => {},
}));
vi.mock('@tauri-apps/api/webview', async () =>
  (await import('../branches/testStubs/nativeFileDrag')).webviewModuleMock(webview)
);
vi.mock('../../shared/draftCache', () => ({
  createDraftWriteScheduler: () => ({
    scheduleSave: vi.fn(),
    saveNow: vi.fn(async () => {}),
    clearNow: vi.fn(async () => {}),
    flush: vi.fn(async () => {}),
  }),
  loadDraft: async () => null,
}));
vi.mock('../../commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../commands')>()),
  ...commandMocks,
}));

import ProjectSection from './ProjectSection.svelte';

const project = {
  id: 'project-1',
  name: 'Project',
  githubRepo: null,
  location: 'local',
  subpath: null,
  createdAt: 1,
  updatedAt: 1,
} as Project;

const drag = nativeFileDrag(webview);
let component: ReturnType<typeof mount> | null = null;

async function settle() {
  for (let i = 0; i < 8; i++) await tick();
  flushSync();
}

async function mountSection() {
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(ProjectSection, { target, props: { project, branches: [] } });
  await settle();
  await drag.listening();
}

function newProjectNoteButton(): HTMLButtonElement {
  const button = document.querySelector<HTMLButtonElement>('[aria-label="New project note"]');
  if (!button) throw new Error('new project note button not rendered');
  return button;
}

/** The element the highlight is painted on: the button's wrapper. */
function highlight(): string | null {
  return springLoadHighlight(newProjectNoteButton().parentElement!);
}

/** The new-session dialog's prompt, there while the dialog is open. */
function promptInput() {
  return document.querySelector<HTMLElement>('[data-testid="prompt-input"]');
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] });
  document.body.innerHTML = '';
  drag.install();
});

afterEach(() => {
  drag.uninstall();
  if (component) unmount(component);
  component = null;
  vi.useRealTimers();
});

describe('ProjectSection New project note button under a file drag', () => {
  it('opens the new-session dialog once a file drag has rested on it', async () => {
    await mountSection();
    const button = newProjectNoteButton();

    // The drag is over the button's label, a child of the registered wrapper.
    drag.enterOver(button.querySelector('span') ?? button);
    expect(highlight()).toBeNull();
    drag.hold(SPRING_LOAD_GRACE_MS);
    expect(highlight()).toBe('on');
    drag.hold(SPRING_LOAD_DELAY_MS - SPRING_LOAD_GRACE_MS - 50);
    expect(promptInput()).toBeNull();

    drag.hold(50);
    expect(promptInput()).not.toBeNull();
    expect(highlight()).toBeNull();
  });

  it('opens nothing for a drag that only passes over the button', async () => {
    await mountSection();
    const button = newProjectNoteButton();

    drag.enterOver(button);
    drag.hold(SPRING_LOAD_DELAY_MS - 100);
    // On to the header around the button, which is no target.
    drag.carryOver(button.closest('section'));
    drag.hold(2 * SPRING_LOAD_DELAY_MS);
    expect(highlight()).toBeNull();
    expect(promptInput()).toBeNull();
  });
});
