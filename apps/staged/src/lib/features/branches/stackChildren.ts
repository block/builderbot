/**
 * The branches stacked on a branch, and what deleting that branch does to
 * them.
 *
 * Which branch is stacked on which is `Branch.stack`, which the backend
 * resolves from the branches' bases on every read of a project's branch
 * list. A branch that leaves the project takes nothing with it: the
 * branches stacked on it keep their base, which then names a branch the
 * project does not have. DeleteBranchDialog says so before the delete, and
 * MoveBranchDialog before a move (`moveStackWarning`).
 */

import type { Branch } from '../../types';
import { branchesInStackOrder } from '../projects/stackOrder';
import { formatBaseBranch } from './branchCardHelpers';

type StackMember = Pick<Branch, 'id' | 'createdAt' | 'stack'>;

/**
 * The project branch `branch` is stacked on, when `projectBranches` has it.
 * The link is read off the list's own row for the branch, so a `branch`
 * that was read on its own, with no `stack`, still finds its parent.
 */
export function stackParentOf<B extends StackMember>(
  branch: Pick<Branch, 'id' | 'stack'>,
  projectBranches: readonly B[]
): B | null {
  const listed = projectBranches.find((other) => other.id === branch.id);
  const parentId = (listed ?? branch).stack?.parentBranchId ?? null;
  if (parentId === null || parentId === branch.id) return null;
  return projectBranches.find((other) => other.id === parentId) ?? null;
}

/**
 * The branches stacked directly on `branch`, in the order the project view
 * lists them: oldest first.
 */
export function stackChildren<B extends StackMember>(
  branch: Pick<Branch, 'id'>,
  projectBranches: readonly B[]
): B[] {
  return branchesInStackOrder(
    projectBranches.filter(
      (other) => other.id !== branch.id && other.stack?.parentBranchId === branch.id
    )
  );
}

/**
 * Every branch stacked on `branch`, directly or through another branch, in
 * the order the project view lists them: a branch after the one it is
 * stacked on. `branch` itself is never one of them, whatever the links say.
 */
export function stackDescendants<B extends StackMember>(
  branch: Pick<Branch, 'id'>,
  projectBranches: readonly B[]
): B[] {
  const byParent = new Map<string, B[]>();
  for (const other of projectBranches) {
    const parentId = other.stack?.parentBranchId;
    if (parentId == null) continue;
    byParent.set(parentId, [...(byParent.get(parentId) ?? []), other]);
  }
  const seen = new Set<string>([branch.id]);
  const found: B[] = [];
  const queue = [branch.id];
  for (let i = 0; i < queue.length; i++) {
    for (const child of byParent.get(queue[i]) ?? []) {
      if (seen.has(child.id)) continue;
      seen.add(child.id);
      found.push(child);
      queue.push(child.id);
    }
  }
  return branchesInStackOrder(found);
}

/** A branch stacked on the one being deleted, as the dialog lists it. */
export interface StackedChild {
  id: string;
  branchName: string;
  /** The pull request the branch links, whatever its state. */
  prNumber: number | null;
}

/**
 * The retarget DeleteBranchDialog offers for the branches stacked on a
 * branch whose pull request is merged: onto that branch's own base, which
 * is where its commits went.
 */
export interface ChildRetargetOffer {
  /** The base the stacked branches are given, as a bare branch name. */
  base: string;
  /** The merged pull request of the branch being deleted. */
  mergedPrNumber: number | null;
}

/** What deleting a branch does to the branches stacked on it. */
export interface DeletedParentImpact {
  /** The branches stacked directly on it, oldest first. Never empty. */
  children: StackedChild[];
  /**
   * The base those branches have and keep: the deleted branch's name on
   * origin, which is not its name in the project for a de-duplicated
   * checkout.
   */
  baseName: string;
  /** Set when the deleted branch's pull request is merged. */
  retarget: ChildRetargetOffer | null;
}

/**
 * What deleting `branch` does to the branches stacked on it, or null when
 * none is. Branches stacked on those are not listed: they stay stacked on a
 * branch the project still has.
 */
