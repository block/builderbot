// What the project section tells each branch card when a repository has
// several branches in the project. The cards keep today's order, newest
// first; a later change replaces it with the stack order. A card whose
// repository has another branch here is told so, since the repo label no
// longer tells the cards apart, and each card of a local project can ask for
// another branch of its repository. Mounts the real section with the leaves
// stubbed as in ProjectSection.component.test.ts, and a branch card that
// records its props.
import { flushSync, mount, tick, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, Project, ProjectNote, ProjectRepo } from '../../types';

interface CardProps {
  branch: Branch;
  repoLabel?: ProjectRepo | null;
  hasSiblingBranches?: boolean;
  onAddBranch?: () => void;
}

const { cards, commandMocks } = vi.hoisted(() => ({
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

function branch(id: string, projectRepoId: string | null, createdAt: number): Branch {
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
  } as Branch;
}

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

/** The mounted cards as the section lists them, with what each was told. */
function listed() {
  return cards.map((card) => ({
    branch: card.branch.id,
    repo: card.repoLabel?.githubRepo ?? null,
    hasSiblingBranches: card.hasSiblingBranches,
    canAddBranch: typeof card.onAddBranch === 'function',
  }));
}

beforeEach(() => {
  cards.length = 0;
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
});

describe('ProjectSection branch cards', () => {
  it('tells no card it has a sibling while every repository has one branch', async () => {
    await mountSection({
      branches: [branch('old-widgets', 'widgets', 1), branch('new-gadgets', 'gadgets', 2)],
    });

    expect(listed()).toEqual([
      {
        branch: 'new-gadgets',
        repo: 'acme/gadgets',
        hasSiblingBranches: false,
        canAddBranch: false,
      },
      {
        branch: 'old-widgets',
        repo: 'acme/widgets',
        hasSiblingBranches: false,
        canAddBranch: false,
      },
    ]);
  });

  it('tells the cards of a repository with several branches, newest first as before', async () => {
    await mountSection({
      branches: [
        branch('widgets-a', 'widgets', 1),
        branch('gadgets-a', 'gadgets', 2),
        branch('widgets-b', 'widgets', 3),
        branch('no-repo', null, 4),
      ],
    });

    expect(listed().map(({ branch, hasSiblingBranches }) => [branch, hasSiblingBranches])).toEqual([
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
    expect(listed().every((card) => card.hasSiblingBranches)).toBe(true);

    props.branches = props.branches.filter((b) => b.id !== 'widgets-b');
    flushSync();

    const survivor = cards.find((card) => card.branch.id === 'widgets-a')!;
    expect(survivor.hasSiblingBranches).toBe(false);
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

      expect(listed().map((card) => card.canAddBranch)).toEqual([false, false]);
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
});
