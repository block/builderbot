import { flushSync, mount, unmount } from 'svelte';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  Branch,
  BranchGitState,
  BranchTimeline,
  CommitTimelineItem,
  NoteTimelineItem,
  ProjectRepo,
  WorkspaceStatus,
} from '../../types';
import type { ParentBranchCommit } from '../../commands';
import type { RestackChildrenPlan, RestackChildrenResponse } from '../../types';
import type { DragDropSubscription } from './dragDrop';
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';
import { pushStateStore } from '../../stores/pushState.svelte';

/** The props the card hands its note dialog, which is stubbed out. */
interface NoteModalProps {
  noteId?: string | null;
  title: string;
  content: string;
  sessionId?: string;
  sessionStatus?: string | null;
  chatOpen?: boolean;
  onClose: () => void;
  onStartSessionFromChat?: (
    mode: 'note' | 'commit',
    request: { prompt: string; imageIds: string[] }
  ) => Promise<boolean>;
  startSessionFromChatDisabled?: boolean;
}

/** The props the card hands its session dialog, which is stubbed out. */
interface SessionModalProps {
  sessionId: string;
}

/** The props the card hands its new-session dialog, which is stubbed out. */
interface NewSessionModalProps {
  branch?: Branch;
  hasSiblingBranches?: boolean;
}

/** The props the card hands its "Change base" dialog, which is stubbed out. */
interface ChangeBaseDialogProps {
  open: boolean;
  mode?: 'change' | 'retarget-and-restack';
  branchName: string;
  currentBase: string;
  initialBase?: string | null;
  prNumber?: number | null;
  onChangeBase?: (baseBranch: string) => unknown;
  onRestack?: () => void | Promise<void>;
  restackUnavailableReason?: string | null;
  reason?: string | null;
}

/** The props the card hands its PR button, which is stubbed out. */
interface PrButtonProps {
  stackParent?: { prNumber: number | null; prState: string | null; baseBranch?: string } | null;
  restack?: { title: string } | null;
  onRestack?: () => void;
  onRetargetBeforeCreate?: () => void;
}

/** The props the card hands its "more" menu, which is stubbed out. */
interface ActionsBarProps {
  onChangeBase?: () => void;
  onRestackChildren?: () => void;
  onRebaseBranch?: () => void;
  onNewBranchOnTop?: () => void;
  newBranchOnTopBlocker?: string | null;
  restack?: { title: string; squashBlockedReason: string } | null;
  squashBlockedReason?: string | null;
}

/** The props the card hands its header, when the header is stubbed out. */
interface HeaderInfoProps {
  onRebaseAndForcePush?: () => void;
}

/** The props the card hands its "Restack children" dialog, which is stubbed out. */
interface RestackChildrenDialogProps {
  open: boolean;
  branchName: string;
  afterRewrite?: boolean;
  onPlan: () => Promise<RestackChildrenPlan>;
  onRestack: () => Promise<RestackChildrenResponse>;
}

/** The props the card hands its push-first dialog, which is stubbed out. */
interface PushFirstDialogProps {
  flow: {
    step: { step: string };
    pushAndContinue(): Promise<void>;
    pushProgressed(): Promise<void>;
    checkAgain(): Promise<void>;
    cancel(): void;
  };
  branchName: string;
}

const {
  subscribeDragDrop,
  toast,
  cmd,
  emptyTimeline,
  noteModal,
  sessionModal,
  newSessionModal,
  changeBaseDialog,
  restackChildrenDialog,
  prButton,
  pushFirstDialog,
  actionsBar,
  headerInfo,
} = vi.hoisted(() => {
  const emptyTimeline: BranchTimeline = {
    commits: [],
    notes: [],
    reviews: [],
    images: [],
    gitState: null,
  };
  return {
    emptyTimeline,
    noteModal: { props: null as NoteModalProps | null },
    sessionModal: { props: null as SessionModalProps | null },
    newSessionModal: { props: null as NewSessionModalProps | null },
    // `props` is null while the card does not have the dialog mounted.
    changeBaseDialog: { props: null as ChangeBaseDialogProps | null, mounts: 0 },
    restackChildrenDialog: { props: null as RestackChildrenDialogProps | null, mounts: 0 },
    prButton: { props: null as PrButtonProps | null },
    pushFirstDialog: { props: null as PushFirstDialogProps | null, mounts: 0 },
    actionsBar: { props: null as ActionsBarProps | null },
    headerInfo: { real: false, props: null as HeaderInfoProps | null },
    subscribeDragDrop: vi.fn((_sub: DragDropSubscription) => () => {}),
    toast: { success: vi.fn(), error: vi.fn() },
    cmd: {
      readTextFile: vi.fn(async (_filePath: string) => '# Dropped\n\nbody'),
      createNote: vi.fn(async (_branchId: string, _title: string, _content: string) => ({})),
      createImage: vi.fn(
        async (_branchId: string | null, _projectId: string, _filePath: string) => ({
          id: 'image-1',
        })
      ),
      createImageFromData: vi.fn(
        async (
          _branchId: string | null,
          _projectId: string,
          _filename: string,
          _mimeType: string,
          _data: string
        ) => ({ id: 'image-2' })
      ),
      getBranchTimeline: vi.fn(
        async (_branchId: string, _options?: { force?: boolean }) => emptyTimeline
      ),
      startOrQueueBranchSession: vi.fn(
        async (
          _branchId: string,
          _prompt: string,
          _sessionType: string,
          _provider?: string,
          _imageIds?: string[]
        ) => ({ sessionId: 'session-new', sessionStatus: 'running' })
      ),
      startQueuedSessionInParallel: vi.fn(async (_branchId: string, _sessionId: string) => {}),
      // What the header's upstream commits hover lists once it opens.
      listParentBranchCommits: vi.fn(
        async (_branchId: string): Promise<ParentBranchCommit[]> => []
      ),
      changeBranchBase: vi.fn(
        async (_branchId: string, baseBranch: string) => `origin/${baseBranch}`
      ),
      rebaseBranch: vi.fn(
        async (
          _branchId: string,
          _provider?: string,
          _target?: 'base' | 'origin',
          _thenForcePush?: boolean
        ): Promise<{ sessionId: string; sessionStatus: string; followUpSessionId?: string }> => ({
          sessionId: 'session-rebase',
          sessionStatus: 'running',
        })
      ),
      // "Restack children": the plan the dialog reads, and the rows it queues.
      planRestackChildren: vi.fn(async (_branchId: string): Promise<RestackChildrenPlan> => ({
        branchId: 'branch-1',
        branchName: 'feature',
        waitsForPush: false,
        steps: [],
        leftOut: [],
      })),
      restackChildren: vi.fn(
        async (_branchId: string, _provider?: string): Promise<RestackChildrenResponse> => ({
          queued: [],
          leftOut: [],
        })
      ),
      invalidateBranchTimeline: vi.fn((_branchId: string) => {}),
      // Whether the branch has commits origin lacks, asked by "New Branch on Top…".
      hasUnpushedCommits: vi.fn(async (_branchId: string) => false),
      // The card's push, which "Push and Continue" starts.
      pushBranch: vi.fn(async (_branchId: string, _provider?: string, _force?: boolean) => ({
        sessionId: 'session-push',
        sessionStatus: 'running',
      })),
    },
  };
});

vi.mock('./dragDrop', () => ({ subscribeDragDrop }));
vi.mock('svelte-sonner', () => ({ toast }));
// The source module rather than `api/commands`, which only re-exports it.
// The timeline reads resolve to an empty timeline, so a running remote or a
// local card with a worktree loads and shows it.
vi.mock('../../commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../commands')>()),
  listProjectNotes: async () => [],
  getBranchTimelineWithRevalidation: () => ({ cached: null, fresh: null }),
  refreshBranchGitState: async () => {},
  ...cmd,
}));

// The card's children are stubbed out: these tests exercise the card root's
// drag-drop subscription and the "Add image" picker. The timeline stub shows
// only the "adding..." rows; the picker stub picks one PNG per button.
vi.mock(
  '../timeline/BranchTimeline.svelte',
  () => import('../sessions/testStubs/BranchTimelineStub.svelte')
);
vi.mock(
  '../timeline/ImageViewerModal.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
// The session dialog renders nothing and records the props the card gave it.
vi.mock('../sessions/SessionModal.svelte', () => ({
  default: (_anchor: unknown, props: SessionModalProps) => {
    sessionModal.props = props;
  },
}));
// The new-session dialog renders nothing and records the props the card gave it.
vi.mock('../sessions/NewSessionModal.svelte', () => ({
  default: (_anchor: unknown, props: NewSessionModalProps) => {
    newSessionModal.props = props;
  },
}));
// The note dialog renders nothing and records the props the card gave it.
vi.mock('../notes/NoteModal.svelte', () => ({
  default: (_anchor: unknown, props: NoteModalProps) => {
    noteModal.props = props;
  },
}));
vi.mock('../notes/WriteNoteModal.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock(
  '../../shared/ConfirmDeleteDialog.svelte',
  () => import('../sessions/testStubs/ConfirmDeleteDialogStub.svelte')
);
// The header renders nothing, unless a test sets `headerInfo.real` to mount
// the real one and read what it shows.
vi.mock('./BranchCardHeaderInfo.svelte', async (importOriginal) => {
  const { default: RealHeaderInfo } =
    await importOriginal<typeof import('./BranchCardHeaderInfo.svelte')>();
  return {
    default: (...args: Parameters<typeof RealHeaderInfo>) => {
      headerInfo.props = args[1] as HeaderInfoProps;
      return headerInfo.real ? RealHeaderInfo(...args) : undefined;
    },
  };
});
// The "more" menu renders nothing and records the props the card gave it.
vi.mock('./BranchCardActionsBar.svelte', () => ({
  default: (_anchor: unknown, props: ActionsBarProps) => {
    actionsBar.props = props;
  },
}));
// The "Change base" dialog renders nothing and holds the props the card gave
// it for as long as the card has it mounted, which is while it is open. The
// dialog itself is covered by its own component test.
vi.mock('./ChangeBaseDialog.svelte', async () => {
  const { onDestroy } = await import('svelte');
  return {
    default: (_anchor: unknown, props: ChangeBaseDialogProps) => {
      changeBaseDialog.props = props;
      changeBaseDialog.mounts += 1;
      onDestroy(() => (changeBaseDialog.props = null));
    },
  };
});
// The "Restack children" dialog, stubbed the same way. The dialog itself is
// covered by its own component test.
vi.mock('./RestackChildrenDialog.svelte', async () => {
  const { onDestroy } = await import('svelte');
  return {
    default: (_anchor: unknown, props: RestackChildrenDialogProps) => {
      restackChildrenDialog.props = props;
      restackChildrenDialog.mounts += 1;
      onDestroy(() => (restackChildrenDialog.props = null));
    },
  };
});
// The push-first dialog of "New Branch on Top…", stubbed the same way: it
// holds the flow the card gave it while the card has it mounted. The dialog
// is covered by its own component test.
vi.mock('./PushParentFirstDialog.svelte', async () => {
  const { onDestroy } = await import('svelte');
  return {
    default: (_anchor: unknown, props: PushFirstDialogProps) => {
      pushFirstDialog.props = props;
      pushFirstDialog.mounts += 1;
      onDestroy(() => (pushFirstDialog.props = null));
    },
  };
});
// The PR button renders nothing and records the props the card gave it. The
// button is covered by its own component tests.
vi.mock('./BranchCardPrButton.svelte', () => ({
  default: (_anchor: unknown, props: PrButtonProps) => {
    prButton.props = props;
  },
}));
vi.mock(
  './BranchImagePicker.svelte',
  () => import('../sessions/testStubs/BranchImagePickerStub.svelte')
);

import BranchCard from './BranchCard.svelte';
import { addPendingSession, removePendingSession } from './branchSessionLaunch.svelte';

const mounted: ReturnType<typeof mount>[] = [];

/** Mounts a card. Set `props.deleting` afterwards to flip its delete state. */
function mountCard(
  branch: Branch,
  extra: {
    worktreeError?: string;
    repoLabel?: ProjectRepo;
    hasSiblingBranches?: boolean;
    stackParent?: (Pick<Branch, 'prNumber' | 'prState'> & { baseBranch?: string }) | null;
    onShowStackParent?: () => void;
    stackedBranchCount?: number;
    onNewBranchOnTop?: (base: string) => void;
  } = {}
) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  const props = reactiveProps({ branch, deleting: false, ...extra });
  mounted.push(mount(BranchCard, { target, props }));
  flushSync();
  return { card: target.querySelector<HTMLElement>('.branch-card')!, props };
}

