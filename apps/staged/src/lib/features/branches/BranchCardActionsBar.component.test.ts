// The branch card's "more" menu, for the entries that act on the branch's
// place in the project. A project can hold several branches of one
// repository: "Add Branch…" asks for another one of this card's repository,
// and "Delete Branch" takes this branch only. The menu is flattened (root,
// trigger and content pass their children through, an item is a plain
// button) so the entries can be read and picked under jsdom; the action
// runner and the dialogs the other entries open are stubbed.
import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Branch } from '../../types';

vi.mock('$lib/components/ui/dropdown-menu', async () => {
  const { default: Passthrough } = await import('../sessions/testStubs/PassthroughStub.svelte');
  const { default: MenuItem } = await import('../sessions/testStubs/MenuItemStub.svelte');
  const { default: Empty } = await import('../sessions/testStubs/EmptyStub.svelte');
  return {
    Root: Passthrough,
    Trigger: Empty,
    Content: Passthrough,
    Item: MenuItem,
    Separator: Empty,
    Sub: Empty,
    SubTrigger: Empty,
    SubContent: Empty,
  };
});
vi.mock('../actions/actionRunner.svelte', () => ({
  ActionRunner: class {
    pinnedActions = [];
    outputModal = null;
    subscribe = () => () => {};
    loadActions = () => {};
    loadRunningActions = () => {};
    closeOutputModal = () => {};
    runAgain = () => {};
  },
}));
vi.mock('../actions/actions', () => ({
  runBranchAction: vi.fn(),
  listenToRepoActionsDetection: () => () => {},
}));
vi.mock(
  '../actions/ActionOutputModal.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('../actions/ActionsSubmenu.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock(
  '../actions/RunningActionPills.svelte',
  () => import('../sessions/testStubs/EmptyStub.svelte')
);
vi.mock('./RenameBranchDialog.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('./MoveBranchDialog.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));
vi.mock('../../api/commands', () => ({ listProjectActions: vi.fn(async () => []) }));
vi.mock('./branch', () => ({
  getAvailableOpeners: async () => [],
  openInApp: vi.fn(),
  copyPathToClipboard: vi.fn(),
}));
vi.mock('../../stores/bloxEnv.svelte', () => ({ bloxEnv: { value: 'production' } }));
vi.mock('../settings/preferences.svelte', () => ({ getPreferredAgent: () => undefined }));
vi.mock('../agents/agent.svelte', () => ({ agentState: { providers: [] } }));
vi.mock('../layout/navigation.svelte', () => ({ onViewHidden: () => {} }));

import BranchCardActionsBar from './BranchCardActionsBar.svelte';

const branch = {
  id: 'b1',
  projectId: 'p1',
  projectRepoId: 'r1',
  branchName: 'feature-a',
  baseBranch: 'origin/main',
  branchType: 'local',
  worktreePath: '/wt/b1',
} as Branch;

let component: ReturnType<typeof mount> | null = null;

function mountBar(extra: Partial<ComponentProps<typeof BranchCardActionsBar>> = {}) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(BranchCardActionsBar, {
    target,
    props: {
      branch,
      isLocal: true,
      isRemote: false,
      isSettingUp: false,
      remoteWorkspaceStatus: null,
      ...extra,
    },
  });
  flushSync();
}

function items(): HTMLButtonElement[] {
  return [...document.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
}

function item(label: string): HTMLButtonElement | undefined {
  return items().find((entry) => entry.textContent?.trim() === label);
}

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
});

