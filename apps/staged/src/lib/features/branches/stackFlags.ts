/**
 * What a branch card says about a stacked branch that is out of step with
 * its parent: the chips in its header and the notice over its timeline.
 *
 * Two sources feed them. `Branch.stack` is the branch's place in the
 * project's stacks, from the branches' bases. `BranchGitState.stack` is what
 * git says about it, which arrives with the timeline and is absent until
 * then.
 */

import type { Branch, BranchStackGitState, StackParentCommits } from '../../types';

export type StackChipKind =
  'cycle' | 'parent-merged' | 'contains-merged' | 'parent-rewritten' | 'needs-restack';

export interface StackChip {
  kind: StackChipKind;
  label: string;
  /** The tooltip, which says what the label abbreviates. */
  title: string;
}

function commitCount(count: number): string {
  return `${count} commit${count === 1 ? '' : 's'}`;
}

/**
 * The one chip git's flags give a branch. A branch that carries a merged
 * parent's commits or a rewritten parent's old ones also needs a restack, so
 * the more specific flag is the one shown.
 */
function gitChip(
  gitStack: BranchStackGitState | null | undefined,
  baseName: string
): StackChip | null {
  if (!gitStack) return null;
  const commits = gitStack.parentCommits;
  if (gitStack.containsMergedParent && commits?.mergedPrNumber != null) {
    const from = commits.mergedBranchName ? `${commits.mergedBranchName}, ` : 'a branch ';
    return {
      kind: 'contains-merged',
      label: `contains merged #${commits.mergedPrNumber}`,
      title: `This branch still has ${commitCount(commits.count)} from ${from}which was merged as PR #${commits.mergedPrNumber}.`,
    };
  }
  if (gitStack.parentRewritten) {
    const carried = commits
      ? ` This branch still has ${commitCount(commits.count)} it dropped.`
      : '';
    return {
      kind: 'parent-rewritten',
      label: 'parent rewritten',
      title: `${baseName} was rewritten after this branch was started on it.${carried}`,
    };
  }
  if (gitStack.needsRestack) {
    return {
      kind: 'needs-restack',
      label: 'needs restack',
      title: `${baseName} has commits this branch is not based on.`,
    };
  }
  return null;
}

/**
 * The state chips of a branch card, in the order they are shown.
 *
 * - "cycle": the branch's base leads back to the branch through the
 *   project's branches.
 * - "parent merged": the project branch this one is stacked on has a merged
 *   pull request, and this branch is still based on it.
 * - one of "contains merged #N", "parent rewritten" and "needs restack",
 *   from git.
 *
 * `parent` is the project branch `branch.stack.parentBranchId` names, when
 * the list has it. `baseName` is the branch's base as its capsule shows it.
 */
export function stackChips(
  branch: Pick<Branch, 'stack'>,
  parent: Pick<Branch, 'prNumber' | 'prState'> | null,
  gitStack: BranchStackGitState | null | undefined,
  baseName: string
): StackChip[] {
  const chips: StackChip[] = [];
  if (branch.stack?.cycle) {
    chips.push({
      kind: 'cycle',
      label: 'cycle',
      title:
        'The bases of this branch and others in the project lead back to each other, so they cannot all be stacked as their bases say.',
    });
  }
  if (branch.stack?.parentBranchId != null && parent?.prState === 'MERGED') {
    const pr = parent.prNumber != null ? ` (PR #${parent.prNumber})` : '';
    chips.push({
      kind: 'parent-merged',
      label: 'parent merged',
      title: `${baseName}${pr} has been merged. This branch is still based on it.`,
    });
  }
  const fromGit = gitChip(gitStack, baseName);
  if (fromGit) chips.push(fromGit);
  return chips;
}

/** The notice over the timeline of a branch that carries a parent's commits. */
export interface StackStaleNotice {
  /** The sentence up to the branch it names. */
  lead: string;
  /** The branch the commits are from, shown as a branch name. */
  source: string;
  /** The rest of the notice. */
  tail: string;
}

const UNTIL_RESTACKED =
  "They stay in this branch's diff, commit list and pull request until it is restacked.";

/**
 * The notice for the parent's commits a branch carries, or null when it
 * carries none. `baseName` is the branch's base as its capsule shows it.
 */
export function stackStaleNotice(
  commits: StackParentCommits | null | undefined,
  baseName: string
): StackStaleNotice | null {
  if (!commits || commits.count <= 0) return null;
  const lead = `Includes ${commitCount(commits.count)} from`;
  if (commits.mergedPrNumber != null) {
    return {
      lead,
      source: commits.mergedBranchName ?? 'a merged branch',
      tail: ` (merged as #${commits.mergedPrNumber}). ${UNTIL_RESTACKED}`,
    };
  }
  return {
    lead: `${lead} an earlier version of`,
    source: baseName,
    tail: `, which was rewritten. ${UNTIL_RESTACKED}`,
  };
}
