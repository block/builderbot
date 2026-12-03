import { flushSync, mount, tick, unmount, type ComponentProps } from 'svelte';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { ChildSessionInfo, Project, ProjectNote, SessionWakeup } from '../../types';
import type { ResumeSessionOutcome } from '../../commands';

/** The props the section hands its note dialog, which is stubbed out. */
interface NoteModalProps {
  noteId?: string | null;
  title: string;
  content: string;
  sessionId?: string;
  chatOpen?: boolean;
}

/** The workspace layer the section finds itself in; none means outside any layer. */
interface TestLayer {
  active: boolean;
  visible: boolean;
  activations: number;
}

const {
  writer,
  loadDraftMock,
  commandMocks,
  eventHandlers,
  toastError,
  toastDismiss,
  noteModal,
  layerHolder,
} = vi.hoisted(() => ({
  layerHolder: { layer: null as TestLayer | null },
  writer: {
    scheduleSave: vi.fn(),
    saveNow: vi.fn(async () => {}),
    clearNow: vi.fn(async () => {}),
    flush: vi.fn(async () => {}),
  },
  loadDraftMock: vi.fn(async (_key: string): Promise<string | null> => null),
  commandMocks: {
    listProjectNotes: vi.fn(async (_projectId: string): Promise<ProjectNote[]> => []),
    getProjectNoteBySession: vi.fn(async (_sessionId: string): Promise<ProjectNote | null> => null),
    resumeSession: vi.fn(
      async (
        _sessionId: string,
        _prompt: string,
        _imageIds?: string[],
        _branchId?: string | null
      ): Promise<ResumeSessionOutcome> => ({ outcome: 'started' })
    ),
    deleteProjectNote: vi.fn(async (_noteId: string): Promise<void> => {}),
    cancelSession: vi.fn(async (_sessionId: string): Promise<void> => {}),
    // "Mark as read" on a note's context menu.
    setProjectNoteRead: vi.fn(
      async (_noteId: string, _read: boolean): Promise<ProjectNote | null> => null
    ),
    listChildSessionsByParent: vi.fn(
      async (_parentSessionIds: string[]): Promise<Record<string, ChildSessionInfo[]>> => ({})
    ),
    // What the note dialog's `#note:` references are built from once it opens.
    listChildNotes: vi.fn(async (_projectNoteId: string) => []),
    getSessionWakeups: vi.fn(
      async (_sessionIds: string[]): Promise<Record<string, SessionWakeup>> => ({})
    ),
  },
  noteModal: { props: null as NoteModalProps | null },
  /** The section's transport listeners, keyed by event name. */
  eventHandlers: new Map<string, (payload: unknown) => unknown>(),
  toastError: vi.fn(),
  toastDismiss: vi.fn(),
}));

// Heavy leaf components are stubbed out: the tests exercise the section's
// project-session draft wiring and the state it hands its note rows, not the
// timeline/branch/note internals. The real NewSessionModal is mounted (with
// its own leaves stubbed) so the open paths drive its draft load exactly as in
// the app.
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
// The note dialog renders nothing and records the props the section gave it.
vi.mock('../notes/NoteModal.svelte', () => ({
  default: (_anchor: unknown, props: NoteModalProps) => {
    noteModal.props = props;
  },
}));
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
vi.mock('../branches/dragDrop', () => ({
  subscribeDragDrop: () => () => {},
  // The New project note button registers as a spring-load target.
  subscribeSpringLoad: () => () => {},
}));
vi.mock('../agents/agent.svelte', () => ({ agentState: { providers: [] } }));
vi.mock('../settings/preferences.svelte', () => ({ getPreferredAgent: () => undefined }));
// The section's workspace layer, for the tests that take it off screen and
// bring it back. Unset, a view is outside any layer, as the real module says.
vi.mock('../layout/workspaceLayer', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../layout/workspaceLayer')>()),
  useWorkspaceLayer: () => layerHolder.layer ?? { active: true, visible: true, activations: 0 },
}));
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
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  listenToEvent: (event: string, handler: (payload: unknown) => unknown) => {
    eventHandlers.set(event, handler);
    return () => eventHandlers.delete(event);
  },
}));
vi.mock('svelte-sonner', () => ({ toast: { error: toastError, dismiss: toastDismiss } }));
vi.mock('../../shared/draftCache', () => ({
  createDraftWriteScheduler: () => writer,
  loadDraft: (key: string) => loadDraftMock(key),
}));
// The source module rather than `api/commands`, which only re-exports it:
// `deleteSessionLinkedItem` cancels the note's session through it directly.
vi.mock('../../commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../commands')>()),
  ...commandMocks,
}));

import ProjectSection from './ProjectSection.svelte';
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';
import { sessionWakeupsStore } from '../../stores/sessionWakeups.svelte';
import { replyDraftPresence } from '../sessions/replyDrafts';

const project = {
  id: 'project-1',
  name: 'Project',
  githubRepo: null,
  location: 'local',
  subpath: null,
  createdAt: 1,
  updatedAt: 1,
} as Project;

const completedNote: ProjectNote = {
  id: 'note-1',
  projectId: project.id,
  sessionId: 'session-1',
  title: 'A finished note',
  content: 'Note body',
  createdAt: 1,
  updatedAt: 1,
  completedAt: 1,
  suggestedNextCommitStep: null,
  suggestedNextNoteStep: null,
  sessionStatus: 'completed',
  completionReason: null,
  lastChatMessageAt: null,
  chatReadAt: null,
  readAt: null,
};

const REF = `#project-note:${completedNote.id}`;
const DRAFT_KEY = `draft:project-session:${project.id}`;

function mountSection(extra: Partial<ComponentProps<typeof ProjectSection>> = {}) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  return mount(ProjectSection, { target, props: { project, branches: [], ...extra } });
}

/** Let the section's async note/draft loads and effect flushes run to completion. */
async function settle() {
  for (let i = 0; i < 8; i++) {
    await tick();
  }
  flushSync();
}

function promptInput() {
  return document.querySelector<HTMLElement>('[data-testid="prompt-input"]');
}

function clickReferring() {
  const btn = document.querySelector<HTMLButtonElement>('[data-testid="new-session-referring"]');
  if (!btn) throw new Error('referring trigger not rendered');
  btn.click();
  flushSync();
}

function clickNewProjectNote() {
  const btn = document.querySelector<HTMLButtonElement>('[aria-label="New project note"]');
  if (!btn) throw new Error('new project note button not rendered');
  btn.click();
  flushSync();
}

function savedPrompts(): string[] {
  return [...writer.saveNow.mock.calls, ...writer.scheduleSave.mock.calls].map(
    ([, value]) => value as string
  );
}

function noteWith(overrides: Partial<ProjectNote>): ProjectNote {
  return { ...completedNote, ...overrides };
}

/** A note whose session ended for `reason` before it wrote anything. */
function failedNote(key: string, reason: string, sessionStatus = 'error'): ProjectNote {
  return noteWith({
    id: `note-${key}`,
    sessionId: `session-${key}`,
    title: '',
    content: '',
    sessionStatus,
    completionReason: reason,
  });
}

const NO_WAKEUP: SessionWakeup = {
  armed: false,
  mode: null,
  targetSessionIds: [],
  checkInAt: null,
  armedAt: null,
};

function armedWakeup(...targetSessionIds: string[]): SessionWakeup {
  return { armed: true, mode: 'all', targetSessionIds, checkInAt: null, armedAt: 1 };
}

function childSession(
  sessionId: string,
  status: ChildSessionInfo['status'] = 'running'
): ChildSessionInfo {
  return { sessionId, sessionType: 'commit', status, title: sessionId, branchId: 'branch-1' };
}

