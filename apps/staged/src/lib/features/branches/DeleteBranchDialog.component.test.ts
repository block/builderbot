import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, ProjectRepo } from '../../types';

// The card's delete, from the confirmation to the backend call, with the
// real alert dialog chrome. A project can hold several branches of one
// repository: the delete takes the one branch, and the dialog says when the
// repository goes with it. The branches stacked on the branch stay as well:
// the dialog lists them, and offers to retarget them first when the branch's
// pull request is merged.

const mocks = vi.hoisted(() => ({
  deleteBranch: vi.fn<(branchId: string) => Promise<void>>(),
  changeBranchBase: vi.fn<(branchId: string, baseBranch: string) => Promise<string>>(),
  removeProjectRepo: vi.fn<(projectId: string, projectRepoId: string) => Promise<void>>(),
  refreshProject: vi.fn<(projectId: string) => Promise<boolean>>(),
  clearBranchState: vi.fn<(branchId: string) => void>(),
}));

vi.mock('../../api/commands', () => ({
  deleteBranch: mocks.deleteBranch,
  changeBranchBase: mocks.changeBranchBase,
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
  mocks.changeBranchBase.mockReset().mockResolvedValue('origin/main');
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
    // Which repository goes is repoRemovedWithBranch's, tested below.
    await requestDelete([first]);

    expect(dialogText()).toContain('Delete branch "feature-a"?');
    expect(dialogText()).toContain(
      'It is the only branch of acme/widgets in this project, so the repository is removed from the project too.'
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

describe('DeleteBranchDialog, for a branch other branches are stacked on', () => {
  function stackedOn(
    id: string,
    parentBranchId: string | null,
    position: number,
    overrides: Partial<Branch> = {}
  ): Branch {
    return branch({
      id,
      branchName: id,
      baseBranch: parentBranchId ? `origin/${parentBranchId}` : 'origin/main',
      createdAt: position,
      worktreePath: `/wt/${id}`,
      stack: { parentBranchId, externalBase: null, depth: 0, position, cycle: false },
      ...overrides,
    });
  }

  // main ← feat-a ← feat-b ← feat-d
  //               ← feat-c
  const parent = stackedOn('feat-a', null, 0, { prNumber: 101, prState: 'OPEN' });
  const mergedParent = { ...parent, prState: 'MERGED' };
  const childB = stackedOn('feat-b', 'feat-a', 1, { prNumber: 102, prState: 'OPEN' });
  const grandchild = stackedOn('feat-d', 'feat-b', 2);
  const childC = stackedOn('feat-c', 'feat-a', 3);

  async function requestDeleteOf(target: Branch, others: Branch[]) {
    deletion.request(target, [target, ...others], [repo()]);
    flushSync();
    await settle();
  }

  function notice(): HTMLElement | null {
    return document.querySelector<HTMLElement>('[data-delete-stack-notice]');
  }

  function noticeText(): string {
    return (notice()?.textContent ?? '').replace(/\s+/g, ' ').trim();
  }

  function childRows(): string[] {
    return [...document.querySelectorAll<HTMLElement>('[data-stacked-child]')].map((row) =>
      (row.textContent ?? '').replace(/\s+/g, ' ').trim()
    );
  }

  function retargetButton(): HTMLButtonElement | null {
    return notice()?.querySelector<HTMLButtonElement>('button') ?? null;
  }

  it('has no stack notice for a branch nothing is stacked on', async () => {
    await requestDeleteOf(childC, [parent, childB]);

    expect(dialogText()).toContain('Delete branch "feat-c"?');
    expect(notice()).toBeNull();
  });

  it('lists the branches stacked on it and says what they stay based on', async () => {
    await requestDeleteOf(parent, [grandchild, childC, childB]);

    expect(noticeText()).toContain('2 branches are stacked on this branch:');
    // Its children, oldest first. The branch stacked on a child is not one.
    expect(childRows()).toEqual(['feat-b PR #102', 'feat-c']);
    expect(noticeText()).toContain(
      'They stay based on feat-a, which will no longer be in this project.'
    );
    // Its pull request is open: there is nothing to retarget them to.
    expect(retargetButton()).toBeNull();
    expect(buttonNamed('Delete').disabled).toBe(false);
  });

  it('deletes the branch with its children left as they are', async () => {
    await requestDeleteOf(parent, [childB]);

    buttonNamed('Delete').click();
    flushSync();
    await settle();

    expect(mocks.deleteBranch).toHaveBeenCalledExactlyOnceWith('feat-a');
    expect(mocks.changeBranchBase).not.toHaveBeenCalled();
  });

  it('offers to retarget them when its pull request is merged', async () => {
    await requestDeleteOf(mergedParent, [childB, childC]);

    expect(noticeText()).toContain(
      "This branch's pull request (#101) is merged, so they can be retargeted to main first."
    );
    expect(retargetButton()?.textContent?.trim()).toBe('Retarget to main');
    // The delete is never held back by the offer.
    expect(buttonNamed('Delete').disabled).toBe(false);
    expect(mocks.changeBranchBase).not.toHaveBeenCalled();
  });

  it('retargets each child to its base and keeps the dialog open', async () => {
    const finish: (() => void)[] = [];
    mocks.changeBranchBase.mockImplementation(
      () => new Promise<string>((resolve) => finish.push(() => resolve('origin/main')))
    );
    await requestDeleteOf(mergedParent, [childB, childC]);

    retargetButton()!.click();
    flushSync();
    await settle();

    // One at a time. Nothing is deleted or dismissed while it runs.
    expect(mocks.changeBranchBase.mock.calls).toEqual([['feat-b', 'main']]);
    expect(retargetButton()?.disabled).toBe(true);
    expect(retargetButton()?.textContent?.trim()).toBe('Retargeting...');
    expect(buttonNamed('Delete').disabled).toBe(true);
    expect(buttonNamed('Cancel').disabled).toBe(true);
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    flushSync();
    await settle();
    expect(dialog()).not.toBeNull();

    finish[0]();
    await settle();
    expect(mocks.changeBranchBase.mock.calls).toEqual([
      ['feat-b', 'main'],
      ['feat-c', 'main'],
    ]);
    finish[1]();
    await settle();

    expect(childRows()).toEqual(['feat-b PR #102 now based on main', 'feat-c now based on main']);
    expect(noticeText()).toContain('They are now based on main.');
    expect(noticeText()).toContain('A card that then shows "contains merged #101"');
    expect(retargetButton()).toBeNull();
    expect(mocks.deleteBranch).not.toHaveBeenCalled();

    // The delete is still the user's to make.
    buttonNamed('Delete').click();
    flushSync();
    await settle();
    expect(mocks.deleteBranch).toHaveBeenCalledExactlyOnceWith('feat-a');
  });

  it('shows a refusal beside its branch, goes on to the next, and retries only it', async () => {
    mocks.changeBranchBase.mockImplementation(async (branchId) => {
      if (branchId === 'feat-b') throw new Error('GitHub refused to retarget PR #102');
      return 'origin/main';
    });
    await requestDeleteOf(mergedParent, [childB, childC]);

    retargetButton()!.click();
    flushSync();
    await settle();

    expect(childRows()).toEqual([
      'feat-b PR #102 GitHub refused to retarget PR #102',
      'feat-c now based on main',
    ]);
    expect(noticeText()).toContain('1 of 2 could not be retargeted.');
    expect(retargetButton()?.textContent?.trim()).toBe('Retry');
    expect(buttonNamed('Delete').disabled).toBe(false);

    mocks.changeBranchBase.mockReset().mockResolvedValue('origin/main');
    retargetButton()!.click();
    flushSync();
    await settle();

    expect(mocks.changeBranchBase.mock.calls).toEqual([['feat-b', 'main']]);
    expect(childRows()).toEqual(['feat-b PR #102 now based on main', 'feat-c now based on main']);
    expect(retargetButton()).toBeNull();
  });

  it('forgets the results when the dialog is opened again', async () => {
    await requestDeleteOf(mergedParent, [childB]);
    retargetButton()!.click();
    flushSync();
    await settle();
    expect(childRows()).toEqual(['feat-b PR #102 now based on main']);

    buttonNamed('Cancel').click();
    flushSync();
    await settle();
    expect(dialog()).toBeNull();

    await requestDeleteOf(mergedParent, [childB]);
    expect(childRows()).toEqual(['feat-b PR #102']);
    expect(retargetButton()?.textContent?.trim()).toBe('Retarget to main');
  });

  it('stops retargeting when the view closes the dialog under it', async () => {
    let finishFirst!: () => void;
    mocks.changeBranchBase.mockImplementationOnce(
      () => new Promise<string>((resolve) => (finishFirst = () => resolve('origin/main')))
    );
    await requestDeleteOf(mergedParent, [childB, childC]);
    retargetButton()!.click();
    flushSync();
    await settle();

    // The project view going off screen cancels the confirmation.
    deletion.cancel();
    flushSync();
    finishFirst();
    await settle();

    expect(dialog()).toBeNull();
    expect(mocks.changeBranchBase).toHaveBeenCalledExactlyOnceWith('feat-b', 'main');
    expect(deletion.retargeting).toBe(false);
    expect(deletion.retargetOutcomes.size).toBe(0);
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
