/**
 * What a branch card says about a stacked branch that is out of step with
 * its parent: the chips in its header, the notice over its timeline, and
 * what its Rebase and Squash controls become while it carries commits of
 * its parent.
 *
 * A branch can also have the commits of a merged pull request that git
 * cannot place: merging that pull request's head into the base does not come
 * out clean, so git shows neither that the base has their changes nor that
 * it lacks them (`BranchStackGitState.unshownMergedParent`). Nothing is left
 * behind for such a branch, so its controls go on saying "Rebase". Its chip
 * and its notice say what is not known, and its Squash is held until a
 * rebase has settled it (`unshownSquashBlock`).
 *
 * Two sources feed them. `Branch.stack` is the branch's place in the
 * project's stacks, from the branches' bases. `BranchGitState.stack` is what
 * git says about it, which arrives with the timeline and is absent until
 * then.
 */

import type { Branch, BranchStackGitState, StackParentCommits } from '../../types';

export type StackChipKind =
  'cycle' | 'parent-merged' | 'contains-merged' | 'parent-rewritten' | 'behind-parent';

export interface StackChip {
  kind: StackChipKind;
  label: string;
  /** The tooltip, which says what the label abbreviates. */
  title: string;
  /** What the chip offers to do about it. The chip is then a button. */
  action?: StackChipAction;
}

/**
 * "Retarget and restack", on the chip of a branch whose parent is merged:
 * give the branch its parent's base, which is where the parent's commits
 * went, and restack it there.
 */
export interface StackChipAction {
  /** The base the branch is given, as a bare branch name. */
  base: string;
  /** The words on the chip after its label. */
  label: string;
  /** The chip's tooltip and accessible name: the chip's title, then what a
   *  click does. */
  title: string;
}

/**
 * The project branch a branch is stacked on, as much of it as the chips
 * read. Its base is what "Retarget and restack" moves the branch onto.
 */
export type StackParent = Pick<Branch, 'prNumber' | 'prState'> &
  Partial<Pick<Branch, 'baseBranch'>>;

