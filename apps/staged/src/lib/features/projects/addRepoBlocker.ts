import type { Branch, BranchGitState, Project } from '../../types';

/**
 * Why a repo can't be added to `project` right now, or `null` when it can.
 *
 * A remote project's repos share one Blox workspace, and a repo joins it by
 * being cloned into it, so the workspace has to be running. A remote project
 * with no remote branch has no workspace yet — one created without a repo —
 * and the first repo added provisions it, so nothing blocks that add.
 */
export function addRepoBlocker(project: Project, branches: Branch[]): string | null {
  if (project.location !== 'remote') return null;
  const workspaceBranches = branches.filter(
    (b) => b.branchType === 'remote' && b.workspaceName?.trim()
  );
  if (workspaceBranches.length === 0) return null;
  if (workspaceBranches.some((b) => b.workspaceStatus === 'running')) return null;
  if (workspaceBranches.some((b) => b.workspaceStatus === 'starting')) {
    return 'Workspace is provisioning. Wait until it is running, then add another repo.';
  }
  return 'Workspace must be running before adding another repo.';
}

/**
 * Why a new branch can't be put on top of `parent` at all, or `null` when it
 * can. The card's "New Branch on Top…" is disabled with this.
 *
 * A branch's base is a branch on origin. A pull request from a fork has no
 * branch there, and a merged one's is gone or about to be: what follows it
 * belongs on the branch it was merged into.
 */
export function newBranchOnTopBlocker(
  parent: Pick<Branch, 'headRepo' | 'prNumber' | 'prState'>,
  githubRepo: string | null | undefined
): string | null {
  if (parent.headRepo && githubRepo && parent.headRepo.toLowerCase() !== githubRepo.toLowerCase()) {
    return `This branch's pull request comes from the fork ${parent.headRepo}, so it has no branch on origin for another branch to be based on.`;
  }
  if (parent.prState === 'MERGED') {
    const pr = parent.prNumber != null ? `Pull request #${parent.prNumber}` : 'Its pull request';
    return `${pr} is merged. Add the new branch on the branch it was merged into.`;
  }
  return null;
}

/** Why a new branch can't go on top of a parent yet, and whether a push of
 *  the parent is the remedy. */
export interface UnpushedParentBlocker {
  reason: string;
  /** False when a plain push would be rejected: the parent has diverged
   *  from origin, and a force push or a reset is the user's to choose. */
  canPush: boolean;
}

function commits(count: number): string {
  return `${count} commit${count === 1 ? '' : 's'}`;
}

/**
 * What to say about `parent` once the app has found commits on it that
 * origin lacks, when a new branch was asked for on top of it.
 *
 * A branch on top of `parent` starts from the parent's branch on origin, so
 * it would start without those commits, and a parent that was never pushed
 * gives it nothing to start from. The parent is pushed first.
 *
 * `gitState` is the parent's git state as its card last loaded it. It only
 * words the reason: whether the parent is unpushed is the app's answer, not
 * this state's, so a state that has not loaded or looks in sync still
 * explains itself.
 */
export function unpushedParentBlocker(
  parent: Pick<Branch, 'branchName'>,
  gitState: Pick<BranchGitState, 'upstream'> | null | undefined
): UnpushedParentBlocker {
  const name = `'${parent.branchName}'`;
  const upstream = gitState?.upstream;
  const origin = upstream?.ref ?? `origin/${parent.branchName}`;
  const startsFrom = `A branch on top of it starts from ${origin}`;

  if (upstream && (!upstream.exists || upstream.relation === 'missing')) {
    return {
      reason: `${name} is not on origin yet. ${startsFrom}, so push it first.`,
      canPush: true,
    };
  }
  if (upstream?.relation === 'diverged') {
    return {
      reason:
        `${name} has diverged from ${origin}: ${commits(upstream.ahead)} here ` +
        `${upstream.ahead === 1 ? 'is' : 'are'} not on origin, and origin has ` +
        `${commits(upstream.behind)} this branch lacks. Force-push or reset it from its ` +
        `card, then add the branch on top.`,
      canPush: false,
    };
  }
  const unpushed =
    upstream?.relation === 'localAhead' && upstream.ahead > 0
      ? `${commits(upstream.ahead)} that ${upstream.ahead === 1 ? 'is' : 'are'} not on origin`
      : 'commits that are not on origin';
  return {
    reason: `${name} has ${unpushed}. ${startsFrom}, without them, so push it first.`,
    canPush: true,
  };
}
