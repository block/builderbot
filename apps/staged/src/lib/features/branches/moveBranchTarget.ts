/**
 * Which projects a branch can move to, and why a chosen one can't take it.
 *
 * MoveBranchDialog's list and its disabled Move button both read from here, so
 * the rules the backend enforces have exactly one frontend statement.
 */
import { searchTerms } from '../../shared/repoSearch';
import { matchesAllTerms, queryTerms } from '../../shared/textSearch';
import { projectDisplayName } from '../../shared/utils';
import type { Branch, Project, ProjectRepo } from '../../types';
import { formatBaseBranch } from './branchCardHelpers';
import { stackChildren, stackDescendants, stackParentOf } from './stackChildren';

/** The repo a branch travels with: `githubRepo` plus its optional subpath. */
export interface BranchRepo {
  githubRepo: string;
  subpath: string | null;
}

/**
 * A repo's identity inside a project, keyed the way the backend's
 * `idx_project_repos_unique` does — `(github_repo, COALESCE(subpath, ''))`, so a
 * NULL subpath and an empty one are the same repo.
 */
export function repoKey(githubRepo: string, subpath: string | null | undefined): string {
  return `${githubRepo}\x00${subpath ?? ''}`;
}

/**
 * The repo the branch moves with: its own `project_repos` row when it has one,
 * else its project's denormalized primary — mirroring the backend's
 * `resolve_branch_repo_slug` fallback.
 */
export function branchRepoIdentity(
  repo: ProjectRepo | null | undefined,
  sourceProject: Project | null | undefined
): BranchRepo | null {
  if (repo) {
    return { githubRepo: repo.githubRepo, subpath: repo.subpath };
  }
  if (sourceProject?.githubRepo) {
    return { githubRepo: sourceProject.githubRepo, subpath: sourceProject.subpath };
  }
  return null;
}

export function describeBranchRepo(repo: BranchRepo): string {
  return repo.subpath ? `${repo.githubRepo} (${repo.subpath})` : repo.githubRepo;
}

/**
 * The name a project is searched by, lower-cased for comparison. Every picker
 * that lists projects by name goes through here — the branch and note pickers'
 * filtering as well as the note picker's "create project" row — so one query
 * can't match a listed project and still be offered as a new one.
 */
export function projectSearchName(project: Project): string {
  return projectDisplayName(project).trim().toLowerCase();
}

/**
 * Match projects on their name and their attached repo paths. Every
 * whitespace-separated term of the query must match, in any order, and the
 * terms may span fields — "alpha widgets" finds a project named "Alpha" with
 * "acme/widgets" attached — the same rule the sidebar and All repos searches
 * follow, so a query that works there works here.
 */
export function filterMoveTargets(
  candidates: Project[],
  reposByProject: Map<string, ProjectRepo[]>,
  query: string
): Project[] {
  const terms = queryTerms(query);
  if (terms.length === 0) return candidates;
  return candidates.filter((project) =>
    matchesAllTerms(
      terms,
      projectSearchName(project),
      ...(reposByProject.get(project.id) ?? []).flatMap((repo) =>
        searchTerms(repo.githubRepo, repo.subpath)
      )
    )
  );
}

/**
 * Why `target` can't receive the branch, or `null` when it can.
 *
 * `targetRepos` is `undefined` for a project whose repos haven't been fetched:
 * the duplicate check would be a guess, so this returns `null` and callers gate
 * on [`isMoveTargetChecking`] instead of letting the move through.
 */
export function moveTargetInvalidReason(
  target: Project,
  branchRepo: BranchRepo | null,
  targetRepos: ProjectRepo[] | undefined
): string | null {
  // Remote projects share one Blox workspace across their branches, so a move
  // in would mean cross-workspace surgery on a filesystem we don't own.
  if (target.location === 'remote') return "Remote projects can't receive branches.";
  if (!targetRepos || !branchRepo) return null;
  const key = repoKey(branchRepo.githubRepo, branchRepo.subpath);
  if (targetRepos.some((repo) => repoKey(repo.githubRepo, repo.subpath) === key)) {
    return `${projectDisplayName(target)} already has ${describeBranchRepo(branchRepo)} attached.`;
  }
  return null;
}

function quotedList(names: string[]): string {
  const quoted = names.map((name) => `'${name}'`);
  if (quoted.length <= 2) return quoted.join(' and ');
  return `${quoted.slice(0, -1).join(', ')} and ${quoted[quoted.length - 1]}`;
}

/**
 * What moving `branch` out of its project does to the stack it is in, or
 * `null` when it is in none. A move takes the one branch: the branch it is
 * stacked on and the branches stacked on it stay behind, so each half is
 * left with a base that is not in its project.
 *
 * `projectBranches` is the branch list of the project it leaves and
 * `sourceProjectName` that project's name, when it is known. The parent goes
 * by the branch's base, which is its name on origin. A base the project
 * never had is no stack to split, so it warns of nothing.
 */
export function moveStackWarning(
  branch: Pick<Branch, 'id' | 'baseBranch' | 'stack'>,
  projectBranches: readonly Pick<Branch, 'id' | 'branchName' | 'createdAt' | 'stack'>[],
  sourceProjectName: string | null = null
): string | null {
  const parent = stackParentOf(branch, projectBranches);
  const children = stackChildren(branch, projectBranches);
  if (!parent && children.length === 0) return null;

  const project = sourceProjectName?.trim() || 'this project';
  const baseName = formatBaseBranch(branch.baseBranch.trim());
  const sentences: string[] = [];
  if (parent) {
    sentences.push(`This branch is stacked on '${baseName}', which stays in ${project}.`);
  }
  if (children.length > 0) {
    const above = stackDescendants(branch, projectBranches).length - children.length;
    const onTop = above > 0 ? `, with ${above} more on top` : '';
    const stay = children.length + above === 1 ? 'It stays' : 'They stay';
    sentences.push(
      `${quotedList(children.map((child) => child.branchName))} ${children.length === 1 ? 'is' : 'are'} stacked on this branch${onTop}.`,
      `${stay} in ${project}, stacked on a branch that project no longer has.`
    );
  }
  sentences.push(
    parent
      ? `Only this branch moves, and it keeps '${baseName}' as its base.`
      : 'Only this branch moves.'
  );
  return sentences.join(' ');
}

/**
 * The row an arrow key moves the keyboard cursor to, clamped into the list.
 *
 * `current` is derived from the selection rather than tracked alongside it, so
 * it is `-1` while nothing is selected and can name a row the current query has
 * filtered away; both have to land back inside the list rather than index off
 * the end of it. Returns `-1` for an empty list, which selects nothing.
 */
export function nextMoveTargetIndex(current: number, delta: number, length: number): number {
  if (length === 0) return -1;
  return Math.min(Math.max(current + delta, 0), length - 1);
}

/** Whether the target's repos still have to land before the move can be judged. */
export function isMoveTargetChecking(
  target: Project,
  targetRepos: ProjectRepo[] | undefined
): boolean {
  return target.location !== 'remote' && targetRepos === undefined;
}