export function deletedParentImpact(
  branch: Pick<Branch, 'id' | 'branchName' | 'baseBranch' | 'prNumber' | 'prState'>,
  projectBranches: readonly Pick<
    Branch,
    'id' | 'branchName' | 'baseBranch' | 'prNumber' | 'createdAt' | 'stack'
  >[]
): DeletedParentImpact | null {
  const children = stackChildren(branch, projectBranches);
  if (children.length === 0) return null;
  const baseName = formatBaseBranch(children[0].baseBranch.trim()) || branch.branchName;
  const ownBase = formatBaseBranch(branch.baseBranch.trim());
  // A branch based on its children's own base has nowhere to send them:
  // that is a loop of bases, which the cards flag as "cycle".
  const merged = branch.prState?.toUpperCase() === 'MERGED' && !!ownBase && ownBase !== baseName;
  return {
    children: children.map((child) => ({
      id: child.id,
      branchName: child.branchName,
      prNumber: child.prNumber,
    })),
    baseName,
    retarget: merged ? { base: ownBase, mergedPrNumber: branch.prNumber } : null,
  };
}

/** How the retarget of one stacked branch ended. */
export type ChildRetargetOutcome = { ok: true } | { ok: false; error: string };

/** What DeleteBranchDialog says about the branches stacked on the branch. */
export interface DeletedParentCopy {
  /** The line over the list of stacked branches. */
  heading: string;
  /** What becomes of them, under the list: one paragraph each. */
  consequences: string[];
  /** What the retarget does, while it is on offer for the first time. */
  hint: string | null;
  /** The retarget button, or null when there is nothing left to retarget. */
  retargetLabel: string | null;
}

/**
 * The dialog's wording for `impact`. `outcomes` holds the stacked branches
 * a retarget has been tried on, by id; a branch that is not in it has not
 * been tried.
 */
export function deletedParentCopy(
  impact: DeletedParentImpact,
  outcomes: ReadonlyMap<string, ChildRetargetOutcome> = new Map()
): DeletedParentCopy {
  const total = impact.children.length;
  const heading =
    total === 1
      ? '1 branch is stacked on this branch:'
      : `${total} branches are stacked on this branch:`;
  const staysBased = `based on ${impact.baseName}, which will no longer be in this project.`;
  const stays = (count: number) => `${count === 1 ? 'It stays' : 'They stay'} ${staysBased}`;

  const offer = impact.retarget;
  if (!offer) return { heading, consequences: [stays(total)], hint: null, retargetLabel: null };

  const done = impact.children.filter((child) => outcomes.get(child.id)?.ok === true).length;
  const failed = impact.children.filter((child) => outcomes.get(child.id)?.ok === false).length;
  const hint = `Retargeting changes the base to ${offer.base} in Staged, after it retargets an open pull request on GitHub. Nothing is rebased.`;

  // Nothing tried yet, or a run that has refused nothing so far.
  if (failed === 0 && done < total) {
    const pr = offer.mergedPrNumber != null ? ` (#${offer.mergedPrNumber})` : '';
    const left =
      total === 1
        ? `Left as it is, it stays ${staysBased}`
        : `Left as they are, they stay ${staysBased}`;
    return {
      heading,
      consequences: [
        `This branch's pull request${pr} is merged, so ${total === 1 ? 'it' : 'they'} can be retargeted to ${offer.base} first. ${left}`,
      ],
      hint,
      retargetLabel: `Retarget to ${offer.base}`,
    };
  }

  const chip =
    offer.mergedPrNumber != null
      ? `"contains merged #${offer.mergedPrNumber}"`
      : '"contains merged"';
  let moved = `${done} ${done === 1 ? 'is' : 'are'}`;
  if (done === total) moved = total === 1 ? 'It is' : 'They are';
  const retargeted = `${moved} now based on ${offer.base}. A card that then shows ${chip} still has this branch's commits. Restack it before deleting this branch: the restack finds those commits from this branch's merged pull request.`;
  if (failed === 0) return { heading, consequences: [retargeted], hint: null, retargetLabel: null };

  const refused =
    total === 1 ? 'It could not be retargeted.' : `${failed} of ${total} could not be retargeted.`;
  return {
    heading,
    consequences: [`${refused} ${stays(failed)}`, ...(done > 0 ? [retargeted] : [])],
    hint: null,
    retargetLabel: 'Retry',
  };
}