function remoteBranch(workspaceStatus: WorkspaceStatus): Branch {
  return {
    id: 'branch-1',
    projectId: 'project-1',
    projectRepoId: null,
    branchName: 'feature',
    baseBranch: 'main',
    prNumber: null,
    headRepo: null,
    branchType: 'remote',
    workspaceName: 'ws-1',
    workstationId: 1,
    workspaceStatus,
    setupComplete: true,
    worktreePath: null,
    createdAt: 1,
    updatedAt: 1,
    prState: null,
    prChecksStatus: null,
    prReviewDecision: null,
    prMergeable: null,
    prDraft: null,
    prUrl: null,
    prUpdatedAt: null,
    prFetchedAt: null,
    prHeadSha: null,
    prTitle: null,
    deferredPush: null,
    deferredPushRequestedAt: null,
  };
}

function localBranch(worktreePath: string | null): Branch {
  return {
    ...remoteBranch('running'),
    branchType: 'local',
    workspaceName: null,
    workstationId: null,
    workspaceStatus: null,
    worktreePath,
  };
}

/** A timeline whose branch is `behind` commits behind its base branch. */
function timelineBehindBase(behind: number): BranchTimeline {
  const gitState: BranchGitState = {
    headSha: 'head',
    currentBranch: 'feature',
    detachedHead: false,
    expectedBranchMatches: true,
    upstream: {
      ref: 'origin/feature',
      exists: true,
      sha: 'head',
      relation: 'inSync',
      ahead: 0,
      behind: 0,
      mergeBaseSha: 'fork',
      behindBase: behind,
    },
    base: { ref: 'origin/main', sha: 'base', commitsSinceFork: behind },
    worktree: { dirty: false, modified: 0, added: 0, deleted: 0, untracked: 0, conflicted: 0 },
    fetch: { status: 'fresh', fetchedAt: 1, error: null },
  };
  return { ...emptyTimeline, gitState };
}

/** A timeline whose git state carries `stack` as the branch's stack flags. */
function timelineWithStackFlags(stack: BranchGitState['stack']): BranchTimeline {
  const { gitState } = timelineBehindBase(0);
  return { ...emptyTimeline, gitState: { ...gitState!, stack } };
}

/** The card's one drag-drop subscription. */
function subscription() {
  expect(subscribeDragDrop).toHaveBeenCalledTimes(1);
  return subscribeDragDrop.mock.calls[0][0];
}

/** Drops `paths` on the card through its subscription. */
function drop(paths: string[]) {
  subscription().onDrop(paths);
  flushSync();
}

/** Picks one PNG through "Add image": a path on desktop, a `File` on the web. */
function pick(via: 'paths' | 'files') {
  document.querySelector<HTMLButtonElement>(`[data-testid="pick-image-${via}"]`)!.click();
  flushSync();
}

/** Titles of the "adding..." rows on the card's timeline (none without one). */
function pendingRows() {
  flushSync();
  return [...document.querySelectorAll<HTMLElement>('[data-testid="pending-add"]')].map(
    (row) => row.dataset.title
  );
}

/** Waits for a card with a timeline key to load its timeline and show it. */
async function timelineShown() {
  await vi.waitFor(() => {
    flushSync();
    expect(document.querySelector('[data-testid="branch-timeline"]')).not.toBeNull();
  });
}

/**
 * Waits until a drop or pick has fully finished, so the test can then assert
 * what it did not do: no toast, or no second one. `finished` asserts the
 * test's positive signal, such as its stores having resolved, and every
 * "adding..." row the card shows must have cleared too. A row for a file that
 * could not be stored clears as it fails, but one for a stored note or image
 * stays until the reload after the stores is over. The first check runs
 * straight away, before any store can have resolved; the rest run from a
 * timer, so by the time one passes, the microtasks queued behind the signal
 * (counting what was stored, the toast) have run as well.
 */
async function settle(finished: () => void) {
  await vi.waitFor(() => {
    finished();
    expect(pendingRows()).toEqual([]);
  });
}

afterEach(() => {
  for (const card of mounted.splice(0)) unmount(card);
  document.body.innerHTML = '';
  noteModal.props = null;
  sessionModal.props = null;
  newSessionModal.props = null;
  changeBaseDialog.props = null;
  changeBaseDialog.mounts = 0;
  restackChildrenDialog.props = null;
  restackChildrenDialog.mounts = 0;
  headerInfo.props = null;
  prButton.props = null;
  pushFirstDialog.props = null;
  pushFirstDialog.mounts = 0;
  actionsBar.props = null;
  headerInfo.real = false;
  subscribeDragDrop.mockClear();
  toast.success.mockClear();
  toast.error.mockClear();
  // Back to the implementations given to vi.fn above.
  for (const fn of Object.values(cmd)) fn.mockReset();
});

describe('BranchCard file drops', () => {
  it.each<WorkspaceStatus>(['running', 'starting', 'stopped', 'suspended', 'error'])(
    'subscribes a remote card whose workspace is %s, with its root as the drop target',
    (status) => {
      const { card } = mountCard(remoteBranch(status));

      const sub = subscription();
      expect(sub.element).toBe(card);
      expect(sub.blocking).toBeFalsy();
    }
  );

  it('highlights a remote card while files are dragged over it', () => {
    const { card } = mountCard(remoteBranch('stopped'));
    const sub = subscription();

    sub.onDragOver(true);
    flushSync();
    expect(card.classList.contains('drag-over')).toBe(true);

    sub.onDragOver(false);
    flushSync();
    expect(card.classList.contains('drag-over')).toBe(false);
  });

  it('stores the files dropped on a stopped remote card against the branch', async () => {
    mountCard(remoteBranch('stopped'));

    drop(['/tmp/a.md', '/tmp/b.png']);
    await settle(() => {
      expect(cmd.createNote).toHaveResolvedTimes(1);
      expect(cmd.createImage).toHaveResolvedTimes(1);
    });

    expect(cmd.readTextFile).toHaveBeenCalledWith('/tmp/a.md');
    expect(cmd.createNote).toHaveBeenCalledWith('branch-1', 'Dropped', 'body');
    expect(cmd.createImage).toHaveBeenCalledWith('branch-1', 'project-1', '/tmp/b.png');
  });

  it('creates the notes in drop order when the files are read out of order', async () => {
    // The backend reads the files concurrently: the big one dropped first
    // answers last.
    const reads = new Map<string, (content: string) => void>();
    cmd.readTextFile.mockImplementation(
      (filePath) => new Promise<string>((resolve) => reads.set(filePath, resolve))
    );
    mountCard(remoteBranch('stopped'));

    drop(['/tmp/big.md', '/tmp/small.md', '/tmp/tiny.md']);
    await vi.waitFor(() => expect(reads.size).toBe(3));
    reads.get('/tmp/tiny.md')!('tiny body');
    reads.get('/tmp/small.md')!('small body');
    // Give a note created as soon as its own read answered the time to be.
    await new Promise((resolve) => setTimeout(resolve, 0));
    reads.get('/tmp/big.md')!('big body');
    await settle(() => expect(cmd.createNote).toHaveResolvedTimes(3));

    expect(cmd.createNote.mock.calls.map(([, title]) => title)).toEqual(['big', 'small', 'tiny']);
  });

  it('stores the rest in drop order, and reports the one file that could not be read', async () => {
    const reads = new Map<
      string,
      { answer: (content: string) => void; fail: (reason: Error) => void }
    >();
    cmd.readTextFile.mockImplementation(
      (filePath) => new Promise<string>((answer, fail) => reads.set(filePath, { answer, fail }))
    );
    mountCard(remoteBranch('running'));
    await timelineShown();
    // Hold the reload after the stores open, so the stored notes keep their
    // "adding..." rows and the failed file's row can be told from them.
    let landReload!: () => void;
    cmd.getBranchTimeline.mockImplementationOnce(
      () => new Promise((resolve) => (landReload = () => resolve(emptyTimeline)))
    );

    drop(['/tmp/first.md', '/tmp/bad.md', '/tmp/third.md', '/tmp/fourth.md']);
    await vi.waitFor(() => expect(reads.size).toBe(4));
    expect(pendingRows()).toEqual(['first', 'bad', 'third', 'fourth']);

    // The reads come back out of order, the failure among them, and the
    // first file's last. Until it is back nothing is created or reported.
    reads.get('/tmp/fourth.md')!.answer('fourth body');
    reads.get('/tmp/bad.md')!.fail(new Error('unreadable'));
    reads.get('/tmp/third.md')!.answer('third body');
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(cmd.createNote).not.toHaveBeenCalled();
    expect(toast.error).not.toHaveBeenCalled();
    expect(pendingRows()).toEqual(['first', 'bad', 'third', 'fourth']);

    reads.get('/tmp/first.md')!.answer('first body');
    await vi.waitFor(() => expect(cmd.getBranchTimeline).toHaveBeenCalledTimes(2));

    // The failed read skipped its own file only.
    expect(cmd.createNote.mock.calls.map(([, title]) => title)).toEqual([
      'first',
      'third',
      'fourth',
    ]);
    expect(cmd.createNote).toHaveResolvedTimes(3);
    expect(toast.error).toHaveBeenCalledTimes(1);
    expect(toast.error).toHaveBeenCalledWith('Error', {
      description: 'Could not read "bad" \u2014 unreadable',
    });
    // Its row is gone as it fails; the stored notes keep theirs for the reload.
    expect(pendingRows()).toEqual(['first', 'third', 'fourth']);

    landReload();
    await settle(() => expect(cmd.getBranchTimeline).toHaveResolvedTimes(2));
    expect(toast.error).toHaveBeenCalledTimes(1);
  });
});

