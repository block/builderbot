import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, ProjectRepo } from '../../types';

// The card's delete, from the confirmation to the backend call, with the
// real alert dialog chrome. A project can hold several branches of one
// repository: the delete takes the one branch, and the dialog says when the
// repository goes with it.

const mocks = vi.hoisted(() => ({
  deleteBranch: vi.fn<(branchId: string) => Promise<void>>(),
  removeProjectRepo: vi.fn<(projectId: string, projectRepoId: string) => Promise<void>>(),
  refreshProject: vi.fn<(projectId: string) => Promise<boolean>>(),
  clearBranchState: vi.fn<(branchId: string) => void>(),
}));

vi.mock('../../api/commands', () => ({
  deleteBranch: mocks.deleteBranch,
  removeProjectRepo: mocks.removeProjectRepo,
}));
vi.mock('../../stores/projectsData.svelte', () => ({
  projectsDataStore: { refreshProject: mocks.refreshProject },
}));
vi.mock('../projects/workspaceLifecycle.svelte', () => ({
  workspaceLifecycle: { clearBranchState: mocks.clearBranchState },
}));

import DeleteBranchDialog from './DeleteBranchDialog.svelte';
import { BranchDeletion, repoRemovedWithBranch } from './branchDeletion.svelte';

function branch(overrides: Partial<Branch> = {}): Branch {
  return {
    id: 'b1',
    projectId: 'p1',
    projectRepoId: 'r1',
    branchName: 'feature-a',
    baseBranch: 'main',
    prNumber: null,
    headRepo: null,
    branchType: 'local',
    workspaceName: null,
    workstationId: null,
    workspaceStatus: null,
    setupComplete: true,
    worktreePath: '/wt/b1',
    createdAt: 0,
    updatedAt: 0,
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
    ...overrides,
  };
}

function repo(overrides: Partial<ProjectRepo> = {}): ProjectRepo {
  return {
    id: 'r1',
    projectId: 'p1',
    githubRepo: 'acme/widgets',
    subpath: null,
    isPrimary: true,
    reason: null,
    createdAt: 0,
    updatedAt: 0,
    ...overrides,
  };
}

const first = branch();
const sibling = branch({ id: 'b2', branchName: 'feature-b', worktreePath: '/wt/b2' });

let component: ReturnType<typeof mount> | null = null;
let target: HTMLElement;
let deletion: BranchDeletion;

/** bits-ui focuses the dialog on a 0 ms timer after it opens; let it, then render. */
async function settle() {
  await new Promise((resolve) => setTimeout(resolve, 30));
  await tick();
  flushSync();
}

/** Open the confirmation for `first` in a project with `branches`. */
async function requestDelete(branches: Branch[], repos: ProjectRepo[] = [repo()]) {
  deletion.request(first, branches, repos);
  flushSync();
  await settle();
}

function dialog(): HTMLElement | null {
  return document.querySelector<HTMLElement>('[role="alertdialog"]');
}

function dialogText(): string {
  return (dialog()?.textContent ?? '').replace(/\s+/g, ' ').trim();
}

function buttonNamed(name: string): HTMLButtonElement {
  const found = [...document.querySelectorAll('button')].find(
    (b) => b.textContent?.trim() === name
  );
  if (!found) throw new Error(`no "${name}" button`);
  return found;
}

