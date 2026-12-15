// The project section's list of branch cards: its order, and what each card
// is told.
//
// The list has one order, the stack order the backend resolves: a stack is
// one block with a parent above its children, and blocks run newest first,
// so a project with no stacks is listed newest first as before. A branch
// stacked on another is indented under it behind a connector, and its card
// is told its parent. A card whose repository has another branch here is
// told so, since the repo label no longer tells the cards apart, and each
// card of a local project can ask for another branch of its repository.
//
// Mounts the real section with the leaves stubbed as in
// ProjectSection.component.test.ts, and a branch card that records its
// props. The order is read off the rows the section renders.
import { flushSync, mount, tick, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, BranchStack, Project, ProjectNote, ProjectRepo } from '../../types';

interface CardProps {
  branch: Branch;
  hasSiblingBranches?: boolean;
  stackParent?: Branch | null;
  onShowStackParent?: () => void;
  stackedBranchCount?: number;
  onAddBranch?: () => void;
  onNewBranchOnTop?: (base: string) => void;
}

const { cards, commandMocks, viewportMock } = vi.hoisted(() => ({
  /** The layout the section reads; the mobile one indents one step. */
  viewportMock: { isMobile: false },
  /** The props of every branch card mounted, in mount order. */
  cards: [] as CardProps[],
  commandMocks: {
    listProjectNotes: vi.fn(async (_projectId: string): Promise<ProjectNote[]> => []),
    getProjectNoteBySession: vi.fn(async (_sessionId: string): Promise<ProjectNote | null> => null),
    listChildSessionsByParent: vi.fn(async () => ({})),
    listChildNotes: vi.fn(async (_projectNoteId: string) => []),
    getSessionWakeups: vi.fn(async () => ({})),
  },
}));

vi.mock('../branches/BranchCard.svelte', () => ({
  default: (_anchor: unknown, props: CardProps) => {
    cards.push(props);
  },
}));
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
vi.mock('../../shared/viewport.svelte', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../shared/viewport.svelte')>()),
  viewport: viewportMock,
}));
vi.mock('../branches/dragDrop', () => ({
  subscribeDragDrop: () => () => {},
  subscribeSpringLoad: () => () => {},
}));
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
vi.mock('../../transport', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../transport')>()),
  listenToEvent: () => () => {},
}));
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
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';

const project = {
  id: 'project-1',
  name: 'Project',
  githubRepo: 'acme/widgets',
  location: 'local',
  subpath: null,
  createdAt: 1,
  updatedAt: 1,
} as Project;

function repo(id: string, githubRepo: string): ProjectRepo {
  return {
    id,
    projectId: project.id,
    githubRepo,
    subpath: null,
    isPrimary: id === 'widgets',
    reason: null,
    createdAt: 1,
    updatedAt: 1,
  };
}

const reposById = new Map([
  ['widgets', repo('widgets', 'acme/widgets')],
  ['gadgets', repo('gadgets', 'acme/gadgets')],
]);

function branch(
  id: string,
  projectRepoId: string | null,
  createdAt: number,
  stack?: BranchStack
): Branch {
  return {
    id,
    projectId: project.id,
    projectRepoId,
    branchName: id,
    baseBranch: 'origin/main',
    branchType: 'local',
    worktreePath: `/wt/${id}`,
    createdAt,
    updatedAt: createdAt,
    ...(stack ? { stack } : {}),
  } as Branch;
}

/** A branch's stack link as the backend's list carries it. */
function link(position: number, parentBranchId: string | null = null, depth = 0): BranchStack {
  return { parentBranchId, externalBase: null, depth, position, cycle: false };
}

/** The rows of the list, top to bottom, with each row's connector columns. */
function rows() {
  return [...document.querySelectorAll<HTMLElement>('.branches-list > .branch-row')].map((row) => ({
    id: row.dataset.branchRow,
    rails: [...row.querySelectorAll<HTMLElement>('.stack-connector .rail')].map(
      (rail) => rail.dataset.rail
    ),
  }));
}

const order = () => rows().map((row) => row.id);

let component: ReturnType<typeof mount> | null = null;

async function mountSection(extra: Partial<ComponentProps<typeof ProjectSection>>) {
  const props = reactiveProps({ project, branches: [] as Branch[], reposById, ...extra });
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(ProjectSection, { target, props });
  for (let i = 0; i < 8; i++) await tick();
  flushSync();
  return props;
}