describe('BranchCard header parent pill', () => {
  beforeAll(() => {
    // jsdom has no Web Animations, which the behind count's fade-in starts.
    Element.prototype.animate = () => ({ cancel: () => {} }) as unknown as Animation;
  });

  afterAll(() => {
    delete (Element.prototype as Partial<Element>).animate;
  });

  /** Mounts a running remote card with the real header, and returns the header. */
  function mountRemoteHeader() {
    headerInfo.real = true;
    const { card } = mountCard({
      ...remoteBranch('running'),
      baseBranch: 'origin/main',
      // Shaped like a sibling git branch, which is what made it misleading.
      workspaceName: 'feature-cdb498',
    });
    return card.querySelector<HTMLElement>('.card-header')!;
  }

  it('names the base branch on a remote card, not the Blox workstation', () => {
    const header = mountRemoteHeader();

    const pills = [...header.querySelectorAll<HTMLElement>('.branch-capsule')];
    expect(pills.map((pill) => pill.textContent?.trim())).toEqual(['main']);
    expect(pills[0].title).toBe('main');
    expect(header.textContent).not.toContain('feature-cdb498');
  });

  it('names the base branch in the behind count tooltip and the upstream commits hover', async () => {
    cmd.getBranchTimeline.mockResolvedValue(timelineBehindBase(2));
    const header = mountRemoteHeader();

    // The count arrives with the timeline. Its tooltip says "checking for
    // updates" until the git state refresh that follows the load settles.
    await vi.waitFor(() => {
      flushSync();
      const pills = [...header.querySelectorAll<HTMLElement>('.branch-capsule')];
      expect(pills.map((pill) => pill.title)).toEqual(['main \u00b7 2 commits behind']);
      expect(pills[0].textContent?.replace(/\s+/g, '')).toBe('main+2');
    });

    // Resting the pointer on the pill opens the upstream commits hover after
    // a short delay. The clock is faked for the hover alone and its timers
    // are run by hand, so a busy machine cannot stretch that delay past the
    // wait below, which then rides on mocked promises like the others here.
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      header.querySelector('.hover-anchor')!.dispatchEvent(new MouseEvent('mouseenter'));
      vi.runOnlyPendingTimers();
      // Nothing may be left on the fake clock: restoring the real one drops it.
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
    await vi.waitFor(() => {
      flushSync();
      expect(header.querySelector('.commits-popover .popover-status')?.textContent).toBe(
        'No upstream commits available.'
      );
    });
    const popover = header.querySelector<HTMLElement>('.commits-popover')!;
    expect(cmd.listParentBranchCommits).toHaveBeenCalledWith('branch-1');
    expect(popover.getAttribute('aria-label')).toBe('Upstream commits on main');
    expect(popover.querySelector('.popover-title')!.textContent).toBe('Upstream changes in main');
    expect(popover.querySelector('.popover-count')!.textContent).toBe('+2');

    // Not in the text, and not in a tooltip or an aria-label either.
    expect(header.outerHTML).not.toContain('feature-cdb498');
  });
});