beforeEach(() => {
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      disconnect() {}
      unobserve() {}
    }
  );
  mocks.deleteBranch.mockReset().mockResolvedValue(undefined);
  mocks.removeProjectRepo.mockReset().mockResolvedValue(undefined);
  mocks.refreshProject.mockReset().mockResolvedValue(true);
  mocks.clearBranchState.mockReset();

  deletion = new BranchDeletion();
  target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(DeleteBranchDialog, { target, props: { deletion } });
  flushSync();
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  target.remove();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('DeleteBranchDialog', () => {
  it('stays closed until a delete is asked for', () => {
    expect(dialog()).toBeNull();
  });

  it('names only the branch while another branch shares its repository', async () => {
    await requestDelete([first, sibling]);

    expect(dialogText()).toContain('Delete Branch');
    expect(dialogText()).toContain('Delete branch "feature-a"?');
    expect(dialogText()).not.toContain('repository');
  });

  it('says the repository leaves the project with its last branch', async () => {
    await requestDelete(
      [first, branch({ id: 'b3', projectRepoId: 'r2' })],
      [
        repo({ subpath: 'apps/web' }),
        repo({ id: 'r2', githubRepo: 'acme/gadgets', isPrimary: false }),
      ]
    );

    expect(dialogText()).toContain('Delete branch "feature-a"?');
    expect(dialogText()).toContain(
      'It is the only branch of acme/widgets/apps/web in this project, so the repository is removed from the project too.'
    );
  });

  it('deletes the one branch, not its repository, then refreshes the project', async () => {
    let finishDelete!: () => void;
    mocks.deleteBranch.mockReturnValue(new Promise<void>((resolve) => (finishDelete = resolve)));
    await requestDelete([first, sibling]);

    buttonNamed('Delete').click();
    flushSync();
    await settle();

    // The dialog closes and the card shows "Deleting…" while the delete runs.
    expect(dialog()).toBeNull();
    expect(deletion.pending).toBeNull();
    expect([...deletion.deleting]).toEqual(['b1']);
    expect(mocks.deleteBranch).toHaveBeenCalledExactlyOnceWith('b1');
    expect(mocks.removeProjectRepo).not.toHaveBeenCalled();
    expect(mocks.refreshProject).not.toHaveBeenCalled();

    finishDelete();
    await settle();

    // The refresh reads the branch list, and the repo list in case the
    // branch was its repository's last.
    expect(mocks.refreshProject).toHaveBeenCalledExactlyOnceWith('p1');
    expect([...deletion.deleting]).toEqual([]);
    expect(mocks.clearBranchState).toHaveBeenCalledExactlyOnceWith('b1');
  });

  it("deletes a repository's last branch through the branch delete as well", async () => {
    await requestDelete([first]);

    buttonNamed('Delete').click();
    flushSync();
    await settle();

    expect(mocks.deleteBranch).toHaveBeenCalledExactlyOnceWith('b1');
    expect(mocks.removeProjectRepo).not.toHaveBeenCalled();
    expect(mocks.refreshProject).toHaveBeenCalledExactlyOnceWith('p1');
  });

  it('deletes nothing on Cancel', async () => {
    await requestDelete([first, sibling]);

    buttonNamed('Cancel').click();
    flushSync();
    await settle();

    expect(dialog()).toBeNull();
    expect(deletion.pending).toBeNull();
    expect([...deletion.deleting]).toEqual([]);
    expect(mocks.deleteBranch).not.toHaveBeenCalled();
  });

  it('takes the card out of "Deleting…" when the delete fails', async () => {
    const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
    mocks.deleteBranch.mockRejectedValue(new Error('worktree is locked'));
    await requestDelete([first, sibling]);

    buttonNamed('Delete').click();
    flushSync();
    await settle();

    expect([...deletion.deleting]).toEqual([]);
    expect(mocks.refreshProject).not.toHaveBeenCalled();
    expect(mocks.clearBranchState).toHaveBeenCalledExactlyOnceWith('b1');
    expect(logged).toHaveBeenCalled();
  });
});

describe('repoRemovedWithBranch', () => {
  it('is null while the repository has another branch in the project', () => {
    expect(repoRemovedWithBranch(first, [first, sibling], [repo()])).toBeNull();
  });

  it("names the repository of the repository's last branch", () => {
    expect(repoRemovedWithBranch(first, [first], [repo()])).toBe('acme/widgets');
    expect(repoRemovedWithBranch(first, [first], [repo({ subpath: 'apps/web' })])).toBe(
      'acme/widgets/apps/web'
    );
  });

  it('does not count branches of other repositories as siblings', () => {
    const elsewhere = branch({ id: 'b3', projectRepoId: 'r2' });
    expect(repoRemovedWithBranch(first, [first, elsewhere], [repo()])).toBe('acme/widgets');
  });

  it('is null for a branch with no repository of its own', () => {
    const unlinked = branch({ projectRepoId: null });
    expect(repoRemovedWithBranch(unlinked, [unlinked], [repo()])).toBeNull();
  });
});