/**
 * Answer the child query per parent session, as the backend does: an entry
 * for each parent asked about that has a child in flight. A parent not named
 * has none.
 */
function listChildren(byParent: Record<string, ChildSessionInfo[]>) {
  commandMocks.listChildSessionsByParent.mockImplementation(async (ids) =>
    Object.fromEntries(
      ids.filter((id) => (byParent[id]?.length ?? 0) > 0).map((id) => [id, byParent[id]])
    )
  );
}

/** The parents the child query was asked about, in order, over every request. */
function childQueries(): string[] {
  return commandMocks.listChildSessionsByParent.mock.calls.flatMap(([ids]) => ids);
}

/**
 * Answer the wake-up query per session, as the backend does: an entry for
 * each session asked about that has one armed. A session not named has none.
 */
function listWakeups(bySession: Record<string, SessionWakeup>) {
  commandMocks.getSessionWakeups.mockImplementation(async (ids) =>
    Object.fromEntries(ids.filter((id) => bySession[id]?.armed).map((id) => [id, bySession[id]]))
  );
}

/** A `session-wakeup-changed` event, as the app's listener hands it to the store. */
async function emitWakeup(sessionId: string, wakeup: SessionWakeup) {
  sessionWakeupsStore.applyEvent({ sessionId, projectId: project.id, ...wakeup });
  await settle();
}

function listNotes(...notes: ProjectNote[]) {
  commandMocks.listProjectNotes.mockImplementation(async () => notes);
}

/** Answer the next note-by-session refetch with `note`. */
function answerNoteFetch(note: ProjectNote | null) {
  commandMocks.getProjectNoteBySession.mockImplementationOnce(async () => note);
}

/** Hold the next note-by-session refetch open until `release` is called with its result. */
function holdNoteFetch(): (note: ProjectNote | null) => void {
  let release!: (note: ProjectNote | null) => void;
  commandMocks.getProjectNoteBySession.mockImplementationOnce(
    () => new Promise<ProjectNote | null>((resolve) => (release = resolve))
  );
  return (note) => release(note);
}

function rowFor(sessionId: string): HTMLElement {
  const row = document.querySelector<HTMLElement>(
    `[data-testid="timeline-row"][data-session-id="${sessionId}"]`
  );
  if (!row) throw new Error(`no row for ${sessionId}`);
  return row;
}

/** What the context menu holds for a session's row, found by the row's menu key. */
function menuActionFor(sessionId: string): HTMLElement {
  const key = rowFor(sessionId).dataset.contextMenuKey;
  const action = document.querySelector<HTMLElement>(
    `[data-testid="context-menu-action"][data-key="${key}"]`
  );
  if (!action) throw new Error(`no context-menu action for ${sessionId}`);
  return action;
}

/** The row's menu item marking its note `state`, when the menu offers it. */
function menuMarkButton(sessionId: string, state: 'read' | 'unread'): HTMLButtonElement | null {
  return menuActionFor(sessionId).querySelector<HTMLButtonElement>(
    `[data-testid="menu-mark-${state}"]`
  );
}

function resumeButton(sessionId: string): HTMLButtonElement | null {
  return rowFor(sessionId).querySelector<HTMLButtonElement>('[data-testid="row-resume"]');
}

/** Clicks the row's body. Throws when the row was given nothing to open. */
function clickRow(sessionId: string) {
  const btn = rowFor(sessionId).querySelector<HTMLButtonElement>('[data-testid="row-open"]');
  if (!btn) throw new Error(`row for ${sessionId} has nothing to open`);
  btn.click();
  flushSync();
}

function clickDelete(sessionId: string, opts: { altKey?: boolean } = {}) {
  const btn = rowFor(sessionId).querySelector<HTMLButtonElement>('[data-testid="row-delete"]');
  if (!btn) throw new Error(`no delete button for ${sessionId}`);
  btn.dispatchEvent(new MouseEvent('click', { bubbles: true, altKey: opts.altKey ?? false }));
  flushSync();
}

function confirmDialog(): HTMLElement | null {
  return document.querySelector<HTMLElement>('[data-testid="confirm-delete"]');
}

async function emitSessionStatus(payload: {
  sessionId: string;
  status: string;
  projectId?: string;
  branchId?: string | null;
}) {
  const handler = eventHandlers.get('session-status-changed');
  if (!handler) throw new Error('session-status-changed listener not registered');
  await handler(payload);
  await settle();
}

beforeEach(() => {
  document.body.innerHTML = '';
  eventHandlers.clear();
  toastError.mockReset();
  toastDismiss.mockReset();
  noteModal.props = null;
  for (const mock of Object.values(commandMocks)) mock.mockReset();
  listNotes(completedNote);
  commandMocks.getProjectNoteBySession.mockImplementation(async () => null);
  commandMocks.resumeSession.mockImplementation(async () => ({ outcome: 'started' }));
  commandMocks.deleteProjectNote.mockImplementation(async () => {});
  commandMocks.cancelSession.mockImplementation(async () => {});
  commandMocks.listChildSessionsByParent.mockImplementation(async () => ({}));
  commandMocks.listChildNotes.mockImplementation(async () => []);
  commandMocks.getSessionWakeups.mockImplementation(async () => ({}));
  sessionWakeupsStore.reset();
  layerHolder.layer = null;
});

describe('ProjectSection referring open', () => {
  beforeEach(() => {
    writer.scheduleSave.mockClear();
    writer.saveNow.mockClear();
    writer.flush.mockClear();
    loadDraftMock.mockReset();
    loadDraftMock.mockImplementation(async () => null);
  });

  it('is superseded by a plain open racing its draft load instead of saving a ref the modal never shows', async () => {
    // Regression: the referring open awaited its flush+read with no supersede
    // guard. A plain "New project note" click landing in that window opened
    // the modal synchronously without the ref; the referring handler then
    // resumed and saved the ref-appended prompt to the store, which the
    // already-open modal never displayed and whose next keystroke overwrote.
    const section = mountSection();
    await settle();

    // The referring open's store read stays in flight…
    let resolveReferringLoad!: (value: string | null) => void;
    loadDraftMock.mockImplementationOnce(
      () => new Promise<string | null>((resolve) => (resolveReferringLoad = resolve))
    );
    clickReferring();
    await vi.waitFor(() => expect(loadDraftMock).toHaveBeenCalledTimes(1));
    expect(promptInput()).toBeNull();

    // …while the user clicks "New project note". The modal opens at once.
    clickNewProjectNote();
    expect(promptInput()).not.toBeNull();
    await settle();

    // The superseded referring open must be a no-op when its read lands: the
    // open modal can't show the ref, so storing it would only be clobbered.
    resolveReferringLoad('stored draft');
    await settle();
    expect(savedPrompts().some((prompt) => prompt.includes(REF))).toBe(false);

    unmount(section);
  });

  it('still builds the referring prompt from the stored draft when unraced', async () => {
    const section = mountSection();
    await settle();

    loadDraftMock.mockImplementation(async () => 'stored draft');
    clickReferring();
    await settle();

    expect(promptInput()).not.toBeNull();
    expect(writer.saveNow).toHaveBeenCalledWith(DRAFT_KEY, `stored draft\n${REF}`);

    unmount(section);
  });
});

