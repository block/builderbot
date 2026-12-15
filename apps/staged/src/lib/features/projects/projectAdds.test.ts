import { beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  addProjectRepo: vi.fn(),
  addProjectBranch: vi.fn(),
  createProjectNote: vi.fn(),
  refreshProject: vi.fn(),
  toastError: vi.fn(),
}));

vi.mock('../../api/commands', () => ({
  addProjectRepo: mocks.addProjectRepo,
  addProjectBranch: mocks.addProjectBranch,
  createProjectNote: mocks.createProjectNote,
}));
vi.mock('../../stores/projectsData.svelte', () => ({
  projectsDataStore: { refreshProject: mocks.refreshProject },
}));
vi.mock('svelte-sonner', () => ({ toast: { error: mocks.toastError } }));

import { addBranchToProject, addRepoToProject } from './projectAdds';

beforeEach(() => {
  for (const mock of Object.values(mocks)) mock.mockReset().mockResolvedValue(undefined);
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

describe('addBranchToProject', () => {
  it('writes the branch on the repo row, not a second attachment of the repo', async () => {
    await addBranchToProject('p1', 'r1', {
      nameWithOwner: 'acme/widgets',
      subpath: 'packages/app',
      branchName: 'feature-b',
      defaultBranch: 'main',
    });

    expect(mocks.addProjectBranch).toHaveBeenCalledWith(
      'p1',
      'r1',
      'feature-b',
      undefined,
      'main',
      undefined
    );
    expect(mocks.addProjectRepo).not.toHaveBeenCalled();
    expect(mocks.createProjectNote).not.toHaveBeenCalled();
    expect(mocks.refreshProject).toHaveBeenCalledWith('p1');
  });

  it("saves a pull request's description as a project note, then refreshes", async () => {
    await addBranchToProject('p1', 'r1', {
      nameWithOwner: 'acme/widgets',
      branchName: 'fix-it',
      prNumber: 12,
      defaultBranch: 'release',
      headRepo: 'fork/widgets',
      prTitle: 'Fix it',
      prBody: 'Because.',
    });

    expect(mocks.addProjectBranch).toHaveBeenCalledWith(
      'p1',
      'r1',
      'fix-it',
      12,
      'release',
      'fork/widgets'
    );
    expect(mocks.createProjectNote).toHaveBeenCalledWith('p1', 'PR #12: Fix it', 'Because.');
    expect(mocks.refreshProject.mock.invocationCallOrder[0]).toBeGreaterThan(
      mocks.createProjectNote.mock.invocationCallOrder[0]
    );
  });

  it("reports the app's refusal in a toast and writes no note", async () => {
    mocks.addProjectBranch.mockRejectedValue(
      new Error("Branch 'feature-a' is already in this project")
    );

    await expect(
      addBranchToProject('p1', 'r1', {
        nameWithOwner: 'acme/widgets',
        branchName: 'feature-a',
        prNumber: 3,
        prTitle: 'A',
      })
    ).resolves.toBeUndefined();

    expect(mocks.toastError).toHaveBeenCalledWith('Unable to add branch', {
      description: "Branch 'feature-a' is already in this project",
      duration: Infinity,
    });
    expect(mocks.createProjectNote).not.toHaveBeenCalled();
    expect(mocks.refreshProject).not.toHaveBeenCalled();
  });
});

describe('addRepoToProject', () => {
  it('attaches the repository as before', async () => {
    await addRepoToProject('p1', {
      nameWithOwner: 'acme/gadgets',
      subpath: 'packages/app',
      branchName: 'feature',
      prNumber: 4,
      defaultBranch: 'main',
      prTitle: 'Feature',
    });

    expect(mocks.addProjectRepo).toHaveBeenCalledWith(
      'p1',
      'acme/gadgets',
      'feature',
      'packages/app',
      undefined,
      4,
      'main',
      undefined
    );
    expect(mocks.addProjectBranch).not.toHaveBeenCalled();
    expect(mocks.createProjectNote).toHaveBeenCalledWith('p1', 'PR #4: Feature', '');
    expect(mocks.refreshProject).toHaveBeenCalledWith('p1');
  });

  it('reports a failure under its own title', async () => {
    mocks.addProjectRepo.mockRejectedValue('nope');

    await addRepoToProject('p1', { nameWithOwner: 'acme/gadgets' });

    expect(mocks.toastError).toHaveBeenCalledWith('Unable to add repository', {
      description: 'nope',
      duration: Infinity,
    });
  });
});