function bareBranchName(ref: string): string {
  return ref.trim().replace(/^origin\//, '');
}

function commitCount(count: number): string {
  return `${count} commit${count === 1 ? '' : 's'}`;
}

/** The merged pull request's commits git shows nothing about, if any. */
function unshownCommits(
  gitStack: BranchStackGitState | null | undefined
): StackParentCommits | null {
  const commits = gitStack?.unshownMergedParent;
  return commits && commits.count > 0 && commits.mergedPrNumber != null ? commits : null;
}

/** "feat-a (merged as #101)", or the stand-in for a branch with no name. */
function mergedSource(commits: StackParentCommits): string {
  return `${commits.mergedBranchName ?? 'a branch'} (merged as #${commits.mergedPrNumber})`;
}

/**
 * The one chip git's flags give a branch. A branch that carries a merged
 * parent's commits or a rewritten parent's old ones is also behind its
 * parent, so the more specific flag is the one shown.
 *
 * A branch with a merged pull request's commits git shows nothing about
 * gets the "contains merged #N" chip too: it has those commits, which is
 * all the label says. Its tooltip says what is not known and that a rebase
 * keeps them.
 *
 * A parent that only gained commits is "behind parent" and not "needs
 * restack": that branch's rebase is a plain one, and its controls say
 * "Rebase". "Restack" is said only where `restackAction` makes the controls
 * say it, for a branch that carries commits of its parent.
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
  const unshown = unshownCommits(gitStack);
  if (unshown) {
    const from = unshown.mergedBranchName ? `${unshown.mergedBranchName}, ` : 'a branch ';
    return {
      kind: 'contains-merged',
      label: `contains merged #${unshown.mergedPrNumber}`,
      title: `This branch still has ${commitCount(unshown.count)} from ${from}which was merged as PR #${unshown.mergedPrNumber}. Git could not show whether ${baseName} already has their changes, so a rebase keeps them. Rebase this branch before squashing it.`,
    };
  }
  if (gitStack.needsRestack) {
    return {
      kind: 'behind-parent',
      label: 'behind parent',
      title: `${baseName} has commits this branch is not based on. Rebase this branch to take them in.`,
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
 * - one of "contains merged #N", "parent rewritten" and "behind parent",
 *   from git.
 *
 * `parent` is the project branch `branch.stack.parentBranchId` names, when
 * the list has it. `baseName` is the branch's base as its capsule shows it.
 * With the parent's own base known, "parent merged" offers to move the
 * branch onto it (`StackChipAction`).
 */
export function stackChips(
  branch: Pick<Branch, 'stack'>,
  parent: StackParent | null,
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
    const title = `${baseName}${pr} has been merged. This branch is still based on it.`;
    const parentBase = parent.baseBranch ? bareBranchName(parent.baseBranch) : '';
    chips.push({
      kind: 'parent-merged',
      label: 'parent merged',
      title,
      // A parent based on this branch's own base name has nowhere to send
      // it: that is a loop of bases, which "cycle" already says.
      ...(parentBase && parentBase !== baseName
        ? {
            action: {
              base: parentBase,
              label: 'Retarget…',
              title: `${title} Retarget this branch to ${parentBase} and restack it.`,
            },
          }
        : {}),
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

const RESTACK_TO_REMOVE = 'Restack to remove them.';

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
      tail: ` (merged as #${commits.mergedPrNumber}). ${RESTACK_TO_REMOVE}`,
    };
  }
  return {
    lead: `${lead} an earlier version of`,
    source: baseName,
    tail: `, which was rewritten. ${RESTACK_TO_REMOVE}`,
  };
}

/**
 * The notice for a merged pull request's commits git shows nothing about, or
 * null when the branch has none. `baseName` is the branch's base as its
 * capsule shows it.
 *
 * It does not say "Restack": a restack leaves none of these commits behind.
 * The rebase replays them, and stops on one that conflicts with the base.
 */
export function stackUnshownNotice(
  commits: StackParentCommits | null | undefined,
  baseName: string
): StackStaleNotice | null {
  if (!commits || commits.count <= 0 || commits.mergedPrNumber == null) return null;
  return {
    lead: `Includes ${commitCount(commits.count)} from`,
    source: commits.mergedBranchName ?? 'a merged branch',
    tail: ` (merged as #${commits.mergedPrNumber}). Git could not show whether ${baseName} already has their changes, so a rebase keeps them and may stop on one that conflicts. Where it stops, a commit whose change ${baseName} already has can be skipped. Rebase before squashing.`,
  };
}

/** What a rebase does to the merge commits of a branch, for a tooltip. */
export const MERGES_LINEARISED =
  'Merge commits are linearised: pure automatic merges are dropped, and hand edits made inside a merge are kept as their own commit.';

/**
 * What the Rebase and Squash controls of a branch say while it carries
 * commits of its parent. Its rebase is then a restack: the app replays only
 * the branch's own commits. Its squash is refused until then, since it
 * would fold the parent's commits into the branch's one commit.
 */
export interface RestackAction {
  /** The tooltip of the controls that restack: what stays behind. */
  title: string;
  /** Why the branch cannot be squashed yet. */
  squashBlockedReason: string;
}

/**
 * The restack a branch's rebase is, or null for a branch whose rebase is a
 * plain one: a root, an intact stack, or a parent that only gained commits.
 * `baseName` is the branch's base as its capsule shows it.
 *
 * This is read off the git state the card last loaded. The app looks again,
 * in the checkout, when the rebase or the squash runs.
 */
export function restackAction(
  gitStack: BranchStackGitState | null | undefined,
  baseName: string
): RestackAction | null {
  if (!gitStack || !(gitStack.parentRewritten || gitStack.containsMergedParent)) return null;
  const commits = gitStack.parentCommits;
  const carried =
    commits && commits.count > 0 ? `the ${commitCount(commits.count)}` : 'the commits';
  let whose = 'its parent';
  if (commits?.mergedPrNumber != null) {
    whose = `${commits.mergedBranchName ?? 'a branch'} (merged as #${commits.mergedPrNumber})`;
  } else if (commits) {
    whose = `an earlier version of ${baseName}`;
  }
  return {
    title: `Restack onto ${baseName}: rebase this branch's own commits and leave behind ${carried} it has from ${whose}. ${MERGES_LINEARISED}`,
    squashBlockedReason: `Restack first. This branch has ${carried.replace(/^the /, '')} from ${whose}, and a squash would fold them into its one commit.`,
  };
}

/**
 * Why a branch whose rebase is a plain one cannot be squashed yet, or null:
 * it has the commits of a merged pull request, and git could not show
 * whether its base already has their changes. A squash would fold them into
 * the branch's one commit. The advice is to rebase, not to restack: the
 * rebase keeps those commits, and whoever settles its conflicts decides
 * which of them the base already has.
 *
 * Like `restackAction`, this is read off the git state the card last loaded.
 * The squash looks again in the checkout and refuses there with the same
 * advice.
 */
export function unshownSquashBlock(
  gitStack: BranchStackGitState | null | undefined,
  baseName: string
): string | null {
  const commits = unshownCommits(gitStack);
  if (!commits) return null;
  return `Rebase first. This branch has ${commitCount(commits.count)} from ${mergedSource(commits)}, and git could not show whether ${baseName} already has their changes. A squash would fold them into its one commit.`;
}