describe('ProjectSection note rows', () => {
  it('offers Resume on a crashed note, resumes it with the plain prompt, and refetches it running', async () => {
    const crashed = failedNote('crashed', 'crashed');
    listNotes(crashed);
    const section = mountSection();
    await settle();

    expect(rowFor('session-crashed').dataset.type).toBe('failed-note');
    const resume = resumeButton('session-crashed');
    expect(resume).not.toBeNull();

    answerNoteFetch({ ...crashed, sessionStatus: 'running', completionReason: null });
    resume!.click();
    await settle();

    expect(commandMocks.resumeSession).toHaveBeenCalledWith(
      'session-crashed',
      'Continue where you left off.',
      undefined,
      null
    );
    // Only this note is refetched; the list isn't reloaded.
    expect(commandMocks.getProjectNoteBySession).toHaveBeenCalledWith('session-crashed');
    expect(commandMocks.listProjectNotes).toHaveBeenCalledTimes(1);
    expect(rowFor('session-crashed').dataset.type).toBe('generating-note');
    expect(resumeButton('session-crashed')).toBeNull();

    unmount(section);
  });

  it('names each failure by its reason and offers Resume only for resumable ones', async () => {
    listNotes(
      failedNote('crashed', 'crashed'),
      failedNote('stopped', 'interrupted', 'cancelled'),
      failedNote('quit', 'app_quit'),
      failedNote('empty', 'turn_complete', 'completed'),
      noteWith({
        id: 'note-held',
        sessionId: 'session-held',
        completionReason: 'hold_stopped',
      })
    );
    const section = mountSection();
    await settle();

    const expected: [string, string, string, boolean][] = [
      ['session-crashed', 'failed-note', 'Session crashed — no note created', true],
      ['session-stopped', 'failed-note', 'Session stopped — no note created', true],
      ['session-quit', 'failed-note', 'Session interrupted — no note created', true],
      ['session-empty', 'failed-note', 'Session finished — no note created', false],
      ['session-held', 'note', completedNote.title, true],
    ];
    for (const [sessionId, type, title, resumable] of expected) {
      const row = rowFor(sessionId);
      expect(row.dataset.type, sessionId).toBe(type);
      expect(row.dataset.title, sessionId).toBe(title);
      expect(!!resumeButton(sessionId), sessionId).toBe(resumable);
    }

    unmount(section);
  });

  it('labels Resume "Resume now" only on a paused note that will resume by itself', async () => {
    const paused = (key: string, willAutoResume: boolean | undefined) => ({
      ...failedNote(key, 'rate_limited', 'paused'),
      rateLimitKind: 'network',
      willAutoResume,
    });
    listNotes(
      paused('waiting', true),
      // Marked manual-only when it paused, or given up on.
      paused('manual', false),
      // A backend that does not send the answer promises nothing.
      paused('unknown', undefined),
      failedNote('crashed', 'crashed')
    );
    const section = mountSection();
    await settle();

    const label = (sessionId: string) => resumeButton(sessionId)?.textContent?.trim();
    expect(label('session-waiting')).toBe('Resume now');
    expect(label('session-manual')).toBe('Resume');
    expect(label('session-unknown')).toBe('Resume');
    expect(label('session-crashed')).toBe('Resume');
    // The paused rows read the same either way: the button carries the
    // difference.
    for (const sessionId of ['session-waiting', 'session-manual', 'session-unknown']) {
      expect(rowFor(sessionId).dataset.title, sessionId).toBe('Paused: network unavailable.');
    }

    unmount(section);
  });

  it('withholds Resume while a resume is in flight, so a double click resumes once', async () => {
    const crashed = failedNote('crashed', 'crashed');
    listNotes(crashed);
    let finishResume!: () => void;
    commandMocks.resumeSession.mockImplementation(
      () =>
        new Promise<ResumeSessionOutcome>(
          (resolve) => (finishResume = () => resolve({ outcome: 'started' }))
        )
    );
    const releaseFetch = holdNoteFetch();
    const section = mountSection();
    await settle();

    resumeButton('session-crashed')!.click();
    flushSync();
    expect(resumeButton('session-crashed')).toBeNull();

    // The button stays down through the refetch that follows the resume too.
    finishResume();
    await settle();
    expect(commandMocks.getProjectNoteBySession).toHaveBeenCalledTimes(1);
    expect(resumeButton('session-crashed')).toBeNull();

    releaseFetch({ ...crashed, sessionStatus: 'running', completionReason: null });
    await settle();
    expect(commandMocks.resumeSession).toHaveBeenCalledTimes(1);
    expect(rowFor('session-crashed').dataset.type).toBe('generating-note');
    expect(resumeButton('session-crashed')).toBeNull();

    unmount(section);
  });

  it('reports a failed resume with a toast and leaves the row resumable', async () => {
    listNotes(failedNote('crashed', 'crashed'));
    commandMocks.resumeSession.mockRejectedValue(new Error('agent unavailable'));
    const section = mountSection();
    await settle();

    resumeButton('session-crashed')!.click();
    await settle();

    expect(toastError).toHaveBeenCalledWith('Resume failed', {
      description: 'agent unavailable',
    });
    expect(commandMocks.getProjectNoteBySession).not.toHaveBeenCalled();
    expect(commandMocks.listProjectNotes).toHaveBeenCalledTimes(1);
    expect(resumeButton('session-crashed')).not.toBeNull();

    unmount(section);
  });

  it('flips a listed note to running when its session is resumed elsewhere', async () => {
    const crashed = failedNote('crashed', 'crashed');
    listNotes(crashed);
    commandMocks.getProjectNoteBySession.mockImplementation(async (sessionId) =>
      sessionId === crashed.sessionId
        ? { ...crashed, sessionStatus: 'running', completionReason: null }
        : null
    );
    const section = mountSection();
    await settle();

    // A repo session on a branch, and a session no listed note owns, leave
    // the rows alone.
    await emitSessionStatus({
      sessionId: 'session-crashed',
      status: 'running',
      projectId: project.id,
      branchId: 'branch-1',
    });
    await emitSessionStatus({
      sessionId: 'session-other',
      status: 'running',
      projectId: project.id,
    });
    expect(commandMocks.getProjectNoteBySession).not.toHaveBeenCalled();

    await emitSessionStatus({
      sessionId: 'session-crashed',
      status: 'running',
      projectId: project.id,
      branchId: null,
    });
    expect(commandMocks.getProjectNoteBySession).toHaveBeenCalledWith('session-crashed');
    expect(rowFor('session-crashed').dataset.type).toBe('generating-note');
    expect(resumeButton('session-crashed')).toBeNull();

    unmount(section);
  });

  it('drops a held running refetch that lands after the terminal one, even across a later refetch', async () => {
    // Regression: refetch numbers were per session and the newest landed
    // fetch deleted its entry, so the next refetch for that session started
    // at 1 again. A slow older fetch could then match the new number and
    // overwrite fresher data, and the fetch it matched was dropped instead.
    const crashed = failedNote('crashed', 'crashed');
    const running = { ...crashed, sessionStatus: 'running', completionReason: null };
    const written = {
      ...crashed,
      title: 'Written on resume',
      content: 'Body',
      sessionStatus: 'completed',
      completionReason: 'turn_complete',
    };
    listNotes(crashed);
    const section = mountSection();
    await settle();
    const handler = eventHandlers.get('session-status-changed')!;

    // A: the session resumes; its running refetch stalls.
    const releaseA = holdNoteFetch();
    const eventA = handler({
      sessionId: 'session-crashed',
      status: 'running',
      projectId: project.id,
    });
    await settle();
    expect(rowFor('session-crashed').dataset.type).toBe('failed-note');

    // B: the session finishes and its terminal refetch lands first.
    answerNoteFetch(written);
    await emitSessionStatus({
      sessionId: 'session-crashed',
      status: 'completed',
      projectId: project.id,
    });
    expect(rowFor('session-crashed').dataset.type).toBe('note');
    expect(rowFor('session-crashed').dataset.title).toBe('Written on resume');

    // C: it is resumed again, and that refetch stalls too.
    const releaseC = holdNoteFetch();
    const eventC = handler({
      sessionId: 'session-crashed',
      status: 'running',
      projectId: project.id,
    });
    await settle();

    // A lands late: stale, so the row keeps B's note.
    releaseA(running);
    await eventA;
    await settle();
    expect(rowFor('session-crashed').dataset.type).toBe('note');
    expect(rowFor('session-crashed').dataset.title).toBe('Written on resume');

    // C lands: it is the latest, so it applies.
    releaseC({ ...written, sessionStatus: 'running', completionReason: null });
    await eventC;
    await settle();
    expect(rowFor('session-crashed').dataset.type).toBe('generating-note');

    unmount(section);
  });

  it('logs a failed refetch and lets the next one through', async () => {
    const crashed = failedNote('crashed', 'crashed');
    listNotes(crashed);
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});
    const section = mountSection();
    await settle();

    commandMocks.getProjectNoteBySession.mockRejectedValueOnce(new Error('store closed'));
    // The listener resolves rather than rejecting out of the event handler.
    await emitSessionStatus({
      sessionId: 'session-crashed',
      status: 'running',
      projectId: project.id,
    });
    expect(consoleError).toHaveBeenCalledWith(
      '[ProjectSection] Failed to refresh project note:',
      expect.any(Error)
    );
    expect(rowFor('session-crashed').dataset.type).toBe('failed-note');

    answerNoteFetch({ ...crashed, sessionStatus: 'running', completionReason: null });
    await emitSessionStatus({
      sessionId: 'session-crashed',
      status: 'running',
      projectId: project.id,
    });
    expect(rowFor('session-crashed').dataset.type).toBe('generating-note');

    consoleError.mockRestore();
    unmount(section);
  });

  it('asks before deleting a note, and shows it deleting once confirmed', async () => {
    let finishDelete!: () => void;
    commandMocks.deleteProjectNote.mockImplementation(
      () => new Promise<void>((resolve) => (finishDelete = resolve))
    );
    const section = mountSection();
    await settle();

    clickDelete('session-1');
    expect(commandMocks.deleteProjectNote).not.toHaveBeenCalled();
    expect(confirmDialog()?.textContent).toContain(
      'Its linked session and the notes it created on branches will also be deleted.'
    );

    document.querySelector<HTMLButtonElement>('[data-testid="confirm-delete-confirm"]')!.click();
    await settle();
    expect(confirmDialog()).toBeNull();
    expect(commandMocks.cancelSession).toHaveBeenCalledWith('session-1');
    expect(commandMocks.deleteProjectNote).toHaveBeenCalledWith(completedNote.id);
    expect(rowFor('session-1').dataset.secondaryMeta).toBe('Deleting...');
    expect(rowFor('session-1').dataset.deleting).toBe('true');

    finishDelete();
    await settle();
    expect(document.querySelector('[data-testid="timeline-row"]')).toBeNull();

    unmount(section);
  });

  it('does not put a deleted note back when a list read before the delete lands after it', async () => {
    const section = mountSection();
    await settle();

    // A list load is in flight, and read the note before it was deleted.
    let answerList!: (notes: ProjectNote[]) => void;
    commandMocks.listProjectNotes.mockImplementationOnce(
      () => new Promise<ProjectNote[]>((resolve) => (answerList = resolve))
    );
    window.dispatchEvent(new CustomEvent('project-notes-invalidated'));
    await settle();
    expect(commandMocks.listProjectNotes).toHaveBeenCalledTimes(2);

    listNotes();
    clickDelete('session-1', { altKey: true });
    await settle();
    expect(document.querySelector('[data-testid="timeline-row"]')).toBeNull();

    answerList([completedNote]);
    await settle();
    expect(document.querySelector('[data-testid="timeline-row"]')).toBeNull();
    // The list is read again rather than dropped, for whatever else it held.
    expect(commandMocks.listProjectNotes).toHaveBeenCalledTimes(3);

    unmount(section);
  });

  it('keeps the note when the confirmation is cancelled', async () => {
    const section = mountSection();
    await settle();

    clickDelete('session-1');
    document.querySelector<HTMLButtonElement>('[data-testid="confirm-delete-cancel"]')!.click();
    await settle();

    expect(confirmDialog()).toBeNull();
    expect(commandMocks.deleteProjectNote).not.toHaveBeenCalled();
    expect(rowFor('session-1')).not.toBeNull();

    unmount(section);
  });

  it('deletes at once on alt-click and reports a failure with a toast', async () => {
    commandMocks.deleteProjectNote.mockRejectedValue(new Error('database is locked'));
    const section = mountSection();
    await settle();

    clickDelete('session-1', { altKey: true });
    expect(confirmDialog()).toBeNull();
    await settle();

    expect(commandMocks.deleteProjectNote).toHaveBeenCalledWith(completedNote.id);
    expect(toastError).toHaveBeenCalledWith('Failed to delete project note', {
      description: 'database is locked',
      duration: Infinity,
    });
    expect(rowFor('session-1').dataset.deleting).toBe('false');

    unmount(section);
  });
});

