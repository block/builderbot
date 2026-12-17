/**
 * Deleting one branch from a project: the request behind DeleteBranchDialog
 * and the delete itself.
 *
 * A project can hold several branches of one repository. The delete takes
 * the one branch and leaves the others. The backend removes the repository
 * from the project when the branch was its last, which the confirmation
 * says before the user agrees to it.
 */

import * as commands from '../../api/commands';
import type { Branch, ProjectRepo } from '../../types';
import { projectsDataStore } from '../../stores/projectsData.svelte';
import { workspaceLifecycle } from '../projects/workspaceLifecycle.svelte';

/** A branch waiting on the user's answer in DeleteBranchDialog. */
export interface PendingBranchDelete {
  branch: Branch;
  /**
   * The repository that leaves the project with the branch, as the dialog
   * names it. Null when the project has another branch on it, or when the
   * branch has no repository of its own.
   */
  removesRepo: string | null;
}

/**
 * The repository `branch` takes out of the project when it is deleted: its
 * own, when no other branch in `projectBranches` is on it.
 */
export function repoRemovedWithBranch(
  branch: Pick<Branch, 'id' | 'projectRepoId'>,
  projectBranches: readonly Pick<Branch, 'id' | 'projectRepoId'>[],
  repos: readonly Pick<ProjectRepo, 'id' | 'githubRepo' | 'subpath'>[]
): string | null {
  if (!branch.projectRepoId) return null;
  const hasSibling = projectBranches.some(
    (other) => other.id !== branch.id && other.projectRepoId === branch.projectRepoId
  );
  if (hasSibling) return null;
  const repo = repos.find((candidate) => candidate.id === branch.projectRepoId);
  if (!repo) return null;
  return repo.subpath ? `${repo.githubRepo}/${repo.subpath}` : repo.githubRepo;
}

/** One project view's branch deletes: the one being confirmed and those running. */
export class BranchDeletion {
  private _pending = $state<PendingBranchDelete | null>(null);
  private _deleting = $state<Set<string>>(new Set());

  /** The branch the confirmation dialog is open for. */
  get pending(): PendingBranchDelete | null {
    return this._pending;
  }

  /** Branches whose delete is running; their cards show "Deleting…". */
  get deleting(): Set<string> {
    return this._deleting;
  }

  /** Ask the user to confirm deleting `branch`. */
  request(
    branch: Branch,
    projectBranches: readonly Branch[],
    repos: readonly Pick<ProjectRepo, 'id' | 'githubRepo' | 'subpath'>[]
  ): void {
    this._pending = { branch, removesRepo: repoRemovedWithBranch(branch, projectBranches, repos) };
  }

  cancel(): void {
    this._pending = null;
  }

  /** Delete the branch the dialog is open for. Never rejects. */
  async confirm(): Promise<void> {
    if (!this._pending) return;
    const { branch } = this._pending;
    this._pending = null;

    // Show "Deleting…" state on the card immediately
    this._deleting = new Set([...this._deleting, branch.id]);

    try {
      await commands.deleteBranch(branch.id);
      // The branch list, and the repo list too: the last branch of a
      // repository takes the repository out of the project.
      await projectsDataStore.refreshProject(branch.projectId);
    } catch (e) {
      console.error('Failed to delete branch:', e);
    } finally {
      const next = new Set(this._deleting);
      next.delete(branch.id);
      this._deleting = next;
      workspaceLifecycle.clearBranchState(branch.id);
    }
  }
}