// The fork a pull request is headed in is recorded on the branch, so two
// branches of one project repo label that repo differently.
describe('BranchCard header repo label', () => {
  const repo: ProjectRepo = {
    id: 'repo-1',
    projectId: 'project-1',
    githubRepo: 'acme/widgets',
    subpath: null,
    isPrimary: true,
    reason: null,
    createdAt: 0,
    updatedAt: 0,
  };

  /** The repo the header of a card for `branch` on `repo` names. */
  function headerRepo(branch: Partial<Branch>): string | undefined {
    headerInfo.real = true;
    const { card } = mountCard(
      { ...localBranch('/tmp/worktree'), projectRepoId: repo.id, ...branch },
      { repoLabel: repo }
    );
    return card.querySelector<HTMLElement>('.card-header .repo-name .repo-label')?.title;
  }

  it("names the fork on the branch imported from the fork's pull request", () => {
    expect(headerRepo({ prNumber: 12, headRepo: 'forker/widgets' })).toBe('forker/widgets');
  });

  // Several branches of one repository carry the same repo label, so their
  // cards lead with the branch name. A repo with one branch reads as before.
  describe('with and without another branch of the repository in the project', () => {
    /** What the header of a card on `repo` shows, line by line. */
    function header(extra: { hasSiblingBranches?: boolean; worktreeError?: string } = {}) {
      headerInfo.real = true;
      const { card } = mountCard(
        {
          ...localBranch(extra.worktreeError ? null : '/tmp/worktree'),
          projectRepoId: repo.id,
          branchName: 'feature-b',
          baseBranch: 'origin/main',
        },
        { repoLabel: repo, ...extra }
      );
      const read = () => {
        const el = card.querySelector<HTMLElement>('.card-header .header-left')!;
        return {
          title: el.querySelector('.repo-name')?.textContent?.trim(),
          titleIsRepo: el.querySelector('.repo-name .repo-label') !== null,
          capsules: [...el.querySelectorAll('.header-meta .branch-capsule')].map((capsule) =>
            capsule.textContent?.trim()
          ),
          repoUnderTitle:
            el.querySelector<HTMLElement>('.header-meta .repo-context .repo-label')?.title ?? null,
        };
      };
      return { read };
    }

    it('leads with the repo, then branch › base, for a repo with one branch', () => {
      expect(header().read()).toEqual({
        title: 'acme/widgets',
        titleIsRepo: true,
        capsules: ['feature-b', 'main'],
        repoUnderTitle: null,
      });
    });

    it('leads with the branch, then the repo and the base, for a repo with several', () => {
      expect(header({ hasSiblingBranches: true }).read()).toEqual({
        title: 'feature-b',
        titleIsRepo: false,
        capsules: ['main'],
        repoUnderTitle: 'acme/widgets',
      });
    });

    it('leads with the branch on a card whose worktree failed, too', () => {
      expect(
        header({ hasSiblingBranches: true, worktreeError: 'already checked out' }).read()
      ).toMatchObject({ title: 'feature-b', repoUnderTitle: 'acme/widgets' });
    });

    // The new-session dialog's header shows the repo, which the siblings
    // share, so the card tells it when to name the branch as well.
    it('tells its new-session dialog whether the repository has other branches', async () => {
      const { card } = mountCard(
        { ...localBranch('/tmp/worktree'), projectRepoId: repo.id, branchName: 'feature-b' },
        { repoLabel: repo, hasSiblingBranches: true }
      );
      await vi.waitFor(() => expect(card.querySelector('[data-testid="new-note"]')).not.toBeNull());
      card.querySelector<HTMLButtonElement>('[data-testid="new-note"]')!.click();
      flushSync();

      expect(newSessionModal.props?.branch?.branchName).toBe('feature-b');
      expect(newSessionModal.props?.hasSiblingBranches).toBe(true);
    });
  });

  // A branch whose base is another branch of the project is stacked on it.
  // Its base capsule says so, and leads to the parent's card.
  describe('for a branch stacked on another branch', () => {
    const stackedOnApi: Partial<Branch> = {
      projectRepoId: repo.id,
      branchName: 'feat-auth-ui',
      baseBranch: 'origin/feat-auth-api',
      stack: { parentBranchId: 'api', externalBase: null, depth: 1, position: 1, cycle: false },
    };

    /** Mounts a card on `repo` with the real header and reads its base capsule. */
    function stackedHeader(
      branch: Partial<Branch>,
      extra: Parameters<typeof mountCard>[1] & { worktreeFailed?: boolean } = {}
    ) {
      headerInfo.real = true;
      const { worktreeFailed, ...cardProps } = extra;
      const { card, props } = mountCard(
        { ...localBranch(worktreeFailed ? null : '/tmp/worktree'), ...branch },
        {
          repoLabel: repo,
          ...(worktreeFailed ? { worktreeError: 'already checked out' } : {}),
          ...cardProps,
        }
      );
      const meta = () => card.querySelector<HTMLElement>('.card-header .header-meta')!;
      const capsules = () => [...meta().querySelectorAll<HTMLElement>('.branch-capsule')];
      /** The base capsule: the last one on the line. */
      const base = () => capsules().at(-1)!;
      return { card, props, meta, capsules, base };
    }

    it('says "Stacked on" with the parent\'s pull request, and marks the capsule', () => {
      const { base, capsules } = stackedHeader(stackedOnApi, {
        stackParent: { prNumber: 101, prState: 'OPEN' },
        onShowStackParent: () => {},
      });

      // Repo-led, as for a repo with one branch here: branch › base.
      expect(capsules().map((capsule) => capsule.textContent?.trim())).toEqual([
        'feat-auth-ui',
        'feat-auth-api',
      ]);
      expect(base().title).toBe('Stacked on feat-auth-api (PR #101)');
      expect(base().querySelector('svg.stack-icon')).not.toBeNull();
      // The branch's own capsule is not marked.
      expect(capsules()[0].querySelector('svg')).toBeNull();
    });

    it('fits the branch-led header of a repo with several branches', () => {
      const { card, base, capsules } = stackedHeader(stackedOnApi, {
        hasSiblingBranches: true,
        stackParent: { prNumber: 101, prState: 'OPEN' },
        onShowStackParent: () => {},
      });

      expect(card.querySelector('.card-header .repo-name')?.textContent?.trim()).toBe(
        'feat-auth-ui'
      );
      // Under the title: the repo, then the one capsule.
      expect(card.querySelector('.header-meta .repo-context')).not.toBeNull();
      expect(capsules().map((capsule) => capsule.textContent?.trim())).toEqual(['feat-auth-api']);
      expect(base().title).toBe('Stacked on feat-auth-api (PR #101)');
      expect(base().querySelector('svg.stack-icon')).not.toBeNull();
    });

    it("brings the parent's card into view when the capsule is clicked", () => {
      const onShowStackParent = vi.fn();
      const { base } = stackedHeader(stackedOnApi, {
        stackParent: { prNumber: 101, prState: 'OPEN' },
        onShowStackParent,
      });

      expect(base().tagName).toBe('BUTTON');
      expect(base().getAttribute('aria-label')).toBe('Stacked on feat-auth-api (PR #101)');
      base().click();

      expect(onShowStackParent).toHaveBeenCalledOnce();
    });

    it('is not a button while the list does not have the parent', () => {
      const { base } = stackedHeader(stackedOnApi);

      expect(base().tagName).toBe('SPAN');
      expect(base().title).toBe('Stacked on feat-auth-api');
      expect(base().querySelector('svg.stack-icon')).not.toBeNull();
    });

    it('says a base the project does not have is not in the project', () => {
      const { base } = stackedHeader({
        projectRepoId: repo.id,
        branchName: 'perf-cache-metrics',
        baseBranch: 'origin/release/2.0',
        stack: {
          parentBranchId: null,
          externalBase: 'release/2.0',
          depth: 0,
          position: 0,
          cycle: false,
        },
      });

      expect(base().tagName).toBe('SPAN');
      expect(base().textContent?.trim()).toBe('release/2.0 \u00b7 not in project');
      expect(base().title).toBe('Stacked on release/2.0, a branch this project does not have');
      expect(base().querySelector('svg.stack-icon')).not.toBeNull();
    });

    it('leaves the capsule of a root as it was', () => {
      const { base } = stackedHeader({
        projectRepoId: repo.id,
        baseBranch: 'origin/main',
        stack: { parentBranchId: null, externalBase: null, depth: 0, position: 0, cycle: false },
      });

      expect(base().tagName).toBe('SPAN');
      expect(base().textContent?.trim()).toBe('main');
      expect(base().title).toBe('main');
      expect(base().querySelector('svg')).toBeNull();
    });

    it('says it on a card whose worktree failed, too', () => {
      const onShowStackParent = vi.fn();
      const { base } = stackedHeader(stackedOnApi, {
        worktreeFailed: true,
        stackParent: { prNumber: 101, prState: 'OPEN' },
        onShowStackParent,
      });

      expect(base().title).toBe('Stacked on feat-auth-api (PR #101)');
      base().click();
      expect(onShowStackParent).toHaveBeenCalledOnce();
    });

    it('follows the parent: its pull request, and its leaving the list', () => {
      const { base, props } = stackedHeader(stackedOnApi, {
        stackParent: { prNumber: null, prState: null },
        onShowStackParent: () => {},
      });
      expect(base().title).toBe('Stacked on feat-auth-api');

      props.stackParent = { prNumber: 101, prState: 'OPEN' };
      flushSync();
      expect(base().title).toBe('Stacked on feat-auth-api (PR #101)');

      props.stackParent = null;
      props.onShowStackParent = undefined;
      flushSync();
      expect(base().tagName).toBe('SPAN');
      expect(base().title).toBe('Stacked on feat-auth-api');
    });

    // What is out of step in the stack is said in chips after the capsule,
    // and a branch whose diff includes its parent's commits says so over
    // its timeline.
    describe('when the stack is out of step', () => {
      const chips = (meta: () => HTMLElement) =>
        [...meta().querySelectorAll<HTMLElement>('[data-stack-chip]')].map((chip) => ({
          kind: chip.dataset.stackChip,
          label: chip.textContent,
        }));
      const banner = (card: HTMLElement) =>
        card.querySelector<HTMLElement>('.card-content .stack-stale-banner');

      it('shows no chip and no notice for a stack that is in order', async () => {
        cmd.getBranchTimeline.mockResolvedValue(
          timelineWithStackFlags({
            needsRestack: false,
            parentRewritten: false,
            containsMergedParent: false,
            parentCommits: null,
          })
        );
        const { card, meta } = stackedHeader(stackedOnApi, {
          stackParent: { prNumber: 101, prState: 'OPEN' },
        });
        await timelineShown();

        expect(chips(meta)).toEqual([]);
        expect(banner(card)).toBeNull();
      });

      it('shows none for a git state from before the flags', async () => {
        cmd.getBranchTimeline.mockResolvedValue(timelineBehindBase(0));
        const { card, meta } = stackedHeader(stackedOnApi);
        await timelineShown();

        expect(chips(meta)).toEqual([]);
        expect(banner(card)).toBeNull();
      });

      it('says "parent merged" from the parent\'s pull request, before any git state', () => {
        const { meta, props } = stackedHeader(stackedOnApi, {
          stackParent: { prNumber: 101, prState: 'MERGED' },
        });

        expect(chips(meta)).toEqual([{ kind: 'parent-merged', label: 'parent merged' }]);

        props.stackParent = { prNumber: 101, prState: 'OPEN' };
        flushSync();
        expect(chips(meta)).toEqual([]);
      });

      describe('a merged parent', () => {
        const mergedParent = { prNumber: 101, prState: 'MERGED', baseBranch: 'origin/main' };
        const withPr: Partial<Branch> = { ...stackedOnApi, prNumber: 102, prState: 'OPEN' };

        function mergedChip(meta: () => HTMLElement): HTMLElement {
          return meta().querySelector<HTMLElement>('[data-stack-chip="parent-merged"]')!;
        }

        it('offers "Retarget and restack" on the chip, onto the parent\'s own base', () => {
          const { meta } = stackedHeader(withPr, { stackParent: mergedParent });
          const chip = mergedChip(meta);

          expect(chip.tagName).toBe('BUTTON');
          expect(chip.getAttribute('aria-label')).toBe(
            'feat-auth-api (PR #101) has been merged. This branch is still based on it. Retarget this branch to main and restack it.'
          );
          expect(changeBaseDialog.props).toBeNull();

          chip.click();
          flushSync();

          const dialog = changeBaseDialog.props!;
          expect(dialog.open).toBe(true);
          expect(dialog.mode).toBe('retarget-and-restack');
          expect(dialog.initialBase).toBe('main');
          expect(dialog.branchName).toBe('feat-auth-ui');
          expect(dialog.currentBase).toBe('origin/feat-auth-api');
          // The branch's own pull request is the one retargeted.
          expect(dialog.prNumber).toBe(102);
        });

        it('changes the base in the app, then starts the rebase that restacks', async () => {
          const { meta } = stackedHeader(withPr, { stackParent: mergedParent });
          mergedChip(meta).click();
          flushSync();
          const dialog = changeBaseDialog.props!;

          await dialog.onChangeBase!('main');
          expect(cmd.changeBranchBase).toHaveBeenCalledWith('branch-1', 'main');
          expect(cmd.rebaseBranch).not.toHaveBeenCalled();

          await dialog.onRestack!();
          expect(cmd.rebaseBranch).toHaveBeenCalledTimes(1);
          expect(cmd.rebaseBranch.mock.calls[0][0]).toBe('branch-1');
        });

        it('opens the same retarget from "Create PR", and says why no pull request was made', () => {
          stackedHeader(stackedOnApi, { stackParent: mergedParent });
          expect(prButton.props!.stackParent).toEqual(mergedParent);
          expect(changeBaseDialog.props).toBeNull();

          prButton.props!.onRetargetBeforeCreate!();
          flushSync();

          const dialog = changeBaseDialog.props!;
          expect(dialog.open).toBe(true);
          expect(dialog.mode).toBe('retarget-and-restack');
          expect(dialog.initialBase).toBe('main');
          expect(dialog.reason).toBe(
            'feat-auth-api (PR #101) has been merged. This branch is still based on it. Retarget and restack it first, then create its pull request.'
          );
          // No pull request yet, so none is retargeted.
          expect(dialog.prNumber).toBeNull();
        });

        it('gives the reason only when the dialog is opened for a pull request', () => {
          const { meta } = stackedHeader(stackedOnApi, { stackParent: mergedParent });
          prButton.props!.onRetargetBeforeCreate!();
          flushSync();
          expect(changeBaseDialog.props!.reason).not.toBeNull();
          changeBaseDialog.props!.open = false;
          flushSync();

          mergedChip(meta).click();
          flushSync();
          expect(changeBaseDialog.props!.open).toBe(true);
          expect(changeBaseDialog.props!.reason).toBeNull();

          changeBaseDialog.props!.open = false;
          flushSync();
          actionsBar.props!.onChangeBase!();
          flushSync();
          expect(changeBaseDialog.props!.reason).toBeNull();
        });

        it('leaves "Create PR" to the app when there is no retarget to offer', () => {
          // The parent's base is not known, so the chip has no action.
          stackedHeader(stackedOnApi, { stackParent: { prNumber: 101, prState: 'MERGED' } });
          expect(prButton.props!.onRetargetBeforeCreate).toBeUndefined();
        });

        it('leaves the chip as text on a card whose worktree failed', () => {
          const { meta } = stackedHeader(withPr, {
            stackParent: mergedParent,
            worktreeFailed: true,
          });

          expect(mergedChip(meta).tagName).toBe('SPAN');
          expect(mergedChip(meta).textContent).toBe('parent merged');
        });

        it("leaves the chip as text while the parent's base is not known", () => {
          const { meta } = stackedHeader(withPr, {
            stackParent: { prNumber: 101, prState: 'MERGED' },
          });

          expect(mergedChip(meta).tagName).toBe('SPAN');
        });
      });

      describe('the PR button', () => {
        it('creates a pull request without a retarget while the parent is open', () => {
          const parent = { prNumber: 101, prState: 'OPEN', baseBranch: 'origin/main' };
          stackedHeader(stackedOnApi, { stackParent: parent });

          expect(prButton.props!.stackParent).toEqual(parent);
          expect(prButton.props!.onRetargetBeforeCreate).toBeUndefined();
          expect(prButton.props!.restack).toBeNull();
        });

        it('is given the restack, and starts the rebase that restacks, once git says the branch carries its parent', async () => {
          cmd.getBranchTimeline.mockResolvedValue(
            timelineWithStackFlags({
              needsRestack: false,
              parentRewritten: false,
              containsMergedParent: true,
              parentCommits: {
                tipSha: 'a'.repeat(40),
                count: 3,
                mergedPrNumber: 101,
                mergedBranchName: 'feat-auth-api',
              },
            })
          );
          stackedHeader({
            projectRepoId: repo.id,
            branchName: 'feat-auth-ui',
            baseBranch: 'origin/main',
            prNumber: 102,
            prState: 'OPEN',
            stack: {
              parentBranchId: null,
              externalBase: null,
              depth: 0,
              position: 0,
              cycle: false,
            },
          });

          await vi.waitFor(() => {
            flushSync();
            expect(prButton.props!.restack?.title).toContain('Restack');
          });
          expect(cmd.rebaseBranch).not.toHaveBeenCalled();

          prButton.props!.onRestack!();
          await vi.waitFor(() => expect(cmd.rebaseBranch).toHaveBeenCalledTimes(1));
          expect(cmd.rebaseBranch.mock.calls[0][0]).toBe('branch-1');
        });
      });

      describe('"Change Base…" in the menu', () => {
        it("opens the dialog on the branch's own base, to change it and offer a restack", () => {
          stackedHeader(stackedOnApi, { stackParent: { prNumber: 101, prState: 'OPEN' } });
          expect(changeBaseDialog.props).toBeNull();

          actionsBar.props!.onChangeBase!();
          flushSync();

          const dialog = changeBaseDialog.props!;
          expect(dialog.open).toBe(true);
          expect(dialog.mode).toBe('change');
          expect(dialog.initialBase).toBeNull();
          expect(dialog.currentBase).toBe('origin/feat-auth-api');
          expect(dialog.prNumber).toBeNull();
          expect(dialog.onRestack).toBeTypeOf('function');
        });

        it('retargets no pull request that is merged or closed', () => {
          for (const prState of ['MERGED', 'CLOSED']) {
            stackedHeader({ ...stackedOnApi, prNumber: 102, prState });
            actionsBar.props!.onChangeBase!();
            flushSync();
            expect(changeBaseDialog.props!.prNumber).toBeNull();
            for (const card of mounted.splice(0)) unmount(card);
          }
          stackedHeader({ ...stackedOnApi, prNumber: 102, prState: null });
          actionsBar.props!.onChangeBase!();
          flushSync();
          expect(changeBaseDialog.props!.prNumber).toBe(102);
        });

        it('opens from the menu again after the chip, on the current base', () => {
          const { meta } = stackedHeader(stackedOnApi, {
            stackParent: { prNumber: 101, prState: 'MERGED', baseBranch: 'main' },
          });
          meta().querySelector<HTMLElement>('[data-stack-chip="parent-merged"]')!.click();
          flushSync();
          expect(changeBaseDialog.props!.mode).toBe('retarget-and-restack');
          changeBaseDialog.props!.open = false;
          flushSync();

          actionsBar.props!.onChangeBase!();
          flushSync();

          expect(changeBaseDialog.props!.open).toBe(true);
          expect(changeBaseDialog.props!.mode).toBe('change');
          expect(changeBaseDialog.props!.initialBase).toBeNull();
        });
      });

      it('says "cycle" for a branch on a loop of bases, on a card whose worktree failed too', () => {
        const onLoop: Partial<Branch> = {
          ...stackedOnApi,
          stack: { ...stackedOnApi.stack!, cycle: true },
        };

        for (const worktreeFailed of [false, true]) {
          const { meta } = stackedHeader(onLoop, { worktreeFailed });
          expect(chips(meta)).toEqual([{ kind: 'cycle', label: 'cycle' }]);
        }
      });

      it('says "behind parent" once git reports the parent moved, with no notice', async () => {
        cmd.getBranchTimeline.mockResolvedValue(
          timelineWithStackFlags({
            needsRestack: true,
            parentRewritten: false,
            containsMergedParent: false,
            parentCommits: null,
          })
        );
        const { card, meta } = stackedHeader(stackedOnApi, {
          stackParent: { prNumber: 101, prState: 'OPEN' },
        });

        await vi.waitFor(() => {
          flushSync();
          expect(chips(meta)).toEqual([{ kind: 'behind-parent', label: 'behind parent' }]);
        });
        expect(banner(card)).toBeNull();
      });

      it('names the merged parent a retargeted branch still contains, and says so over the timeline', async () => {
        cmd.getBranchTimeline.mockResolvedValue(
          timelineWithStackFlags({
            needsRestack: false,
            parentRewritten: false,
            containsMergedParent: true,
            parentCommits: {
              tipSha: 'a'.repeat(40),
              count: 3,
              mergedPrNumber: 101,
              mergedBranchName: 'feat-auth-api',
            },
          })
        );
        // GitHub moved the branch's base to the parent's base: it is a root.
        const { card, meta } = stackedHeader({
          projectRepoId: repo.id,
          branchName: 'feat-auth-ui',
          baseBranch: 'origin/main',
          stack: { parentBranchId: null, externalBase: null, depth: 0, position: 0, cycle: false },
        });

        await vi.waitFor(() => {
          flushSync();
          expect(chips(meta)).toEqual([{ kind: 'contains-merged', label: 'contains merged #101' }]);
        });
        expect(banner(card)?.textContent?.replace(/\s+/g, ' ').trim()).toBe(
          'Includes 3 commits from feat-auth-api (merged as #101). Restack to remove them.'
        );
      });

      // A squash-merged parent whose lines the base touched again: git
      // shows neither that the base has the parent's change nor that it
      // lacks it. The card must not look clean, and must not say "Restack".
      it('says what git could not show about a merged parent, and holds the squash for a rebase', async () => {
        cmd.getBranchTimeline.mockResolvedValue(
          timelineWithStackFlags({
            needsRestack: false,
            parentRewritten: false,
            containsMergedParent: false,
            parentCommits: null,
            unshownMergedParent: {
              tipSha: 'c'.repeat(40),
              count: 2,
              mergedPrNumber: 101,
              mergedBranchName: 'feat-auth-api',
            },
          })
        );
        const { card, meta } = stackedHeader({
          projectRepoId: repo.id,
          branchName: 'feat-auth-ui',
          baseBranch: 'origin/main',
          stack: { parentBranchId: null, externalBase: null, depth: 0, position: 0, cycle: false },
        });

        await vi.waitFor(() => {
          flushSync();
          expect(chips(meta)).toEqual([{ kind: 'contains-merged', label: 'contains merged #101' }]);
        });
        expect(
          meta().querySelector<HTMLElement>('[data-stack-chip="contains-merged"]')!.title
        ).toBe(
          'This branch still has 2 commits from feat-auth-api, which was merged as PR #101. Git could not show whether main already has their changes, so a rebase keeps them. Rebase this branch before squashing it.'
        );
        expect(banner(card)?.textContent?.replace(/\s+/g, ' ').trim()).toBe(
          'Includes 2 commits from feat-auth-api (merged as #101). Git could not show whether main already has their changes, so a rebase keeps them and may stop on one that conflicts. Where it stops, a commit whose change main already has can be skipped. Rebase before squashing.'
        );
        // The rebase is a plain one, and the squash waits for it.
        expect(actionsBar.props!.restack).toBeNull();
        expect(actionsBar.props!.squashBlockedReason).toBe(
          'Rebase first. This branch has 2 commits from feat-auth-api (merged as #101), and git could not show whether main already has their changes. A squash would fold them into its one commit.'
        );
      });

      it('holds no squash for a branch git has an answer about', async () => {
        cmd.getBranchTimeline.mockResolvedValue(
          timelineWithStackFlags({
            needsRestack: false,
            parentRewritten: false,
            containsMergedParent: false,
            parentCommits: null,
          })
        );
        stackedHeader(stackedOnApi, { stackParent: { prNumber: 101, prState: 'OPEN' } });
        await timelineShown();

        expect(actionsBar.props!.restack).toBeNull();
        expect(actionsBar.props!.squashBlockedReason).toBeNull();
      });

      it('says the parent was rewritten, with the notice naming the base', async () => {
        cmd.getBranchTimeline.mockResolvedValue(
          timelineWithStackFlags({
            needsRestack: true,
            parentRewritten: true,
            containsMergedParent: false,
            parentCommits: {
              tipSha: 'b'.repeat(40),
              count: 1,
              mergedPrNumber: null,
              mergedBranchName: null,
            },
          })
        );
        const { card, meta } = stackedHeader(stackedOnApi, {
          stackParent: { prNumber: 101, prState: 'OPEN' },
        });

        await vi.waitFor(() => {
          flushSync();
          expect(chips(meta)).toEqual([{ kind: 'parent-rewritten', label: 'parent rewritten' }]);
        });
        expect(banner(card)?.textContent?.replace(/\s+/g, ' ').trim()).toContain(
          'Includes 1 commit from an earlier version of feat-auth-api, which was rewritten.'
        );
      });

      // A push of the parent writes nothing of this branch's, so the app
      // announces the branches stacked on the pushed one as changed. A client
      // answers `branch-changed` with `invalidateBranchTimeline`, and that is
      // all this card hears of the push. The real one is called here: the
      // mocked module's is a spy.
      it('reads again and shows the chip when it is announced after a push of its parent', async () => {
        const upToDate = {
          needsRestack: false,
          parentRewritten: false,
          containsMergedParent: false,
          parentCommits: null,
        };
        cmd.getBranchTimeline.mockResolvedValue(timelineWithStackFlags(upToDate));
        const { meta } = stackedHeader(stackedOnApi, {
          stackParent: { prNumber: 101, prState: 'OPEN' },
        });
        await vi.waitFor(() => expect(cmd.getBranchTimeline).toHaveResolvedTimes(1));
        flushSync();
        expect(chips(meta)).toEqual([]);

        cmd.getBranchTimeline.mockResolvedValue(
          timelineWithStackFlags({ ...upToDate, needsRestack: true })
        );
        const { invalidateBranchTimeline } =
          await vi.importActual<typeof import('../../commands')>('../../commands');
        invalidateBranchTimeline('branch-1');

        await vi.waitFor(() => {
          flushSync();
          expect(chips(meta)).toEqual([{ kind: 'behind-parent', label: 'behind parent' }]);
        });
        expect(cmd.getBranchTimeline).toHaveBeenLastCalledWith('branch-1', { force: true });
      });

      it('does not read again when another branch is announced', async () => {
        cmd.getBranchTimeline.mockResolvedValue(timelineWithStackFlags(undefined));
        stackedHeader(stackedOnApi, { stackParent: { prNumber: 101, prState: 'OPEN' } });
        await vi.waitFor(() => expect(cmd.getBranchTimeline).toHaveResolvedTimes(1));

        const { invalidateBranchTimeline } =
          await vi.importActual<typeof import('../../commands')>('../../commands');
        invalidateBranchTimeline('some-other-branch');
        await Promise.resolve();

        expect(cmd.getBranchTimeline).toHaveBeenCalledTimes(1);
      });
    });

    describe('when the branch is behind its parent', () => {
      beforeAll(() => {
        // jsdom has no Web Animations, which the behind count's fade-in starts.
        Element.prototype.animate = () => ({ cancel: () => {} }) as unknown as Animation;
      });

      afterAll(() => {
        delete (Element.prototype as Partial<Element>).animate;
      });

      beforeEach(() => {
        cmd.getBranchTimeline.mockResolvedValue(timelineBehindBase(2));
      });

      /** The stacked card once its behind count has arrived. */
      async function behindHeader(onShowStackParent: () => void) {
        const header = stackedHeader(stackedOnApi, {
          stackParent: { prNumber: 101, prState: 'OPEN' },
          onShowStackParent,
        });
        await vi.waitFor(() => {
          flushSync();
          expect(header.base().title).toBe(
            'Stacked on feat-auth-api (PR #101) \u00b7 2 commits behind'
          );
        });
        return header;
      }

      function press(el: HTMLElement, pointerType: string) {
        const down = new MouseEvent('pointerdown', { bubbles: true });
        Object.defineProperty(down, 'pointerType', { value: pointerType });
        el.dispatchEvent(down);
        el.click();
        flushSync();
      }

      it('keeps the count beside the parent, and the count in the tooltip', async () => {
        const { base } = await behindHeader(() => {});

        expect(base().textContent?.replace(/\s+/g, '')).toBe('feat-auth-api+2');
        expect(base().tagName).toBe('BUTTON');
      });

      /** The header's rebase button, whichever of its two names it has. */
      const rebaseButton = (card: HTMLElement) =>
        [...card.querySelectorAll<HTMLButtonElement>('.card-header button')].find((button) =>
          ['Rebase', 'Restack'].includes(button.textContent?.trim() ?? '')
        );

      it('offers a rebase while the parent has only gained commits', async () => {
        const { card } = await behindHeader(() => {});

        const button = rebaseButton(card)!;
        expect(button.textContent?.trim()).toBe('Rebase');
        expect(button.parentElement!.title).toMatch(/^Rebase onto parent\. Merge commits/);
      });

      it("offers a restack once the branch carries its parent's old commits", async () => {
        const { gitState } = timelineBehindBase(2);
        cmd.getBranchTimeline.mockResolvedValue({
          ...emptyTimeline,
          gitState: {
            ...gitState!,
            stack: {
              needsRestack: true,
              parentRewritten: true,
              containsMergedParent: false,
              parentCommits: {
                tipSha: 'b'.repeat(40),
                count: 1,
                mergedPrNumber: null,
                mergedBranchName: null,
              },
            },
          },
        });
        const { card } = await behindHeader(() => {});

        const button = rebaseButton(card)!;
        expect(button.textContent?.trim()).toBe('Restack');
        expect(button.parentElement!.title).toMatch(
          /^Restack onto feat-auth-api: rebase this branch's own commits and leave behind the 1 commit it has from an earlier version of feat-auth-api\./
        );
      });

      it("goes to the parent's card on a mouse click", async () => {
        const onShowStackParent = vi.fn();
        const { base } = await behindHeader(onShowStackParent);

        press(base(), 'mouse');

        expect(onShowStackParent).toHaveBeenCalledOnce();
      });

      it("leaves a touch to the list of the parent's new commits", async () => {
        const onShowStackParent = vi.fn();
        const { base, card } = await behindHeader(onShowStackParent);

        press(base(), 'touch');

        // The tap opened the commits popover and did not move the page.
        expect(onShowStackParent).not.toHaveBeenCalled();
        await vi.waitFor(() => {
          flushSync();
          expect(
            card.querySelector('.commits-popover[aria-label="Upstream commits on feat-auth-api"]')
          ).not.toBeNull();
        });
      });
    });
  });
});