// ── Inline project rename ──

describe('ProjectSection note row click', () => {
  it('opens a finished note on the note, with the chat closed', async () => {
    const section = mountSection();
    await settle();

    expect(rowFor('session-1').dataset.type).toBe('note');
    clickRow('session-1');

    expect(noteModal.props).toMatchObject({
      noteId: 'note-1',
      title: 'A finished note',
      content: 'Note body',
      sessionId: 'session-1',
      chatOpen: false,
    });

    unmount(section);
  });

  it("opens a note's first run on its chat: there is no content to show yet", async () => {
    listNotes(
      noteWith({ id: 'note-new', sessionId: 'session-new', content: '', sessionStatus: 'running' })
    );
    const section = mountSection();
    await settle();

    expect(rowFor('session-new').dataset.type).toBe('generating-note');
    clickRow('session-new');

    expect(noteModal.props).toMatchObject({
      noteId: 'note-new',
      content: '',
      sessionId: 'session-new',
      chatOpen: true,
    });

    unmount(section);
  });

  it('opens a note being rewritten with its chat open and the content it already has', async () => {
    listNotes(noteWith({ sessionStatus: 'running' }));
    const section = mountSection();
    await settle();

    expect(rowFor('session-1').dataset.type).toBe('generating-note');
    clickRow('session-1');

    expect(noteModal.props).toMatchObject({
      noteId: 'note-1',
      content: 'Note body',
      sessionId: 'session-1',
      chatOpen: true,
    });

    unmount(section);
  });

  it.each([
    ['crashed', 'error'],
    ['interrupted', 'cancelled'],
    ['rate_limited', 'paused'],
  ])('opens a failed note (%s, %s) on its chat', async (reason, sessionStatus) => {
    listNotes(failedNote('failed', reason, sessionStatus));
    const section = mountSection();
    await settle();

    expect(rowFor('session-failed').dataset.type).toBe('failed-note');
    clickRow('session-failed');

    expect(noteModal.props).toMatchObject({
      noteId: 'note-failed',
      content: '',
      sessionId: 'session-failed',
      chatOpen: true,
    });

    unmount(section);
  });

  it('opens a note that has no session on the note', async () => {
    listNotes(noteWith({ id: 'note-plain', sessionId: null, title: 'Plain', content: 'Body' }));
    const section = mountSection();
    await settle();

    const row = document.querySelector<HTMLElement>('[data-testid="timeline-row"]')!;
    expect(row.dataset.type).toBe('note');
    row.querySelector<HTMLButtonElement>('[data-testid="row-open"]')!.click();
    flushSync();

    expect(noteModal.props).toMatchObject({
      noteId: 'note-plain',
      content: 'Body',
      chatOpen: false,
    });
    expect(noteModal.props!.sessionId).toBeUndefined();

    unmount(section);
  });
});