describe('BranchCardActionsBar menu', () => {
  it('asks for another branch of the repository from "Add Branch…"', () => {
    const onAddBranch = vi.fn();
    const onDelete = vi.fn();
    mountBar({ onAddBranch, onDelete });

    item('Add Branch…')!.click();

    expect(onAddBranch).toHaveBeenCalledTimes(1);
    expect(onDelete).not.toHaveBeenCalled();
  });

  it('leaves "Add Branch…" out where the project cannot take another branch', () => {
    mountBar({ onDelete: vi.fn() });

    expect(item('Add Branch…')).toBeUndefined();
    // The rest of the branch's entries are as they were.
    expect(items().map((entry) => entry.textContent?.trim())).toEqual([
      'Copy Worktree Path',
      'Rename Branch',
      'Move to Project…',
      'Rebase Branch',
      'Delete Branch',
    ]);
  });

  it('opens "Change Base…" for the branch, after "Move to Project…"', () => {
    const onChangeBase = vi.fn();
    const onDelete = vi.fn();
    mountBar({ onChangeBase, onDelete });

    expect(items().map((entry) => entry.textContent?.trim())).toEqual([
      'Copy Worktree Path',
      'Rename Branch',
      'Move to Project…',
      'Change Base…',
      'Rebase Branch',
      'Delete Branch',
    ]);
    item('Change Base…')!.click();

    expect(onChangeBase).toHaveBeenCalledTimes(1);
    expect(onDelete).not.toHaveBeenCalled();
  });

  it('offers "Change Base…" for a remote branch too, and not during setup', () => {
    mountBar({ onChangeBase: vi.fn(), isLocal: false, isRemote: true });
    expect(item('Change Base…')).toBeDefined();
    unmount(component!);
    component = null;
    document.body.innerHTML = '';

    mountBar({ onChangeBase: vi.fn(), isSettingUp: true });
    expect(item('Change Base…')).toBeUndefined();
  });

  it('deletes the branch, not the repository, from "Delete Branch"', () => {
    const onDelete = vi.fn();
    mountBar({ onDelete, onAddBranch: vi.fn() });

    expect(item('Delete Repo')).toBeUndefined();
    item('Delete Branch')!.click();

    expect(onDelete).toHaveBeenCalledTimes(1);
  });

  // A branch that carries commits of its parent is restacked by its
  // rebase, and cannot be squashed until it has been.
  describe('for a branch that carries commits of its parent', () => {
    const restack = {
      title: 'Restack onto main: what stays behind.',
      squashBlockedReason: 'Restack first. Why.',
    };

    it('calls the rebase a restack and says what stays behind', () => {
      const onRebaseBranch = vi.fn();
      mountBar({ onDelete: vi.fn(), onRebaseBranch, restack });

      expect(item('Rebase Branch')).toBeUndefined();
      const entry = item('Restack Branch')!;
      expect(entry.title).toBe(restack.title);
      expect(entry.disabled).toBe(false);
      entry.click();

      expect(onRebaseBranch).toHaveBeenCalledTimes(1);
    });

    it('holds the squash until the restack, with the reason', () => {
      const onSquashCommits = vi.fn();
      mountBar({ onDelete: vi.fn(), onSquashCommits, restack, commitCount: 3 });

      const entry = item('Squash Commits')!;
      expect(entry.disabled).toBe(true);
      expect(entry.title).toBe(restack.squashBlockedReason);
      entry.click();

      expect(onSquashCommits).not.toHaveBeenCalled();
    });

    // A merged pull request's commits that git could not place: the rebase
    // is a plain one, and the squash waits for it.
    it('holds the squash for a rebase when git shows nothing about a merged head', () => {
      const onSquashCommits = vi.fn();
      const onRebaseBranch = vi.fn();
      mountBar({
        onDelete: vi.fn(),
        onSquashCommits,
        onRebaseBranch,
        squashBlockedReason: 'Rebase first. Why.',
        commitCount: 3,
      });

      const squash = item('Squash Commits')!;
      expect(squash.disabled).toBe(true);
      expect(squash.title).toBe('Rebase first. Why.');
      squash.click();
      expect(onSquashCommits).not.toHaveBeenCalled();

      expect(item('Restack Branch')).toBeUndefined();
      const rebase = item('Rebase Branch')!;
      expect(rebase.disabled).toBe(false);
      expect(rebase.title).toMatch(/^Rebase onto the base branch\. Merge commits/);
      rebase.click();
      expect(onRebaseBranch).toHaveBeenCalledTimes(1);
    });

    it("says the restack's reason when the branch has both", () => {
      mountBar({
        onDelete: vi.fn(),
        restack,
        squashBlockedReason: 'Rebase first. Why.',
        commitCount: 3,
      });

      expect(item('Squash Commits')!.title).toBe(restack.squashBlockedReason);
    });

    it('leaves both as they were for any other branch', () => {
      const onSquashCommits = vi.fn();
      mountBar({ onDelete: vi.fn(), onSquashCommits, commitCount: 3 });

      expect(item('Restack Branch')).toBeUndefined();
      expect(item('Rebase Branch')!.title).toMatch(/^Rebase onto the base branch\. Merge commits/);
      const squash = item('Squash Commits')!;
      expect(squash.disabled).toBe(false);
      expect(squash.title).toBe('');
      squash.click();

      expect(onSquashCommits).toHaveBeenCalledTimes(1);
    });
  });

  // "New Branch on Top…" starts a branch stacked on this card's branch.
  describe('"New Branch on Top…"', () => {
    it('asks for a branch on top of this one, after "Add Branch…"', () => {
      const onAddBranch = vi.fn();
      const onNewBranchOnTop = vi.fn();
      mountBar({ onAddBranch, onNewBranchOnTop, onDelete: vi.fn() });

      const labels = items().map((entry) => entry.textContent?.trim());
      expect(labels.indexOf('New Branch on Top…')).toBe(labels.indexOf('Add Branch…') + 1);
      const entry = item('New Branch on Top…')!;
      expect(entry.disabled).toBe(false);
      expect(entry.title).toBe(
        'Add a branch stacked on this one: it starts from this branch on origin, in its own worktree.'
      );
      entry.click();

      expect(onNewBranchOnTop).toHaveBeenCalledTimes(1);
      expect(onAddBranch).not.toHaveBeenCalled();
    });

    it('is left out where the project cannot take another branch', () => {
      mountBar({ onDelete: vi.fn() });

      expect(item('New Branch on Top…')).toBeUndefined();
    });

    it('is held, with the reason, on a branch nothing can be stacked on', () => {
      const onNewBranchOnTop = vi.fn();
      const reason =
        'Pull request #7 is merged. Add the new branch on the branch it was merged into.';
      mountBar({ onNewBranchOnTop, newBranchOnTopBlocker: reason, onDelete: vi.fn() });

      const entry = item('New Branch on Top…')!;
      expect(entry.disabled).toBe(true);
      expect(entry.title).toBe(reason);
      entry.click();

      expect(onNewBranchOnTop).not.toHaveBeenCalled();
    });

    it('is not in the menu of a branch still being set up', () => {
      mountBar({ isSettingUp: true, onNewBranchOnTop: vi.fn(), onDelete: vi.fn() });

      expect(item('New Branch on Top…')).toBeUndefined();
    });
  });

  // "Restack Children…" opens the offer to restack and force-push the
  // branches stacked on this card's branch. It queues nothing itself.
  describe('"Restack Children…"', () => {
    it('opens the offer for a branch that has branches stacked on it, after its own rebase', () => {
      const onRestackChildren = vi.fn();
      const onRebaseBranch = vi.fn();
      mountBar({ onRestackChildren, onRebaseBranch, onDelete: vi.fn() });

      const labels = items().map((entry) => entry.textContent?.trim());
      expect(labels.indexOf('Restack Children…')).toBe(labels.indexOf('Rebase Branch') + 1);
      const entry = item('Restack Children…')!;
      expect(entry.disabled).toBe(false);
      expect(entry.title).toBe(
        'Restack and force-push the branches stacked on this one, each once the branch under it has been pushed. Nothing is queued until you confirm.'
      );
      entry.click();

      expect(onRestackChildren).toHaveBeenCalledTimes(1);
      expect(onRebaseBranch).not.toHaveBeenCalled();
    });

    it('is left out for a branch nothing is stacked on', () => {
      mountBar({ onDelete: vi.fn() });

      expect(item('Restack Children…')).toBeUndefined();
    });

    it('is offered for a remote branch too, and not during setup', () => {
      mountBar({ onRestackChildren: vi.fn(), isLocal: false, isRemote: true });
      expect(item('Restack Children…')).toBeDefined();
      unmount(component!);
      component = null;
      document.body.innerHTML = '';

      mountBar({ onRestackChildren: vi.fn(), isSettingUp: true });
      expect(item('Restack Children…')).toBeUndefined();
    });
  });

  it('keeps "Add Branch…" out of the menu of a branch still being set up', () => {
    mountBar({ isSettingUp: true, onAddBranch: vi.fn(), onDelete: vi.fn() });

    expect(items().map((entry) => entry.textContent?.trim())).toEqual(['Delete Branch']);
  });
});