describe('BranchCard while it is being deleted', () => {
  it('takes neither the highlight nor the files dropped on it', async () => {
    const { card, props } = mountCard(remoteBranch('stopped'));
    const sub = subscription();

    props.deleting = true;
    flushSync();
    sub.onDragOver(true);
    flushSync();
    expect(card.classList.contains('drag-over')).toBe(false);
    drop(['/tmp/during-delete.md', '/tmp/during-delete.png']);

    // The delete failed and the card is back. A drop now is stored, and once
    // it has settled, anything the drop above set off would have shown too.
    props.deleting = false;
    flushSync();
    drop(['/tmp/after.md']);
    await settle(() => expect(cmd.createNote).toHaveResolved());

    expect(cmd.readTextFile).toHaveBeenCalledTimes(1);
    expect(cmd.readTextFile).toHaveBeenCalledWith('/tmp/after.md');
    expect(cmd.createImage).not.toHaveBeenCalled();
    expect(toast.error).not.toHaveBeenCalled();
    expect(toast.success).toHaveBeenCalledTimes(1);
    expect(toast.success).toHaveBeenCalledWith('Added 1 file', expect.anything());
  });
});

describe('BranchCard drops the timeline cannot show yet', () => {
  it.each<WorkspaceStatus>(['starting', 'stopped', 'suspended', 'error'])(
    'confirms the stored files once on a remote card whose workspace is %s',
    async (status) => {
      mountCard(remoteBranch(status));

      drop(['/tmp/a.md', '/tmp/b.png']);
      await settle(() => {
        expect(cmd.createNote).toHaveResolvedTimes(1);
        expect(cmd.createImage).toHaveResolvedTimes(1);
      });

      expect(toast.success).toHaveBeenCalledTimes(1);
      expect(toast.success).toHaveBeenCalledWith('Added 2 files', {
        description: 'They will appear on the timeline once the workspace is running.',
      });
    }
  );

  it('reloads the timeline once a stopped remote card that had loaded it runs again', async () => {
    const { props } = mountCard(remoteBranch('running'));
    await timelineShown();
    expect(cmd.getBranchTimeline).toHaveBeenCalledTimes(1);

    props.branch = remoteBranch('stopped');
    flushSync();
    drop(['/tmp/b.png']);
    await settle(() => expect(cmd.createImage).toHaveResolvedTimes(1));
    expect(toast.success).toHaveBeenCalledWith('Added 1 file', {
      description: 'It will appear on the timeline once the workspace is running.',
    });
    // The store's invalidation is ignored while the workspace is stopped.
    window.dispatchEvent(
      new CustomEvent('timeline-invalidated', { detail: { branchIds: ['branch-1'] } })
    );
    expect(cmd.getBranchTimeline).toHaveBeenCalledTimes(1);

    props.branch = remoteBranch('running');
    flushSync();
    await vi.waitFor(() => expect(cmd.getBranchTimeline).toHaveResolvedTimes(2));
    await timelineShown();
  });

  it('confirms the stored files on a local card with no worktree', async () => {
    mountCard(localBranch(null));

    drop(['/tmp/b.png']);
    await settle(() => expect(cmd.createImage).toHaveResolvedTimes(1));

    expect(toast.success).toHaveBeenCalledTimes(1);
    expect(toast.success).toHaveBeenCalledWith('Added 1 file', {
      description: 'It will appear on the timeline once the worktree is ready.',
    });
  });

  it('confirms the stored files on a local card whose worktree failed', async () => {
    mountCard(localBranch(null), { worktreeError: 'disk full' });

    drop(['/tmp/b.png']);
    await settle(() => expect(cmd.createImage).toHaveResolvedTimes(1));

    expect(toast.success).toHaveBeenCalledTimes(1);
    expect(toast.success).toHaveBeenCalledWith('Added 1 file', {
      description: 'It will appear on the timeline once a retry creates the worktree.',
    });
  });

  it('confirms the stored files on a card showing a failed timeline load', async () => {
    cmd.getBranchTimeline.mockRejectedValue(new Error('git failed'));
    const { card } = mountCard(remoteBranch('running'));
    await vi.waitFor(() => {
      flushSync();
      expect(card.querySelector('.error')?.textContent).toContain('git failed');
    });

    drop(['/tmp/b.png']);
    // The reload after the store fails too, so the card still shows the error.
    await settle(() => {
      expect(cmd.createImage).toHaveResolvedTimes(1);
      expect(cmd.getBranchTimeline).toHaveBeenCalledTimes(2);
    });

    expect(toast.success).toHaveBeenCalledTimes(1);
    expect(toast.success).toHaveBeenCalledWith('Added 1 file', {
      description: 'It will appear once the timeline loads.',
    });
  });

  it('confirms the stored files on a loaded card whose reload fails', async () => {
    mountCard(remoteBranch('running'));
    await timelineShown();
    cmd.getBranchTimeline.mockRejectedValue(new Error('git failed'));

    drop(['/tmp/b.png']);
    // The reload after the store fails, so the card keeps its old timeline.
    await settle(() => {
      expect(cmd.createImage).toHaveResolvedTimes(1);
      expect(cmd.getBranchTimeline).toHaveBeenCalledTimes(2);
    });

    expect(toast.success).toHaveBeenCalledTimes(1);
    expect(toast.success).toHaveBeenCalledWith('Added 1 file', {
      description: 'It will appear once the timeline loads.',
    });
  });

  it('counts only the files that were stored, and still reports the rest', async () => {
    cmd.readTextFile.mockImplementation(async (filePath) => {
      if (filePath === '/tmp/bad.md') throw new Error('unreadable');
      return 'body';
    });
    mountCard(remoteBranch('stopped'));

    drop(['/tmp/a.md', '/tmp/bad.md', '/tmp/b.png']);
    await settle(() => {
      expect(cmd.createNote).toHaveResolvedTimes(1);
      expect(cmd.createImage).toHaveResolvedTimes(1);
      expect(toast.error).toHaveBeenCalledTimes(1);
    });

    expect(toast.error).toHaveBeenCalledWith('Error', {
      description: 'Could not read "bad" — unreadable',
    });
    expect(toast.success).toHaveBeenCalledTimes(1);
    expect(toast.success).toHaveBeenCalledWith('Added 2 files', expect.anything());
  });

  it.each([
    ['a stopped remote card', () => remoteBranch('stopped')],
    ['a local card with no worktree', () => localBranch(null)],
  ])('confirms nothing on %s when no file was stored', async (_label, branch) => {
    cmd.readTextFile.mockRejectedValue(new Error('unreadable'));
    cmd.createImage.mockRejectedValue(new Error('too large'));
    mountCard(branch());

    drop(['/tmp/bad.md', '/tmp/bad.png']);
    // One error toast for the unreadable file, one for the rejected image.
    await settle(() => {
      expect(cmd.createImage).toHaveBeenCalledTimes(1);
      expect(toast.error).toHaveBeenCalledTimes(2);
    });

    expect(toast.success).not.toHaveBeenCalled();
  });

  it.each([
    ['a remote card whose workspace is running', () => remoteBranch('running')],
    ['a local card with a worktree', () => localBranch('/tmp/worktree')],
  ])('leaves %s to its "adding..." rows', async (_label, branch) => {
    mountCard(branch());
    await timelineShown();

    drop(['/tmp/a.md', '/tmp/b.png']);
    expect(pendingRows()).toEqual(['a', 'b.png']);
    await settle(() => {
      expect(cmd.createNote).toHaveResolvedTimes(1);
      expect(cmd.createImage).toHaveResolvedTimes(1);
    });

    expect(toast.success).not.toHaveBeenCalled();
  });

  it('keeps a stored note\'s "adding..." row until the reload after it has landed', async () => {
    mountCard(remoteBranch('running'));
    await timelineShown();
    let landReload!: () => void;
    cmd.getBranchTimeline.mockImplementationOnce(
      () => new Promise((resolve) => (landReload = () => resolve(emptyTimeline)))
    );

    drop(['/tmp/a.md']);
    // The reload after the store, held open.
    await vi.waitFor(() => expect(cmd.getBranchTimeline).toHaveBeenCalledTimes(2));
    expect(cmd.createNote).toHaveResolvedTimes(1);
    expect(pendingRows()).toEqual(['a']);

    landReload();
    await settle(() => expect(cmd.getBranchTimeline).toHaveResolvedTimes(2));
  });
});

