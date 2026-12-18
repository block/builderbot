/**
 * Deleting one branch from a project: the request behind DeleteBranchDialog
 * and the delete itself.
 *
 * A project can hold several branches of one repository. The delete takes
 * the one branch and leaves the others. The backend removes the repository
 * from the project when the branch was its last, which the confirmation
 * says before the user agrees to it.
 *
 * Nothing goes with a branch that other branches are stacked on, either:
 * they keep their base, which then names a branch the project does not
 * have. The confirmation lists them. When the branch's pull request is
 * merged it offers to retarget them onto the branch's own base first, which
 * is the card's "Change Base" for each of them. The delete is never held
 * back.
 */

import * as commands from '../../api/commands';
import type { Branch, ProjectRepo } from '../../types';
import { projectsDataStore } from '../../stores/projectsData.svelte';
import { workspaceLifecycle } from '../projects/workspaceLifecycle.svelte';
import {
  deletedParentImpact,
  type ChildRetargetOutcome,
  type DeletedParentImpact,
} from './stackChildren';

/** A branch waiting on the user's answer in DeleteBranchDialog. */
export interface PendingBranchDelete {
  branch: Branch;
  /**
   * The repository that leaves the project with the branch, as the dialog
   * names it. Null when the project has another branch on it, or when the
   * branch has no repository of its own.
   */
  removesRepo: string | null;
  /** The branches stacked on it, and what the delete does to them. Null
   *  when no branch is. */
  stack: DeletedParentImpact | null;
}

function errorMessage(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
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
  private _retargeting = $state(false);
  private _retargetOutcomes = $state<Map<string, ChildRetargetOutcome>>(new Map());
  /** Counts the confirmations opened and closed, so a retarget that outlives
   *  its dialog writes nothing into the next one. */
  private _confirmation = 0;

  /** The branch the confirmation dialog is open for. */
  get pending(): PendingBranchDelete | null {
    return this._pending;
  }

  /** Branches whose delete is running; their cards show "Deleting…". */
  get deleting(): Set<string> {
    return this._deleting;
  }

  /** Whether the stacked branches of the pending branch are being retargeted. */
  get retargeting(): boolean {
    return this._retargeting;
  }

  /** How the retarget of each stacked branch ended, by branch id. A branch
   *  that has not been tried is not in it. */
  get retargetOutcomes(): ReadonlyMap<string, ChildRetargetOutcome> {
    return this._retargetOutcomes;
  }

  /** Ask the user to confirm deleting `branch`. */
  request(
    branch: Branch,
    projectBranches: readonly Branch[],
    repos: readonly Pick<ProjectRepo, 'id' | 'githubRepo' | 'subpath'>[]
  ): void {
    this.resetConfirmation();
    this._pending = {
      branch,
      removesRepo: repoRemovedWithBranch(branch, projectBranches, repos),
      stack: deletedParentImpact(branch, projectBranches),
    };
  }

  cancel(): void {
    this.resetConfirmation();
    this._pending = null;
  }

  private resetConfirmation(): void {
    this._confirmation += 1;
    this._retargeting = false;
    this._retargetOutcomes = new Map();
  }

  /**
   * Give the branches stacked on the pending branch that branch's own base,
   * one after another: the app retargets an open pull request on GitHub and
   * then writes the base. A branch the app refuses keeps its base and its
   * refusal is kept for the dialog; the others are still tried. Called
   * again, it tries only the ones that were refused. Never rejects.
   *
   * A retarget already sent when the dialog is closed still lands. The
   * branches after it are not tried.
   */
  async retargetChildren(): Promise<void> {
    const stack = this._pending?.stack;
    if (!stack?.retarget || this._retargeting) return;
    const confirmation = this._confirmation;
    const { base } = stack.retarget;
    this._retargeting = true;
    for (const child of stack.children) {
      if (this._retargetOutcomes.get(child.id)?.ok) continue;
      let outcome: ChildRetargetOutcome;
      try {
        await commands.changeBranchBase(child.id, base);
        outcome = { ok: true };
      } catch (e) {
        outcome = { ok: false, error: errorMessage(e) };
      }
      if (this._confirmation !== confirmation) return;
      this._retargetOutcomes = new Map(this._retargetOutcomes).set(child.id, outcome);
    }
    this._retargeting = false;
  }

  /** Delete the branch the dialog is open for. Never rejects. */
  async confirm(): Promise<void> {
    if (!this._pending || this._retargeting) return;
    const { branch } = this._pending;
    this.cancel();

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
