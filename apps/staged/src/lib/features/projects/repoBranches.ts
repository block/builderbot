// repoBranches.ts — a project's branches seen per repository.
//
// A project can hold several branches of one repository on one repo row.
// These are the pure rules the project view shares for that: which repo row
// an add lands on, what a row already has, and which rows have siblings.

import type { Branch, ProjectRepo } from '../../types';

type RepoAddress = Pick<ProjectRepo, 'githubRepo' | 'subpath'>;
type RepoRow = Pick<ProjectRepo, 'id' | 'githubRepo' | 'subpath'>;
type BranchRow = Pick<Branch, 'projectRepoId' | 'branchName' | 'prNumber' | 'createdAt'>;

/** A subpath as the store holds it: trimmed, with no slash at either end. */
export function normalizeSubpath(subpath: string | null | undefined): string {
  return (subpath ?? '').trim().replace(/^\/+|\/+$/g, '');
}

function sameRepository(a: string, b: string): boolean {
  return a.toLowerCase() === b.toLowerCase();
}

/**
 * The project's repo row for `githubRepo` + `subpath`, or null when the
 * project does not have that repository under that subpath.
 *
 * Compared as `stagedctl project add-branch` compares them: the name without
 * case, since GitHub's names are case-insensitive, and the subpath
 * normalised. The same repository under another subpath is another row.
 */
export function attachedRepoFor<R extends RepoAddress>(
  repos: readonly R[],
  githubRepo: string,
  subpath: string | null | undefined
): R | null {
  const wanted = normalizeSubpath(subpath);
  return (
    repos.find(
      (repo) =>
        sameRepository(repo.githubRepo, githubRepo) && normalizeSubpath(repo.subpath) === wanted
    ) ?? null
  );
}

/**
 * What a repo + subpath goes by in a set of the project's repos: the name
 * without case and the subpath normalised, as `attachedRepoFor` compares
 * them.
 */
export function repoAddressKey(githubRepo: string, subpath: string | null | undefined): string {
  return `${githubRepo.toLowerCase()}\x00${normalizeSubpath(subpath)}`;
}

/** The keys of the repos a project has, for the repo picker to mark. */
export function inProjectRepoKeys(repos: readonly RepoAddress[]): Set<string> {
  return new Set(repos.map((repo) => repoAddressKey(repo.githubRepo, repo.subpath)));
}

/**
 * `repos` with the ones the project has after the ones it lacks, each group
 * in the order it came in.
 *
 * The repo picker numbers its recent repos for ⌘1–⌘9. While an attached
 * repo could not be picked it was left out, so the numbers went to the
 * repos the project lacks. Now that picking one adds a branch it is listed,
 * and listed last, so those numbers still pick the repos they did. As a
 * chip it has no number of its own: the search dropdown lists it after the
 * user's repos, where the number it would have here is another repo.
 */
export function projectReposLast<R extends RepoAddress>(
  repos: readonly R[],
  inProject: ReadonlySet<string> | null | undefined
): R[] {
  if (!inProject || inProject.size === 0) return [...repos];
  const has = (repo: R) => inProject.has(repoAddressKey(repo.githubRepo, repo.subpath));
  return [...repos.filter((repo) => !has(repo)), ...repos.filter(has)];
}

/** The names of the branches on `repoId`, oldest first. */
export function branchNamesOnRepo(repoId: string, branches: readonly BranchRow[]): string[] {
  return branches
    .filter((branch) => branch.projectRepoId === repoId)
    .sort((a, b) => a.createdAt - b.createdAt)
    .map((branch) => branch.branchName);
}

/**
 * `names` as the add-branch form reads them out: "the branch 'a'", "the
 * branches 'a' and 'b'", and past three names "the branches 'a', 'b', 'c'
 * and 2 more". Null for no names.
 */