describe('BranchCard "Add image" picks the timeline cannot show yet', () => {
  it.each([
    [
      'a remote card whose workspace is starting',
      () => remoteBranch('starting'),
      'the workspace is running',
    ],
    ['a local card with no worktree', () => localBranch(null), 'the worktree is ready'],
  ])('confirms an image picked on %s', async (_label, branch, until) => {
    mountCard(branch());

    pick('paths');
    expect(pendingRows()).toEqual(['picked.png']);
    await settle(() => expect(cmd.createImage).toHaveResolvedTimes(1));

    expect(cmd.createImage).toHaveBeenCalledWith('branch-1', 'project-1', '/tmp/picked.png');
    expect(toast.success).toHaveBeenCalledTimes(1);
    expect(toast.success).toHaveBeenCalledWith('Added 1 file', {
      description: `It will appear on the timeline once ${until}.`,
    });
  });

  it('confirms an image picked through the web file input', async () => {
    mountCard(localBranch(null));

    pick('files');
    await settle(() => expect(cmd.createImageFromData).toHaveResolvedTimes(1));

    expect(cmd.createImageFromData).toHaveBeenCalledWith(
      'branch-1',
      'project-1',
      'picked.png',
      'image/png',
      btoa('png')
    );
    expect(toast.success).toHaveBeenCalledTimes(1);
    expect(toast.success).toHaveBeenCalledWith('Added 1 file', {
      description: 'It will appear on the timeline once the worktree is ready.',
    });
  });

  it('confirms nothing when the picked image is rejected', async () => {
    cmd.createImage.mockRejectedValue(new Error('too large'));
    mountCard(localBranch(null));

    pick('paths');
    await settle(() => {
      expect(cmd.createImage).toHaveBeenCalledTimes(1);
      expect(toast.error).toHaveBeenCalledTimes(1);
    });

    expect(toast.success).not.toHaveBeenCalled();
  });

  it('leaves an image picked on a card with a timeline to its "adding..." row', async () => {
    mountCard(remoteBranch('running'));
    await timelineShown();

    pick('paths');
    expect(pendingRows()).toEqual(['picked.png']);
    await settle(() => expect(cmd.createImage).toHaveResolvedTimes(1));

    expect(toast.success).not.toHaveBeenCalled();
  });
});

