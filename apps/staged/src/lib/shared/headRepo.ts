/**
 * Where the fork of a fork pull request comes from, for the labels that show
 * it in place of the repository.
 *
 * The fork is recorded on the branch imported from the pull request
 * (`Branch.headRepo`), not on the project repo: a sibling branch created here
 * is pushed to the repository itself. A branch's own surfaces (its card, its
 * sessions) read its fork through `branchRepoLabel`. Surfaces that label a
 * project repo as a whole (cards, filters, search, the palette) ask
 * `repoHeadRepo`, which names a fork only when the repo's branches agree.
 */

import type { Branch, BranchRepoLabel, ProjectRepo } from '../types';

/** The repo as `branch`'s surfaces label it; null when the branch has none. */
export function branchRepoLabel(
  repo: Pick<ProjectRepo, 'githubRepo' | 'subpath'> | null | undefined,
  branch: Pick<Branch, 'headRepo'>
): BranchRepoLabel | null {
  if (!repo) return null;
  return { githubRepo: repo.githubRepo, subpath: repo.subpath, headRepo: branch.headRepo };
}

/**
 * The fork that stands in for a project repo where the repo is labelled as a
 * whole: the one every branch on it is headed in. Null when the repo has no
 * branch among `branches`, when none is headed in a fork, or when its
 * branches differ, so a repo with one branch reads as that branch does.
 */
export function repoHeadRepo(
  repo: Pick<ProjectRepo, 'id'>,
  branches: readonly Pick<Branch, 'projectRepoId' | 'headRepo'>[] | undefined
): string | null {
  let shared: string | null | undefined;
  for (const branch of branches ?? []) {
    if (branch.projectRepoId !== repo.id) continue;
    if (shared === undefined) shared = branch.headRepo;
    else if (shared !== branch.headRepo) return null;
  }
  return shared ?? null;
}