export function branchNamesPhrase(names: readonly string[]): string | null {
  if (names.length === 0) return null;
  const quoted = names.map((name) => `'${name}'`);
  if (quoted.length === 1) return `the branch ${quoted[0]}`;
  const shown = quoted.slice(0, 3);
  const rest = quoted.length - shown.length;
  if (rest > 0) return `the branches ${shown.join(', ')} and ${rest} more`;
  return `the branches ${shown.slice(0, -1).join(', ')} and ${shown[shown.length - 1]}`;
}

/**
 * Why `ask` cannot be added to `repo` as another branch, or null when it can.
 *
 * The app refuses a branch the repository already has in the project, by
 * name or by pull request, on this repo row or on another subpath of the
 * same repository: they share one clone, where a branch is checked out once.
 * Said here first so the form can say it before the user submits.
 */
export function addBranchBlocker(
  ask: { branchName: string; prNumber?: number | null },
  repo: RepoRow,
  repos: readonly RepoRow[],
  branches: readonly BranchRow[]
): string | null {
  const name = ask.branchName.trim();
  const sameRepositoryRows = new Set(
    repos.filter((row) => sameRepository(row.githubRepo, repo.githubRepo)).map((row) => row.id)
  );
  sameRepositoryRows.add(repo.id);
  const taken = branches.find(
    (branch) =>
      branch.projectRepoId !== null &&
      sameRepositoryRows.has(branch.projectRepoId) &&
      (branch.branchName === name || (ask.prNumber != null && branch.prNumber === ask.prNumber))
  );
  if (!taken) return null;
  return taken.branchName === name
    ? `This project already has the branch '${name}' of ${repo.githubRepo}.`
    : `This project already has pull request #${ask.prNumber} of ${repo.githubRepo}, as the branch '${taken.branchName}'.`;
}

/**
 * The branch a new branch is added on top of, as the card's "New Branch on
 * Top…" opens the add-branch form.
 */
export interface StackOn {
  /** The repo row the parent is on. The base applies to a branch added to it. */
  projectRepoId: string;
  /** The parent's name in the project. */
  branchName: string;
  /** The parent's name on origin: the base the new branch is given. */
  base: string;
}

/**
 * The base a branch added on top of `stackOn` gets, and the line the form
 * says it with.
 *
 * A pull request keeps the base GitHub has for it: the app follows that
 * base while the pull request is open, so any other would be overwritten on
 * the next poll. `onTop` says whether the base is still the parent, which
 * is what the form's title goes by: a pull request that targets another
 * branch is added as a plain branch.
 */
export function stackOnBase(
  stackOn: StackOn,
  pr: { number: number; baseRef: string } | null | undefined
): { base: string; hint: string; onTop: boolean } {
  const parent =
    stackOn.branchName === stackOn.base
      ? `'${stackOn.branchName}'`
      : `'${stackOn.branchName}' (${stackOn.base} on origin)`;
  if (pr && pr.baseRef !== stackOn.base) {
    return {
      base: pr.baseRef,
      hint: `Pull request #${pr.number} targets ${pr.baseRef}, so it is added on ${pr.baseRef} and not on top of ${parent}.`,
      onTop: false,
    };
  }
  if (pr) {
    return {
      base: stackOn.base,
      hint: `Pull request #${pr.number} targets ${stackOn.base}, so it is stacked on ${parent}.`,
      onTop: true,
    };
  }
  return {
    base: stackOn.base,
    hint: `Stacked on ${parent}: the branch starts from origin/${stackOn.base}, in its own worktree, and its diff and pull request are read against it.`,
    onTop: true,
  };
}

/**
 * The repo rows that hold more than one of `branches`. A card on one of them
 * leads with its branch name, since the repo label no longer tells the cards
 * apart.
 */
export function reposWithSeveralBranches(
  branches: readonly Pick<Branch, 'projectRepoId'>[]
): Set<string> {
  const seen = new Set<string>();
  const several = new Set<string>();
  for (const { projectRepoId } of branches) {
    if (!projectRepoId) continue;
    if (seen.has(projectRepoId)) several.add(projectRepoId);
    else seen.add(projectRepoId);
  }
  return several;
}