describe("BranchCard new session from a note's chat composer", () => {
  const request = { prompt: 'Re: #note:note-1\n\nSplit it up', imageIds: ['image-9'] };

  /** Opens the card's note dialog and returns the props it was given. */
  async function openNote() {
    mountCard(localBranch('/work/tree'));
    await timelineShown();
    document.querySelector<HTMLButtonElement>('[data-testid="open-note"]')!.click();
    flushSync();
    expect(noteModal.props?.noteId).toBe('note-1');
    return noteModal.props!;
  }

  it("starts the chosen kind on the card's branch, as its own buttons do, with the prompt and attachments", async () => {
    const modal = await openNote();
    expect(modal.startSessionFromChatDisabled).toBe(false);

    await expect(modal.onStartSessionFromChat!('commit', request)).resolves.toBe(true);

    expect(cmd.startOrQueueBranchSession).toHaveBeenCalledTimes(1);
    const [branchId, prompt, sessionType, , imageIds] = cmd.startOrQueueBranchSession.mock.calls[0];
    expect({ branchId, prompt, sessionType, imageIds }).toEqual({
      branchId: 'branch-1',
      prompt: request.prompt,
      sessionType: 'commit',
      imageIds: ['image-9'],
    });
    expect(toast.error).not.toHaveBeenCalled();
  });

  it('reports a start that failed, so the composer keeps the draft', async () => {
    const modal = await openNote();
    cmd.startOrQueueBranchSession.mockRejectedValueOnce(new Error('worktree is gone'));

    await expect(modal.onStartSessionFromChat!('note', request)).resolves.toBe(false);

    expect(toast.error).toHaveBeenCalledWith(
      'Unable to start session',
      expect.objectContaining({ description: 'worktree is gone' })
    );
  });

  it('disables the actions while a session start is already in flight', async () => {
    const modal = await openNote();
    let finish!: (response: { sessionId: string; sessionStatus: string }) => void;
    cmd.startOrQueueBranchSession.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        })
    );

    const started = modal.onStartSessionFromChat!('note', request);
    flushSync();
    expect(modal.startSessionFromChatDisabled).toBe(true);

    finish({ sessionId: 'session-new', sessionStatus: 'running' });
    await expect(started).resolves.toBe(true);
    flushSync();
    expect(modal.startSessionFromChatDisabled).toBe(false);
  });
});

describe('BranchCard opening the session behind a queued, running or failed row', () => {
  function note(overrides: Partial<NoteTimelineItem>): NoteTimelineItem {
    return {
      id: 'note-1',
      title: 'Plan',
      content: '',
      sessionId: 'note-session',
      sessionStatus: 'running',
      completionReason: null,
      isPollingForNote: false,
      createdAt: 1,
      updatedAt: 2,
      completedAt: null,
      suggestedNextCommitStep: null,
      suggestedNextNoteStep: null,
      subtype: null,
      lastChatMessageAt: null,
      chatReadAt: null,
      readAt: null,
      ...overrides,
    };
  }

  function pendingCommit(overrides: Partial<CommitTimelineItem>): CommitTimelineItem {
    return {
      id: 'commit-1',
      sha: '',
      shortSha: '',
      subject: 'Fix the bug',
      author: '',
      authorEmail: '',
      timestamp: 1,
      sortTimestamp: 1,
      order: 0,
      sessionId: 'commit-session',
      sessionStatus: 'running',
      completionReason: null,
      isOwnCommit: true,
      ...overrides,
    };
  }

  /** Mounts a card on `timeline` and clicks the row of `sessionId`. */
  async function clickSessionRow(timeline: BranchTimeline, sessionId: string) {
    cmd.getBranchTimeline.mockResolvedValue(timeline);
    mountCard(localBranch('/work/tree'));
    await vi.waitFor(() => {
      flushSync();
      expect(sessionRow(sessionId)).not.toBeNull();
    });
    sessionRow(sessionId)!.click();
    flushSync();
  }

  function sessionRow(sessionId: string) {
    return document.querySelector<HTMLButtonElement>(
      `[data-testid="open-session"][data-session-id="${sessionId}"]`
    );
  }

  it('opens a note being rewritten on its content, with the chat open', async () => {
    await clickSessionRow(
      { ...emptyTimeline, notes: [note({ content: 'Previous body', sessionStatus: 'running' })] },
      'note-session'
    );

    expect(noteModal.props).toMatchObject({
      noteId: 'note-1',
      title: 'Plan',
      content: 'Previous body',
      sessionId: 'note-session',
      sessionStatus: 'running',
      chatOpen: true,
    });
    expect(sessionModal.props).toBeNull();
  });

  it("opens a note's first run on the chat alone: the stub has no content yet", async () => {
    await clickSessionRow(
      { ...emptyTimeline, notes: [note({ content: '', sessionStatus: 'queued' })] },
      'note-session'
    );

    expect(noteModal.props).toMatchObject({
      noteId: 'note-1',
      content: '',
      sessionStatus: 'queued',
      chatOpen: true,
    });
    expect(sessionModal.props).toBeNull();
  });

  it('opens a failed note on its chat, where the end notice and Resume are', async () => {
    await clickSessionRow(
      {
        ...emptyTimeline,
        notes: [note({ content: '', sessionStatus: 'error', completionReason: 'crashed' })],
      },
      'note-session'
    );

    expect(noteModal.props).toMatchObject({ noteId: 'note-1', content: '', chatOpen: true });
    expect(sessionModal.props).toBeNull();
  });

  it('opens a placeholder note, which the timeline does not list yet, with empty content', async () => {
    addPendingSession('branch-1', {
      key: 'pending-note',
      type: 'generating-note',
      title: 'Write the plan',
      sessionId: 'placeholder-session',
    });
    try {
      await clickSessionRow(emptyTimeline, 'placeholder-session');

      expect(noteModal.props).toMatchObject({
        title: 'Write the plan',
        content: '',
        sessionId: 'placeholder-session',
        sessionStatus: 'running',
        chatOpen: true,
      });
      expect(noteModal.props!.noteId).toBeUndefined();
      expect(sessionModal.props).toBeNull();
    } finally {
      removePendingSession('branch-1', 'pending-note');
    }
  });

  it.each(['queued', 'running', 'error'])(
    'opens the session dialog for a commit session that is %s',
    async (sessionStatus) => {
      await clickSessionRow(
        { ...emptyTimeline, commits: [pendingCommit({ sessionStatus })] },
        'commit-session'
      );

      expect(sessionModal.props?.sessionId).toBe('commit-session');
      expect(noteModal.props).toBeNull();
    }
  );
});

describe('BranchCard "Start in parallel" on a queued commit row', () => {
  /** Picks the action on the timeline's queued row. */
  function startInParallel() {
    document.querySelector<HTMLButtonElement>('[data-testid="start-in-parallel"]')!.click();
    flushSync();
  }

  function timelineIsRemote() {
    return document.querySelector<HTMLElement>('[data-testid="branch-timeline"]')!.dataset.remote;
  }

  it('asks the backend to convert and start the session, then reloads the timeline', async () => {
    mountCard(localBranch('/work/tree'));
    await timelineShown();
    const loads = cmd.getBranchTimeline.mock.calls.length;

    startInParallel();

    expect(cmd.startQueuedSessionInParallel.mock.calls).toEqual([['branch-1', 'queued-session']]);
    await vi.waitFor(() => expect(cmd.getBranchTimeline.mock.calls.length).toBeGreaterThan(loads));
    expect(toast.error).not.toHaveBeenCalled();
  });

  it("reports the backend's reason when it refuses, and reloads the row", async () => {
    mountCard(localBranch('/work/tree'));
    await timelineShown();
    const loads = cmd.getBranchTimeline.mock.calls.length;
    cmd.startQueuedSessionInParallel.mockRejectedValueOnce(
      "This session has already started in the branch's worktree"
    );

    startInParallel();

    await vi.waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        'Start in parallel failed',
        expect.objectContaining({
          description: "This session has already started in the branch's worktree",
        })
      )
    );
    await vi.waitFor(() => expect(cmd.getBranchTimeline.mock.calls.length).toBeGreaterThan(loads));
  });

  it('tells the timeline whether the branch is remote, which rules the mode out', async () => {
    mountCard(localBranch('/work/tree'));
    await timelineShown();
    expect(timelineIsRemote()).toBe('false');
    for (const card of mounted.splice(0)) unmount(card);
    document.body.innerHTML = '';

    mountCard(remoteBranch('running'));
    await timelineShown();
    expect(timelineIsRemote()).toBe('true');
  });
});

// "New Branch on Top…" in the card's menu. The card asks the app whether its
// branch has commits origin lacks. It asks for the add-branch form only for a
// branch that has none, and otherwise leaves the request with the push-first
// dialog: the form is never opened on an unpushed parent.
describe('BranchCard "New Branch on Top…"', () => {
  const repo: ProjectRepo = {
    id: 'repo-1',
    projectId: 'project-1',
    githubRepo: 'acme/widgets',
    subpath: null,
    isPrimary: true,
    reason: null,
    createdAt: 0,
    updatedAt: 0,
  };

  it('is offered only where the project view can open the form', () => {
    mountCard(localBranch('/work/tree'), { repoLabel: repo });
    expect(actionsBar.props!.onNewBranchOnTop).toBeUndefined();
    for (const card of mounted.splice(0)) unmount(card);

    mountCard(localBranch('/work/tree'), { repoLabel: repo, onNewBranchOnTop: vi.fn() });
    expect(actionsBar.props!.onNewBranchOnTop).toBeTypeOf('function');
    expect(actionsBar.props!.newBranchOnTopBlocker).toBeNull();
  });

  it('opens the form on a pushed branch, with the branch as the base', async () => {
    const onNewBranchOnTop = vi.fn();
    mountCard(localBranch('/work/tree'), { repoLabel: repo, onNewBranchOnTop });

    actionsBar.props!.onNewBranchOnTop!();

    await vi.waitFor(() => expect(onNewBranchOnTop).toHaveBeenCalledExactlyOnceWith('feature'));
    expect(cmd.hasUnpushedCommits).toHaveBeenCalledExactlyOnceWith('branch-1');
    expect(pushFirstDialog.props).toBeNull();
  });

  it('does not open the form on a branch with commits origin lacks', async () => {
    cmd.hasUnpushedCommits.mockResolvedValue(true);
    const onNewBranchOnTop = vi.fn();
    mountCard(localBranch('/work/tree'), { repoLabel: repo, onNewBranchOnTop });

    actionsBar.props!.onNewBranchOnTop!();

    await vi.waitFor(() => {
      flushSync();
      expect(pushFirstDialog.props?.flow.step.step).toBe('offer');
    });
    expect(pushFirstDialog.props!.branchName).toBe('feature');
    expect(onNewBranchOnTop).not.toHaveBeenCalled();
  });

  it('reports a check that failed, and opens nothing', async () => {
    cmd.hasUnpushedCommits.mockRejectedValue(new Error('git timed out'));
    const onNewBranchOnTop = vi.fn();
    mountCard(localBranch('/work/tree'), { repoLabel: repo, onNewBranchOnTop });

    actionsBar.props!.onNewBranchOnTop!();

    await vi.waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        'Could not check whether the branch is pushed',
        expect.objectContaining({ description: 'git timed out' })
      )
    );
    expect(onNewBranchOnTop).not.toHaveBeenCalled();
    expect(pushFirstDialog.props).toBeNull();
  });

  it('holds the entry, with the reason, on a merged or fork pull request', () => {
    mountCard(
      { ...localBranch('/work/tree'), prNumber: 12, prState: 'MERGED' },
      { repoLabel: repo, onNewBranchOnTop: vi.fn() }
    );
    expect(actionsBar.props!.newBranchOnTopBlocker).toBe(
      'Pull request #12 is merged. Add the new branch on the branch it was merged into.'
    );
    for (const card of mounted.splice(0)) unmount(card);

    mountCard(
      { ...localBranch('/work/tree'), prNumber: 13, headRepo: 'someone/widgets' },
      { repoLabel: repo, onNewBranchOnTop: vi.fn() }
    );
    expect(actionsBar.props!.newBranchOnTopBlocker).toBe(
      "This branch's pull request comes from the fork someone/widgets, so it has no branch on origin for another branch to be based on."
    );
  });

  // The push-first dialog is what watches the push it starts, so the card
  // keeps the one it mounted for the offer until the request is over.
  it('keeps the push-first dialog mounted from the offer through its push', async () => {
    cmd.hasUnpushedCommits.mockResolvedValue(true);
    const onNewBranchOnTop = vi.fn();
    mountCard(localBranch('/work/tree'), { repoLabel: repo, onNewBranchOnTop });
    try {
      // Not mounted for the check the menu item makes, which shows nothing.
      actionsBar.props!.onNewBranchOnTop!();
      flushSync();
      expect(pushFirstDialog.props).toBeNull();

      await vi.waitFor(() => {
        flushSync();
        expect(pushFirstDialog.props?.flow.step.step).toBe('offer');
      });
      const flow = pushFirstDialog.props!.flow;

      await flow.pushAndContinue();
      flushSync();

      expect(cmd.pushBranch).toHaveBeenCalledTimes(1);
      expect(flow.step.step).toBe('pushing');
      expect(pushFirstDialog.props?.flow).toBe(flow);
      expect(pushFirstDialog.mounts).toBe(1);

      // The push fails, and "Check Again" asks the app in the same dialog.
      pushStateStore.setPushError('branch-1', 'no network');
      flushSync();
      await flow.pushProgressed();
      flushSync();
      expect(flow.step.step).toBe('failed');
      cmd.hasUnpushedCommits.mockResolvedValue(false);
      const checking = flow.checkAgain();
      flushSync();
      expect(flow.step.step).toBe('rechecking');
      expect(pushFirstDialog.props?.flow).toBe(flow);
      expect(pushFirstDialog.mounts).toBe(1);

      // Pushed in the meantime: the form opens and the dialog goes.
      await checking;
      flushSync();
      expect(onNewBranchOnTop).toHaveBeenCalledExactlyOnceWith('feature');
      expect(pushFirstDialog.props).toBeNull();
    } finally {
      pushStateStore.clearPushState('branch-1');
    }
  });
});