beforeEach(() => {
  cards.length = 0;
  viewportMock.isMobile = false;
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
});

describe('ProjectSection branch cards', () => {
  it('tells the cards of a repository with several branches, newest first as before', async () => {
    await mountSection({
      branches: [
        branch('widgets-a', 'widgets', 1),
        branch('gadgets-a', 'gadgets', 2),
        branch('widgets-b', 'widgets', 3),
        branch('no-repo', null, 4),
      ],
    });

    expect(cards.map((card) => [card.branch.id, card.hasSiblingBranches])).toEqual([
      ['no-repo', false],
      ['widgets-b', true],
      ['gadgets-a', false],
      ['widgets-a', true],
    ]);
  });

  it('stops telling a card once its sibling is deleted', async () => {
    const props = await mountSection({
      branches: [branch('widgets-a', 'widgets', 1), branch('widgets-b', 'widgets', 2)],
    });
    expect(cards.every((card) => card.hasSiblingBranches)).toBe(true);

    props.branches = props.branches.filter((b) => b.id !== 'widgets-b');
    flushSync();

    const survivor = cards.find((card) => card.branch.id === 'widgets-a')!;
    expect(survivor.hasSiblingBranches).toBe(false);
  });

  describe('in stack order', () => {
    /**
     * As the backend lists a project, oldest first. `api` (created 2) has
     * `ui` (4) and `docs` (6) stacked on it and `tests` (5) on `ui`;
     * `solo-old` (1) and `solo-new` (3) are in no stack. The stack's newest
     * member is newer than `solo-new`, so its block comes first.
     */
    const stacked = () => [
      branch('solo-old', 'gadgets', 1, link(5)),
      branch('api', 'widgets', 2, link(0)),
      branch('solo-new', 'gadgets', 3, link(4)),
      branch('ui', 'widgets', 4, link(1, 'api', 1)),
      branch('tests', 'widgets', 5, link(2, 'ui', 2)),
      branch('docs', 'widgets', 6, link(3, 'api', 1)),
    ];

    it('renders a child below its parent, though the child is newer', async () => {
      await mountSection({ branches: stacked() });

      const listed = order();
      expect(listed.indexOf('api')).toBeLessThan(listed.indexOf('ui'));
      expect(listed.indexOf('ui')).toBeLessThan(listed.indexOf('tests'));
      expect(listed.indexOf('api')).toBeLessThan(listed.indexOf('docs'));
    });

    it('keeps a stack in one block, and the blocks newest first', async () => {
      await mountSection({ branches: stacked() });

      expect(order()).toEqual(['api', 'ui', 'tests', 'docs', 'solo-new', 'solo-old']);
      // The cards are mounted in that order too.
      expect(cards.map((card) => card.branch.id)).toEqual(order());
    });

    it("keeps today's order, newest first, for a project with no stacks", async () => {
      // Without stacks the backend's positions are the branches newest first.
      await mountSection({
        branches: [
          branch('first', 'widgets', 1, link(2)),
          branch('second', 'gadgets', 2, link(1)),
          branch('third', 'widgets', 3, link(0)),
        ],
      });

      expect(rows()).toEqual([
        { id: 'third', rails: [] },
        { id: 'second', rails: [] },
        { id: 'first', rails: [] },
      ]);
      expect(cards.every((card) => card.stackParent === null)).toBe(true);
      expect(cards.every((card) => card.onShowStackParent === undefined)).toBe(true);
    });

    it('lists a row with no stack link first', async () => {
      // A branch put into the list before the list is read again.
      await mountSection({ branches: [...stacked(), branch('just-added', 'widgets', 0)] });

      expect(order()).toEqual(['just-added', 'api', 'ui', 'tests', 'docs', 'solo-new', 'solo-old']);
    });

    it('indents a stacked branch under its parent, behind a connector', async () => {
      await mountSection({ branches: stacked() });

      expect(rows()).toEqual([
        { id: 'api', rails: [] },
        { id: 'ui', rails: ['tee'] },
        { id: 'tests', rails: ['through', 'elbow'] },
        { id: 'docs', rails: ['elbow'] },
        { id: 'solo-new', rails: [] },
        { id: 'solo-old', rails: [] },
      ]);
    });

    it('indents one step in the mobile layout', async () => {
      viewportMock.isMobile = true;
      await mountSection({ branches: stacked() });

      expect(rows().map((row) => row.rails)).toEqual([[], ['tee'], ['tee'], ['elbow'], [], []]);
    });

    it('tells a stacked card which branch it is stacked on', async () => {
      const branches = stacked();
      await mountSection({ branches });

      const parentOf = (id: string) =>
        cards.find((card) => card.branch.id === id)!.stackParent?.id ?? null;
      expect(parentOf('api')).toBeNull();
      expect(parentOf('ui')).toBe('api');
      expect(parentOf('tests')).toBe('ui');
      expect(parentOf('docs')).toBe('api');
      expect(parentOf('solo-new')).toBeNull();
    });

    // A card with branches stacked on it offers "Restack Children…".
    it('tells each card how many branches are stacked on it, at any depth', async () => {
      const props = await mountSection({ branches: stacked() });

      const stackedOn = (id: string) =>
        cards.find((card) => card.branch.id === id)!.stackedBranchCount;
      // `ui` and `docs` are on `api`, and `tests` is on `ui`.
      expect(stackedOn('api')).toBe(3);
      expect(stackedOn('ui')).toBe(1);
      expect(stackedOn('tests')).toBe(0);
      expect(stackedOn('docs')).toBe(0);
      expect(stackedOn('solo-new')).toBe(0);

      // A project being transferred takes no new work, so nothing is offered.
      props.transferring = true;
      flushSync();
      expect(stackedOn('api')).toBe(0);
      expect(stackedOn('ui')).toBe(0);
    });

    it('moves the rows when the list is read again with a new order', async () => {
      const props = await mountSection({
        branches: [branch('api', 'widgets', 1, link(1)), branch('other', 'gadgets', 2, link(0))],
      });
      expect(rows()).toEqual([
        { id: 'other', rails: [] },
        { id: 'api', rails: [] },
      ]);
      const apiCard = cards.find((card) => card.branch.id === 'api')!;

      // A branch is added on top of `api`: the stack is the newest block now.
      props.branches = [
        branch('api', 'widgets', 1, link(0)),
        branch('other', 'gadgets', 2, link(2)),
        branch('ui', 'widgets', 3, link(1, 'api', 1)),
      ];
      flushSync();

      expect(rows()).toEqual([
        { id: 'api', rails: [] },
        { id: 'ui', rails: ['elbow'] },
        { id: 'other', rails: [] },
      ]);
      // The cards already listed were moved, not mounted again.
      expect(cards.filter((card) => card.branch.id === 'api')).toEqual([apiCard]);
      expect(cards).toHaveLength(3);
    });

    it('takes the connector away when the parent leaves the list', async () => {
      const props = await mountSection({ branches: stacked() });

      // `api` is deleted; its children's links name it until the next read.
      props.branches = props.branches.filter((b) => b.id !== 'api');
      flushSync();

      expect(rows()).toEqual([
        { id: 'ui', rails: [] },
        { id: 'tests', rails: ['elbow'] },
        { id: 'docs', rails: [] },
        { id: 'solo-new', rails: [] },
        { id: 'solo-old', rails: [] },
      ]);
      const ui = cards.find((card) => card.branch.id === 'ui')!;
      expect(ui.stackParent).toBeNull();
      expect(ui.onShowStackParent).toBeUndefined();
    });

    describe('showing the parent', () => {
      beforeEach(() => {
        vi.useFakeTimers();
      });

      afterEach(() => {
        vi.useRealTimers();
        delete (HTMLElement.prototype as { scrollIntoView?: unknown }).scrollIntoView;
      });

      const shown = () =>
        [...document.querySelectorAll<HTMLElement>('.branch-row.shown')].map(
          (row) => row.dataset.branchRow
        );

      it("brings the parent's card into view and marks it for a moment", async () => {
        const scrolled: (string | undefined)[] = [];
        HTMLElement.prototype.scrollIntoView = function (this: HTMLElement) {
          scrolled.push(this.dataset.branchRow);
        };
        await mountSection({ branches: stacked() });
        expect(shown()).toEqual([]);

        cards.find((card) => card.branch.id === 'tests')!.onShowStackParent!();
        flushSync();

        expect(scrolled).toEqual(['ui']);
        expect(shown()).toEqual(['ui']);

        vi.advanceTimersByTime(1400);
        flushSync();
        expect(shown()).toEqual([]);
      });

      it('marks only the parent asked for last', async () => {
        HTMLElement.prototype.scrollIntoView = () => {};
        await mountSection({ branches: stacked() });

        cards.find((card) => card.branch.id === 'tests')!.onShowStackParent!();
        vi.advanceTimersByTime(1000);
        cards.find((card) => card.branch.id === 'ui')!.onShowStackParent!();
        flushSync();
        expect(shown()).toEqual(['api']);

        // The first mark's timer does not take the second mark away early.
        vi.advanceTimersByTime(600);
        flushSync();
        expect(shown()).toEqual(['api']);

        vi.advanceTimersByTime(800);
        flushSync();
        expect(shown()).toEqual([]);
      });

      it('marks the parent where the browser cannot scroll to it', async () => {
        // jsdom has no scrollIntoView.
        await mountSection({ branches: stacked() });

        cards.find((card) => card.branch.id === 'docs')!.onShowStackParent!();
        flushSync();

        expect(shown()).toEqual(['api']);
      });
    });
  });

  describe('Add Branch on a card', () => {
    const branches = [branch('widgets-a', 'widgets', 1), branch('no-repo', null, 2)];

    it('asks for another branch of the repository that card is on', async () => {
      const onAddBranch = vi.fn();
      await mountSection({ branches, onAddBranch });

      const card = cards.find((c) => c.branch.id === 'widgets-a')!;
      card.onAddBranch!();

      expect(onAddBranch).toHaveBeenCalledExactlyOnceWith('widgets-a');
    });

    it('is not offered on a branch with no repository', async () => {
      await mountSection({ branches, onAddBranch: vi.fn() });

      expect(cards.find((c) => c.branch.id === 'no-repo')!.onAddBranch).toBeUndefined();
    });

    it('is not offered in a remote project, whose workspace has one checkout per repository', async () => {
      await mountSection({
        project: { ...project, location: 'remote' },
        branches,
        onAddBranch: vi.fn(),
      });

      expect(cards.map((card) => typeof card.onAddBranch === 'function')).toEqual([false, false]);
    });

    it('is withdrawn while the project is being transferred', async () => {
      const props = await mountSection({ branches, onAddBranch: vi.fn() });
      const card = cards.find((c) => c.branch.id === 'widgets-a')!;
      expect(card.onAddBranch).toBeTypeOf('function');

      props.transferring = true;
      flushSync();

      expect(card.onAddBranch).toBeUndefined();
    });
  });

  // "New Branch on Top…": the card says which base the new branch gets (its
  // branch's name on origin, once it knows the branch is pushed); the section
  // adds which branch asked.
  describe('New Branch on Top on a card', () => {
    const branches = [branch('widgets-a', 'widgets', 1), branch('no-repo', null, 2)];

    it('asks for a branch on top of that card, with the base the card gives', async () => {
      const onNewBranchOnTop = vi.fn();
      await mountSection({ branches, onAddBranch: vi.fn(), onNewBranchOnTop });

      cards.find((c) => c.branch.id === 'widgets-a')!.onNewBranchOnTop!('widgets-a-on-origin');

      expect(onNewBranchOnTop).toHaveBeenCalledExactlyOnceWith('widgets-a', 'widgets-a-on-origin');
    });

    it('is not offered on a branch with no repository', async () => {
      await mountSection({ branches, onNewBranchOnTop: vi.fn() });

      expect(cards.find((c) => c.branch.id === 'no-repo')!.onNewBranchOnTop).toBeUndefined();
    });

    it('is not offered in a remote project, which cannot take a second branch', async () => {
      await mountSection({
        project: { ...project, location: 'remote' },
        branches,
        onNewBranchOnTop: vi.fn(),
      });

      expect(cards.map((card) => card.onNewBranchOnTop)).toEqual([undefined, undefined]);
    });

    it('is withdrawn while the project is being transferred', async () => {
      const props = await mountSection({ branches, onNewBranchOnTop: vi.fn() });
      const card = cards.find((c) => c.branch.id === 'widgets-a')!;
      expect(card.onNewBranchOnTop).toBeTypeOf('function');

      props.transferring = true;
      flushSync();

      expect(card.onNewBranchOnTop).toBeUndefined();
    });
  });
});