function renameButton(): HTMLButtonElement | null {
  return document.querySelector<HTMLButtonElement>('[aria-label="Rename project"]');
}

function nameInput(): HTMLInputElement | null {
  return document.querySelector<HTMLInputElement>('[aria-label="Project name"]');
}

async function openRename() {
  const btn = renameButton();
  if (!btn) throw new Error('rename button not rendered');
  btn.click();
  flushSync();
  await settle();
  const input = nameInput();
  if (!input) throw new Error('project name input not rendered');
  return input;
}

function typeName(input: HTMLInputElement, value: string) {
  input.value = value;
  input.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
}

function pressKey(input: HTMLInputElement, key: string, init: KeyboardEventInit = {}) {
  input.dispatchEvent(
    new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...init })
  );
  flushSync();
}

function blur(input: HTMLInputElement) {
  input.dispatchEvent(new FocusEvent('blur'));
}

const RENAME_TOAST_ID = `rename-project-${project.id}`;

describe('ProjectSection sessions waiting on repo sessions', () => {
  /** A session that ended its turn before writing its note. */
  const unwritten = noteWith({
    id: 'note-waiting',
    sessionId: 'session-waiting',
    title: '',
    content: '',
  });

  /** Everything a row says in words: its title and its subtitle. */
  const rowText = (row: HTMLElement) => `${row.dataset.title} ${row.dataset.secondaryMeta}`;

  it('shows a session that waits before writing its note as running, with the badges of what it waits on', async () => {
    listNotes(unwritten);
    listWakeups({ 'session-waiting': armedWakeup('child-1', 'child-2', 'child-3') });
    // The third session it named has already ended.
    listChildren({
      'session-waiting': [childSession('child-1'), childSession('child-2', 'paused')],
    });
    const section = mountSection();
    await settle();

    // Asked for once: the wake-up was armed before this section was listening.
    expect(commandMocks.getSessionWakeups.mock.calls).toEqual([[['session-waiting']]]);
    const row = rowFor('session-waiting');
    // The row a running session has: the spinner's type, and the badges
    // alone as the subtitle. Nothing on it says the session is waiting.
    expect(row.dataset.type).toBe('generating-note');
    expect(row.dataset.title).toBe('Generating note…');
    expect(row.dataset.secondaryMeta).toBe('');
    expect(rowText(row)).not.toMatch(/waiting/i);
    expect(row.dataset.childBadges).toBe('child-1:running child-2:paused');
    // Staged resumes it; there is nothing for the user to resume.
    expect(resumeButton('session-waiting')).toBeNull();
    // Like a running row, it opens the chat, which says what it waits on.
    clickRow('session-waiting');
    expect(noteModal.props).toMatchObject({
      noteId: 'note-waiting',
      sessionId: 'session-waiting',
      chatOpen: true,
    });

    unmount(section);
  });

  it('shows a waiting session as running before its repo sessions are read, and with none in flight', async () => {
    listNotes(unwritten);
    commandMocks.getSessionWakeup.mockImplementation(async () => armedWakeup('child-1'));
    const section = mountSection();
    await settle();

    const row = rowFor('session-waiting');
    expect(row.dataset.type).toBe('generating-note');
    expect(row.dataset.secondaryMeta).toBe('Generating note');
    expect(row.dataset.childBadges).toBe('');
    expect(rowText(row)).not.toMatch(/waiting/i);

    unmount(section);
  });

  it('drops a badge when a session being waited on ends, and stays running', async () => {
    listNotes(unwritten);
    listWakeups({ 'session-waiting': armedWakeup('child-1', 'child-2') });
    listChildren({ 'session-waiting': [childSession('child-1'), childSession('child-2')] });
    const section = mountSection();
    await settle();
    expect(rowFor('session-waiting').dataset.childBadges).toBe('child-1:running child-2:running');

    listChildren({ 'session-waiting': [childSession('child-2')] });
    await emitSessionStatus({
      sessionId: 'child-1',
      status: 'completed',
      projectId: project.id,
      branchId: 'branch-1',
    });

    const row = rowFor('session-waiting');
    expect(row.dataset.type).toBe('generating-note');
    expect(rowText(row)).not.toMatch(/waiting/i);
    expect(row.dataset.childBadges).toBe('child-2:running');

    unmount(section);
  });

  it('stops showing a session as running once its wake-up is gone', async () => {
    listNotes(unwritten);
    listWakeups({ 'session-waiting': armedWakeup('child-1') });
    listChildren({ 'session-waiting': [childSession('child-1')] });
    const section = mountSection();
    await settle();
    expect(rowFor('session-waiting').dataset.type).toBe('generating-note');

    // Stop waiting, here or in another window: the repo session keeps running.
    await emitWakeup('session-waiting', NO_WAKEUP);

    const row = rowFor('session-waiting');
    expect(row.dataset.type).toBe('failed-note');
    expect(row.dataset.secondaryMeta).toBe('1 repo session still running');
    expect(row.dataset.childBadges).toBe('child-1:running');

    unmount(section);
  });

  it('shows a written note’s session as running while it waits, with its badges and no waiting line', async () => {
    listNotes(completedNote);
    listChildren({ 'session-1': [childSession('child-1'), childSession('child-2')] });
    const section = mountSection();
    await settle();
    // Not waiting: it left two repo sessions going without asking to be woken.
    expect(rowFor('session-1').dataset.type).toBe('note');
    expect(rowFor('session-1').dataset.secondaryMeta).toBe('2 repo sessions still running');

    // It arms a wake-up for one of them in a later turn.
    await emitWakeup('session-1', armedWakeup('child-2'));

    const row = rowFor('session-1');
    expect(row.dataset.type).toBe('generating-note');
    expect(row.dataset.title).toBe('A finished note');
    expect(row.dataset.secondaryMeta).toBe('');
    expect(rowText(row)).not.toMatch(/waiting/i);
    // Every repo session it has going is badged, named in the wake-up or not.
    expect(row.dataset.childBadges).toBe('child-1:running child-2:running');
    expect(resumeButton('session-1')).toBeNull();
    // A running row opens on its chat, not on the note.
    clickRow('session-1');
    expect(noteModal.props).toMatchObject({ sessionId: 'session-1', chatOpen: true });

    // The wake-up is stopped: it is the finished note again.
    await emitWakeup('session-1', NO_WAKEUP);
    expect(rowFor('session-1').dataset.type).toBe('note');

    unmount(section);
  });

  it('dates a written note’s waiting row as the finished note’s is when it has no badges', async () => {
    listNotes(completedNote);
    const section = mountSection();
    await settle();
    // The finished note's subtitle: when it was written.
    const dated = rowFor('session-1').dataset.secondaryMeta;
    expect(dated).toBeTruthy();

    // It waits on a repo session that is not among its children: the
    // children have not been read, or the target is between states.
    await emitWakeup('session-1', armedWakeup('child-1'));

    const row = rowFor('session-1');
    expect(row.dataset.type).toBe('generating-note');
    expect(row.dataset.title).toBe('A finished note');
    expect(row.dataset.childBadges).toBe('');
    // No turn is running and the note is written: nothing is being generated.
    expect(row.dataset.secondaryMeta).toBe(dated);
    expect(rowText(row)).not.toMatch(/generating|waiting/i);

    unmount(section);
  });

  it('keeps a written note’s menu actions, chat state and reply draft while its session waits', async () => {
    // Unread, with a reply in its chat the user has not seen and one of the
    // user's own left unsent.
    listNotes(noteWith({ readAt: null, lastChatMessageAt: 5, chatReadAt: null }));
    listChildren({ 'session-1': [childSession('child-1')] });
    replyDraftPresence.preview('session-1', { quotes: [], text: 'An unsent reply' });
    commandMocks.setProjectNoteRead.mockImplementation(async (noteId, read) =>
      noteWith({ id: noteId, readAt: read ? 9 : null })
    );
    const section = mountSection();
    await settle();
    // The finished note: all of it shows, the unread dot included.
    expect(rowFor('session-1').dataset).toMatchObject({
      type: 'note',
      unread: 'true',
      chatState: 'unread',
      hasDraft: 'true',
    });

    await emitWakeup('session-1', armedWakeup('child-1'));

    // The row reads as running, and like any running row carries no unread
    // dot. What belongs to the note is still there.
    const row = rowFor('session-1');
    expect(row.dataset).toMatchObject({
      type: 'generating-note',
      unread: 'false',
      chatState: 'unread',
      hasDraft: 'true',
    });
    expect(row.dataset.childBadges).toBe('child-1:running');
    expect(resumeButton('session-1')).toBeNull();
    // The note is still unread, so the menu marks it read,
    expect(menuMarkButton('session-1', 'unread')).toBeNull();
    menuMarkButton('session-1', 'read')!.click();
    await settle();
    expect(commandMocks.setProjectNoteRead.mock.calls).toEqual([['note-1', true]]);
    // and it can be referred to from a new session.
    expect(menuActionFor('session-1').dataset.hashtagRef).toBe(REF);
    writer.saveNow.mockClear();
    writer.scheduleSave.mockClear();
    loadDraftMock.mockImplementation(async () => null);
    clickReferring();
    await settle();
    expect(promptInput()).not.toBeNull();
    expect(savedPrompts().some((prompt) => prompt.includes(REF))).toBe(true);

    replyDraftPresence.preview('session-1', { quotes: [], text: '' });
    unmount(section);
  });

  it('offers to mark a read note unread while its session waits', async () => {
    listNotes(noteWith({ readAt: 5 }));
    commandMocks.getSessionWakeup.mockImplementation(async () => armedWakeup('child-1'));
    const section = mountSection();
    await settle();

    const row = rowFor('session-1');
    expect(row.dataset).toMatchObject({
      type: 'generating-note',
      unread: 'false',
      chatState: 'none',
      hasDraft: 'false',
    });
    expect(menuMarkButton('session-1', 'read')).toBeNull();
    expect(menuMarkButton('session-1', 'unread')).not.toBeNull();

    unmount(section);
  });

  // What the waiting row's unread dot is matched to: a written note whose
  // session is in a turn carries none. Unlike a waiting one it is not a
  // finished note meanwhile, so its menu offers neither the reference nor
  // the read marks, and its row shows no chat state or reply draft.
  it('shows no unread dot or note actions on a written note whose session is in a turn', async () => {
    listNotes(
      noteWith({ sessionStatus: 'running', readAt: null, lastChatMessageAt: 5, chatReadAt: null })
    );
    replyDraftPresence.preview('session-1', { quotes: [], text: 'An unsent reply' });
    const section = mountSection();
    await settle();

    expect(rowFor('session-1').dataset).toMatchObject({
      type: 'generating-note',
      unread: 'false',
      chatState: 'none',
      hasDraft: 'false',
    });
    expect(menuActionFor('session-1').dataset.hashtagRef).toBe('');
    expect(menuMarkButton('session-1', 'read')).toBeNull();
    expect(menuMarkButton('session-1', 'unread')).toBeNull();

    replyDraftPresence.preview('session-1', { quotes: [], text: '' });
    unmount(section);
  });

  it('lists a waiting session among the running ones, after the finished notes', async () => {
    // Written before the finished note, so by date alone it would come first.
    listNotes(
      { ...unwritten, createdAt: 1, updatedAt: 1, completedAt: 1 },
      { ...completedNote, createdAt: 2, updatedAt: 2, completedAt: 2 }
    );
    commandMocks.getSessionWakeup.mockImplementation(async (sessionId) =>
      sessionId === 'session-waiting' ? armedWakeup('child-1') : NO_WAKEUP
    );
    listChildren({ 'session-waiting': [childSession('child-1')] });
    const section = mountSection();
    await settle();

    const order = () =>
      [...document.querySelectorAll<HTMLElement>('[data-testid="timeline-row"]')].map(
        (row) => `${row.dataset.sessionId}:${row.dataset.type}`
      );
    expect(order()).toEqual(['session-1:note', 'session-waiting:generating-note']);

    // No longer waiting: it is a finished row again, in date order.
    await emitWakeup('session-waiting', NO_WAKEUP);
    expect(order()).toEqual(['session-waiting:failed-note', 'session-1:note']);

    unmount(section);
  });

  // `ensure` asks once per session, and events come from this Staged process
  // alone. A wake-up another instance armed or delivered while this project
  // was off screen is asked about when the project comes back.
  it('asks finished sessions about their wake-up again when the project comes back on screen', async () => {
    listNotes(
      unwritten,
      completedNote,
      failedNote('crashed', 'crashed'),
      failedNote('cancelled', 'cancelled', 'cancelled')
    );
    listWakeups({ 'session-waiting': armedWakeup('child-1') });
    listChildren({ 'session-waiting': [childSession('child-1')] });
    layerHolder.layer = reactiveProps({ active: true, visible: true, activations: 0 });
    const section = mountSection();
    await settle();
    expect(rowFor('session-waiting').dataset.type).toBe('generating-note');
    expect(rowFor('session-1').dataset.type).toBe('note');
    // Both completed sessions were asked about when the list loaded, in
    // one request.
    expect(commandMocks.getSessionWakeups.mock.calls).toEqual([[['session-waiting', 'session-1']]]);
    commandMocks.getSessionWakeups.mockClear();

    // Home covers the project. Another Staged instance delivers the first
    // session's wake-up and the second arms one; neither is announced here.
    listWakeups({ 'session-1': armedWakeup('child-2') });
    listChildren({ 'session-1': [childSession('child-2')] });
    layerHolder.layer.activations++;
    await settle();

    // The sessions that completed are asked, together; the ones that did
    // not cannot wait.
    expect(commandMocks.getSessionWakeups.mock.calls).toEqual([[['session-waiting', 'session-1']]]);
    expect(rowFor('session-waiting').dataset.type).toBe('failed-note');
    expect(rowFor('session-1').dataset.type).toBe('generating-note');
    expect(rowFor('session-1').dataset.childBadges).toBe('child-2:running');

    unmount(section);
  });

  it('does not ask about the wake-up of a session that did not complete', async () => {
    listNotes(failedNote('crashed', 'crashed'), failedNote('cancelled', 'cancelled', 'cancelled'));
    const section = mountSection();
    await settle();

    expect(commandMocks.getSessionWakeups).not.toHaveBeenCalled();

    unmount(section);
  });

  it('asks a finished session with no repo sessions going once, and again while it waits', async () => {
    listNotes(completedNote);
    const section = mountSection();
    await settle();
    expect(childQueries()).toEqual(['session-1']);

    // Something on one of the project's branches changed: nothing to re-ask.
    window.dispatchEvent(new CustomEvent('timeline-invalidated', { detail: { branchIds: null } }));
    await settle();
    await emitSessionStatus({
      sessionId: 'child-of-nobody',
      status: 'completed',
      projectId: project.id,
      branchId: 'branch-1',
    });
    expect(childQueries()).toEqual(['session-1']);

    // Armed: what it waits on is the point of its row, so it is asked again,
    // and on every change after that.
    listChildren({ 'session-1': [childSession('child-1')] });
    await emitWakeup('session-1', armedWakeup('child-1'));
    expect(childQueries()).toEqual(['session-1', 'session-1']);
    expect(rowFor('session-1').dataset.childBadges).toBe('child-1:running');

    // Known childless a moment ago, and asked all the same while it waits.
    listChildren({});
    await emitSessionStatus({
      sessionId: 'child-1',
      status: 'completed',
      projectId: project.id,
      branchId: 'branch-1',
    });
    expect(rowFor('session-1').dataset.childBadges).toBe('');
    commandMocks.listChildSessionsByParent.mockClear();
    await emitSessionStatus({
      sessionId: 'child-of-nobody',
      status: 'completed',
      projectId: project.id,
      branchId: 'branch-1',
    });
    expect(childQueries()).toContain('session-1');

    unmount(section);
  });

  it('keeps asking a finished session that left repo sessions running until they end', async () => {
    listNotes(completedNote);
    listChildren({ 'session-1': [childSession('child-1')] });
    const section = mountSection();
    await settle();
    expect(rowFor('session-1').dataset.secondaryMeta).toBe('1 repo session still running');

    listChildren({});
    await emitSessionStatus({
      sessionId: 'child-1',
      status: 'completed',
      projectId: project.id,
      branchId: 'branch-1',
    });
    expect(rowFor('session-1').dataset.childBadges).toBe('');
    // Back to the note's own subtitle, and left alone from here on.
    expect(rowFor('session-1').dataset.secondaryMeta).not.toContain('still running');
    commandMocks.listChildSessionsByParent.mockClear();
    await emitSessionStatus({
      sessionId: 'child-of-nobody',
      status: 'completed',
      projectId: project.id,
      branchId: 'branch-1',
    });
    expect(childQueries()).toEqual([]);

    unmount(section);
  });

  // A request per session was a store reader per row in the backend, all
  // taken at once: what a phone sent when it came back to a long notes list.
  it('asks about every session of its notes list in one request each for repo sessions and wake-ups', async () => {
    listNotes(
      unwritten,
      completedNote,
      noteWith({ id: 'note-2', sessionId: 'session-2' }),
      noteWith({ id: 'note-3', sessionId: 'session-3' }),
      failedNote('crashed', 'crashed')
    );
    listChildren({ 'session-2': [childSession('child-1')] });
    const section = mountSection();
    await settle();

    expect(commandMocks.listChildSessionsByParent.mock.calls).toEqual([
      [['session-waiting', 'session-1', 'session-2', 'session-3', 'session-crashed']],
    ]);
    // Only a session that completed can be waiting.
    expect(commandMocks.getSessionWakeups.mock.calls).toEqual([
      [['session-waiting', 'session-1', 'session-2', 'session-3']],
    ]);
    expect(rowFor('session-2').dataset.childBadges).toBe('child-1:running');
    expect(rowFor('session-3').dataset.childBadges).toBe('');

    unmount(section);
  });

  // Home shows a section per project, and a change that names no branch
  // has every one of them ask again at once.
  it('shares the repo sessions request with another project section asking in the same tick', async () => {
    const otherProject = { ...project, id: 'project-2', name: 'Other project' };
    const otherNote = noteWith({
      id: 'note-b',
      projectId: otherProject.id,
      sessionId: 'session-b',
    });
    commandMocks.listProjectNotes.mockImplementation(async (projectId) =>
      projectId === otherProject.id ? [otherNote] : [completedNote]
    );
    listChildren({
      'session-1': [childSession('child-1')],
      'session-b': [childSession('child-b', 'queued')],
    });
    const section = mountSection();
    const otherSection = mountSection({ project: otherProject });
    await settle();
    expect(rowFor('session-1').dataset.childBadges).toBe('child-1:running');
    expect(rowFor('session-b').dataset.childBadges).toBe('child-b:queued');
    commandMocks.listChildSessionsByParent.mockClear();

    listChildren({ 'session-b': [childSession('child-b')] });
    window.dispatchEvent(new CustomEvent('timeline-invalidated', { detail: { branchIds: null } }));
    await settle();

    // Both sections asked again, about their own sessions, in one request;
    // each took its own answer from it.
    expect(commandMocks.listChildSessionsByParent.mock.calls).toHaveLength(1);
    expect([...childQueries()].sort()).toEqual(['session-1', 'session-b']);
    expect(rowFor('session-1').dataset.childBadges).toBe('');
    expect(rowFor('session-b').dataset.childBadges).toBe('child-b:running');

    unmount(section);
    unmount(otherSection);
  });

  it('logs a failed repo sessions request and keeps the badges it had', async () => {
    listNotes(completedNote);
    listChildren({ 'session-1': [childSession('child-1')] });
    const section = mountSection();
    await settle();
    const logged = vi.spyOn(console, 'error').mockImplementation(() => {});

    commandMocks.listChildSessionsByParent.mockImplementation(async () => {
      throw new Error('offline');
    });
    await emitSessionStatus({
      sessionId: 'child-1',
      status: 'completed',
      projectId: project.id,
      branchId: 'branch-1',
    });

    expect(logged).toHaveBeenCalledWith(
      '[ProjectSection] Failed to load child sessions:',
      expect.any(Error)
    );
    expect(rowFor('session-1').dataset.childBadges).toBe('child-1:running');

    logged.mockRestore();
    unmount(section);
  });
});