// The three dialogs a card opens for a stack were mounted with every card
// for its whole life: three dialog roots, with their effects, on each card
// of a project where none is ever opened. They are mounted while open, like
// the card's other dialogs.
describe('BranchCard stack dialogs', () => {
  function mountedDialogs() {
    return {
      changeBase: changeBaseDialog.props !== null,
      restackChildren: restackChildrenDialog.props !== null,
      pushFirst: pushFirstDialog.props !== null,
    };
  }
  const none = { changeBase: false, restackChildren: false, pushFirst: false };

  it('mounts none of them with the card', async () => {
    mountCard(localBranch('/work/tree'), {
      stackedBranchCount: 2,
      onNewBranchOnTop: vi.fn(),
    });
    await vi.waitFor(() => expect(cmd.getBranchTimeline).toHaveBeenCalled());
    flushSync();

    expect(mountedDialogs()).toEqual(none);
    expect(changeBaseDialog.mounts).toBe(0);
    expect(restackChildrenDialog.mounts).toBe(0);
    expect(pushFirstDialog.mounts).toBe(0);
  });

  it('mounts each one when it opens, already open, and drops it when it closes', async () => {
    cmd.hasUnpushedCommits.mockResolvedValue(true);
    mountCard(localBranch('/work/tree'), {
      stackedBranchCount: 2,
      onNewBranchOnTop: vi.fn(),
    });

    actionsBar.props!.onChangeBase!();
    flushSync();
    expect(mountedDialogs()).toEqual({ ...none, changeBase: true });
    // Open at its mount, which is the rising edge the dialog resets on.
    expect(changeBaseDialog.props!.open).toBe(true);
    changeBaseDialog.props!.open = false;
    flushSync();
    expect(mountedDialogs()).toEqual(none);

    actionsBar.props!.onRestackChildren!();
    flushSync();
    expect(mountedDialogs()).toEqual({ ...none, restackChildren: true });
    expect(restackChildrenDialog.props!.open).toBe(true);
    restackChildrenDialog.props!.open = false;
    flushSync();
    expect(mountedDialogs()).toEqual(none);

    actionsBar.props!.onNewBranchOnTop!();
    await vi.waitFor(() => {
      flushSync();
      expect(mountedDialogs()).toEqual({ ...none, pushFirst: true });
    });
    pushFirstDialog.props!.flow.cancel();
    flushSync();
    expect(mountedDialogs()).toEqual(none);

    // Each opening is a fresh mount.
    actionsBar.props!.onChangeBase!();
    flushSync();
    expect(changeBaseDialog.mounts).toBe(2);
  });
});

// "Restack children" is only ever offered: from the menu of a branch that
// has branches stacked on it, and after "Rebase and force push" on one.
// Either way the card opens the dialog, and the restacks are queued only by
// the dialog's confirmation.
describe('BranchCard "Restack Children…"', () => {
  const queued: RestackChildrenResponse = {
    queued: [
      { branchId: 'child-1', branchName: 'feat-b', rebaseSessionId: 'rb', pushSessionId: 'pb' },
      { branchId: 'child-2', branchName: 'feat-c', rebaseSessionId: 'rc', pushSessionId: 'pc' },
    ],
    leftOut: [],
  };

  it('is offered in the menu only for a branch that has branches stacked on it', () => {
    mountCard(localBranch('/work/tree'));
    expect(actionsBar.props!.onRestackChildren).toBeUndefined();
    for (const card of mounted.splice(0)) unmount(card);

    mountCard(localBranch('/work/tree'), { stackedBranchCount: 2 });
    expect(actionsBar.props!.onRestackChildren).toBeTypeOf('function');
    expect(restackChildrenDialog.props).toBeNull();
  });

  it('opens the dialog from the menu and asks the app for nothing itself', () => {
    mountCard(localBranch('/work/tree'), { stackedBranchCount: 2 });

    actionsBar.props!.onRestackChildren!();
    flushSync();

    const dialog = restackChildrenDialog.props!;
    expect(dialog.open).toBe(true);
    expect(dialog.branchName).toBe('feature');
    expect(dialog.afterRewrite).toBe(false);
    // The dialog reads the plan and queues the rows; the card does neither.
    expect(cmd.planRestackChildren).not.toHaveBeenCalled();
    expect(cmd.restackChildren).not.toHaveBeenCalled();
  });

  it('reads the plan of this branch for the dialog', async () => {
    mountCard(localBranch('/work/tree'), { stackedBranchCount: 2 });
    actionsBar.props!.onRestackChildren!();
    flushSync();

    await restackChildrenDialog.props!.onPlan();

    expect(cmd.planRestackChildren).toHaveBeenCalledExactlyOnceWith('branch-1');
    expect(cmd.restackChildren).not.toHaveBeenCalled();
  });

  it('queues the restacks on confirm, then refreshes each child and follows its force push', async () => {
    cmd.restackChildren.mockResolvedValue(queued);
    const track = vi.spyOn(pushStateStore, 'trackPushIfIdle');
    mountCard(localBranch('/work/tree'), { stackedBranchCount: 2 });
    actionsBar.props!.onRestackChildren!();
    flushSync();

    await expect(restackChildrenDialog.props!.onRestack()).resolves.toBe(queued);

    expect(cmd.restackChildren).toHaveBeenCalledTimes(1);
    expect(cmd.restackChildren.mock.calls[0][0]).toBe('branch-1');
    // Queueing a session publishes nothing, so the children's cards are told.
    expect(cmd.invalidateBranchTimeline.mock.calls).toEqual([['child-1'], ['child-2']]);
    expect(track.mock.calls).toEqual([
      ['child-1', 'pb', 'queued', true],
      ['child-2', 'pc', 'queued', true],
    ]);
    track.mockRestore();
  });

  it("leaves the app's refusal to the dialog", async () => {
    cmd.restackChildren.mockRejectedValue(new Error('This project is being transferred.'));
    mountCard(localBranch('/work/tree'), { stackedBranchCount: 2 });
    actionsBar.props!.onRestackChildren!();
    flushSync();

    await expect(restackChildrenDialog.props!.onRestack()).rejects.toThrow(
      'This project is being transferred.'
    );
    expect(cmd.invalidateBranchTimeline).not.toHaveBeenCalled();
    expect(toast.error).not.toHaveBeenCalled();
  });

  describe('after "Rebase and force push"', () => {
    const rebaseThenPush = {
      sessionId: 'session-rebase',
      sessionStatus: 'running',
      followUpSessionId: 'session-force-push',
    };

    it('offers the restack of the branches stacked on the branch, and queues nothing for them', async () => {
      cmd.rebaseBranch.mockResolvedValue(rebaseThenPush);
      mountCard(localBranch('/work/tree'), { stackedBranchCount: 2 });

      headerInfo.props!.onRebaseAndForcePush!();

      await vi.waitFor(() => {
        flushSync();
        expect(restackChildrenDialog.props?.open).toBe(true);
      });
      expect(restackChildrenDialog.props!.afterRewrite).toBe(true);
      expect(cmd.rebaseBranch).toHaveBeenCalledTimes(1);
      expect(cmd.rebaseBranch.mock.calls[0][3]).toBe(true);
      // Only this branch's rebase and push were asked for.
      expect(cmd.planRestackChildren).not.toHaveBeenCalled();
      expect(cmd.restackChildren).not.toHaveBeenCalled();
    });

    it('offers nothing for a branch nothing is stacked on', async () => {
      cmd.rebaseBranch.mockResolvedValue(rebaseThenPush);
      mountCard(localBranch('/work/tree'));

      headerInfo.props!.onRebaseAndForcePush!();

      await vi.waitFor(() => expect(cmd.rebaseBranch).toHaveBeenCalledTimes(1));
      await Promise.resolve();
      flushSync();
      expect(restackChildrenDialog.props).toBeNull();
    });

    it('offers nothing after a plain rebase, which pushes nothing', async () => {
      mountCard(localBranch('/work/tree'), { stackedBranchCount: 2 });

      actionsBar.props!.onRebaseBranch!();

      await vi.waitFor(() => expect(cmd.rebaseBranch).toHaveBeenCalledTimes(1));
      await Promise.resolve();
      flushSync();
      expect(restackChildrenDialog.props).toBeNull();
    });

    it('offers nothing when the rebase could not be started', async () => {
      cmd.rebaseBranch.mockRejectedValue(new Error('detached HEAD'));
      mountCard(localBranch('/work/tree'), { stackedBranchCount: 2 });

      headerInfo.props!.onRebaseAndForcePush!();

      await vi.waitFor(() => expect(toast.error).toHaveBeenCalled());
      flushSync();
      expect(restackChildrenDialog.props).toBeNull();
    });
  });
});