describe('ProjectSection inline rename', () => {
  it('disables the pencil when no rename handler is wired', async () => {
    const section = mountSection();
    await settle();

    expect(renameButton()?.disabled).toBe(true);
    expect(document.querySelector('.project-title')?.textContent).toContain('Project');

    unmount(section);
  });

  it('keeps the pencil out of the heading so its accessible name is the project name', async () => {
    const section = mountSection({ onRenameProject: vi.fn() });
    await settle();

    const heading = document.querySelector<HTMLHeadingElement>('h2.project-title');
    expect(heading?.textContent?.trim()).toBe('Project');
    expect(heading?.querySelector('button')).toBeNull();
    const button = renameButton();
    expect(button?.parentElement).toBe(heading?.parentElement);
    expect(heading?.nextElementSibling).toBe(button);

    unmount(section);
  });

  // Safari offers the contact name on this field, and one tap on the offer
  // renames the project. The field is exempt while it matches Safari's
  // `search` keyword and `autocomplete` is `off` or absent.
  it('carries the attributes that stop Safari offering AutoFill', async () => {
    const section = mountSection({ onRenameProject: vi.fn() });
    await settle();

    const input = await openRename();
    expect(input.getAttribute('name')).toBe('search');
    expect(input.getAttribute('autocomplete')).toBe('off');
    // The spread leaves the rest of the editor as it was.
    expect(input.className.split(/\s+/)).toContain('project-name-input');
    expect(input.getAttribute('aria-label')).toBe('Project name');
    expect(input.getAttribute('title')).toBe('Project name');
    expect(input.hasAttribute('enterkeyhint')).toBe(false);
    expect(input.value).toBe('Project');

    unmount(section);
  });

  it('edits the current name in place and saves a changed name on Enter', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {});
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    expect(input.value).toBe('Project');
    // The heading stays mounted around the editor so ProjectHome's measured
    // title element keeps its identity.
    expect(input.closest('h2.project-title')).not.toBeNull();

    typeName(input, '  Renamed  ');
    pressKey(input, 'Enter');
    await settle();

    expect(onRenameProject).toHaveBeenCalledWith(project.id, 'Renamed');
    expect(nameInput()).toBeNull();
    expect(toastError).not.toHaveBeenCalled();

    unmount(section);
  });

  it('cancels on Escape or an unchanged name without calling the handler', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {});
    const section = mountSection({ onRenameProject });
    await settle();

    let input = await openRename();
    typeName(input, 'Something else');
    pressKey(input, 'Escape');
    expect(nameInput()).toBeNull();

    input = await openRename();
    typeName(input, ' Project ');
    pressKey(input, 'Enter');
    await settle();
    expect(nameInput()).toBeNull();

    expect(onRenameProject).not.toHaveBeenCalled();

    unmount(section);
  });

  it('rejects a blank name inline and keeps editing', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {});
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, '   ');
    pressKey(input, 'Enter');
    await settle();

    expect(onRenameProject).not.toHaveBeenCalled();
    expect(nameInput()).not.toBeNull();
    expect(document.querySelector('[role="alert"]')?.textContent).toBe('Project name is required');

    unmount(section);
  });

  it('reports a failed rename with a toast and keeps the editor open', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {
      throw new Error('database is locked');
    });
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, 'Renamed');
    pressKey(input, 'Enter');
    await settle();

    expect(onRenameProject).toHaveBeenCalledWith(project.id, 'Renamed');
    expect(toastError).toHaveBeenCalledWith('Unable to rename project', {
      id: RENAME_TOAST_ID,
      description: 'database is locked',
      duration: Infinity,
    });
    const stillEditing = nameInput();
    expect(stillEditing).not.toBeNull();
    expect(stillEditing?.disabled).toBe(false);
    expect(document.querySelector('[role="alert"]')?.textContent).toBe('database is locked');

    unmount(section);
  });

  it('cancels on blur after a failed save instead of re-submitting the same name', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {
      throw new Error('database is locked');
    });
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, 'Renamed');
    pressKey(input, 'Enter');
    await settle();
    expect(onRenameProject).toHaveBeenCalledTimes(1);
    expect(toastError).toHaveBeenCalledTimes(1);

    // The editor refocused after the failure; the user clicks away.
    blur(input);
    await settle();

    expect(onRenameProject).toHaveBeenCalledTimes(1);
    expect(toastError).toHaveBeenCalledTimes(1);
    // Giving up takes the pinned failure toast down with the editor.
    expect(toastDismiss).toHaveBeenCalledWith(RENAME_TOAST_ID);
    expect(nameInput()).toBeNull();
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(document.querySelector('.project-title-text')?.textContent).toBe('Project');

    unmount(section);
  });

  it('retries a failed name on Enter and replaces the toast rather than stacking one', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {
      throw new Error('database is locked');
    });
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, 'Renamed');
    pressKey(input, 'Enter');
    await settle();
    pressKey(input, 'Enter');
    await settle();

    expect(onRenameProject).toHaveBeenCalledTimes(2);
    expect(toastError).toHaveBeenCalledTimes(2);
    const ids = new Set(toastError.mock.calls.map(([, opts]) => (opts as { id: string }).id));
    expect(ids).toEqual(new Set([RENAME_TOAST_ID]));
    expect(nameInput()).not.toBeNull();

    unmount(section);
  });

  it('cancels a blank draft on blur and restores the old name', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {});
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, '   ');
    blur(input);
    await settle();

    expect(onRenameProject).not.toHaveBeenCalled();
    expect(nameInput()).toBeNull();
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(document.querySelector('.project-title-text')?.textContent).toBe('Project');

    unmount(section);
  });

  it('disables the editor while a rename is pending and closes it exactly once', async () => {
    let resolveRename!: () => void;
    const onRenameProject = vi.fn(
      (_id: string, _name: string) =>
        new Promise<void>((resolve) => {
          resolveRename = resolve;
        })
    );
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, 'Renamed');
    pressKey(input, 'Enter');
    await settle();

    expect(onRenameProject).toHaveBeenCalledTimes(1);
    expect(input.disabled).toBe(true);
    expect(document.querySelector('.project-name-editor .spinner')).not.toBeNull();

    // A second Enter, a blur and an Escape are all ignored until it settles.
    pressKey(input, 'Enter');
    blur(input);
    pressKey(input, 'Escape');
    await settle();
    expect(onRenameProject).toHaveBeenCalledTimes(1);
    expect(nameInput()).toBe(input);
    expect(input.disabled).toBe(true);

    resolveRename();
    await settle();

    expect(nameInput()).toBeNull();
    expect(document.querySelector('.project-name-editor')).toBeNull();
    expect(onRenameProject).toHaveBeenCalledTimes(1);
    expect(toastError).not.toHaveBeenCalled();

    unmount(section);
  });

  it('saves a changed draft on blur and closes the editor', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {});
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, ' Renamed on blur ');
    blur(input);
    await settle();

    expect(onRenameProject).toHaveBeenCalledWith(project.id, 'Renamed on blur');
    expect(nameInput()).toBeNull();
    expect(document.querySelector('.project-name-editor')).toBeNull();
    expect(toastError).not.toHaveBeenCalled();

    unmount(section);
  });

  it('closes the editor without renaming when a delete starts while it is open', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {});
    const props = reactiveProps({ project, branches: [], deleting: false, onRenameProject });
    const target = document.createElement('div');
    document.body.appendChild(target);
    const section = mount(ProjectSection, { target, props });
    await settle();

    const input = await openRename();
    typeName(input, 'Renamed');

    props.deleting = true;
    flushSync();
    // Disabling the input blurs it in a real browser; that blur must not save.
    blur(input);
    await settle();

    expect(onRenameProject).not.toHaveBeenCalled();
    expect(nameInput()).toBeNull();
    expect(document.querySelector('.project-title-text')?.textContent).toBe('Project');
    expect(renameButton()?.disabled).toBe(true);

    unmount(section);
  });

  it('ignores the Enter that confirms an IME composition', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {});
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, 'にほ');
    pressKey(input, 'Enter', { isComposing: true });
    await settle();

    expect(onRenameProject).not.toHaveBeenCalled();
    expect(nameInput()).toBe(input);

    // The real Enter after the composition has ended still submits.
    typeName(input, '日本');
    pressKey(input, 'Enter');
    await settle();
    expect(onRenameProject).toHaveBeenCalledWith(project.id, '日本');
    expect(nameInput()).toBeNull();

    unmount(section);
  });

  it('dismisses the pinned failure toast once a retry succeeds', async () => {
    const onRenameProject = vi
      .fn(async (_id: string, _name: string) => {})
      .mockRejectedValueOnce(new Error('database is locked'));
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, 'Renamed');
    pressKey(input, 'Enter');
    await settle();
    expect(toastError).toHaveBeenCalledTimes(1);
    expect(toastDismiss).not.toHaveBeenCalled();

    pressKey(input, 'Enter');
    await settle();

    expect(onRenameProject).toHaveBeenCalledTimes(2);
    expect(toastDismiss).toHaveBeenCalledWith(RENAME_TOAST_ID);
    expect(nameInput()).toBeNull();

    unmount(section);
  });

  it('dismisses the pinned failure toast when the editor is cancelled with Escape', async () => {
    const onRenameProject = vi.fn(async (_id: string, _name: string) => {
      throw new Error('database is locked');
    });
    const section = mountSection({ onRenameProject });
    await settle();

    const input = await openRename();
    typeName(input, 'Renamed');
    pressKey(input, 'Enter');
    await settle();
    expect(toastError).toHaveBeenCalledTimes(1);

    pressKey(input, 'Escape');
    await settle();

    expect(toastDismiss).toHaveBeenCalledWith(RENAME_TOAST_ID);
    expect(nameInput()).toBeNull();

    unmount(section);
  });
});
