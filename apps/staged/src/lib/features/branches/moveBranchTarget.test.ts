import { describe, expect, it } from 'vitest';
import {
  branchRepoIdentity,
  filterMoveTargets,
  isMoveTargetChecking,
  moveStackWarning,
  moveTargetInvalidReason,
  nextMoveTargetIndex,
  repoKey,
} from './moveBranchTarget';
import type { Branch, Project, ProjectRepo } from '../../types';

function project(overrides: Partial<Project> & { id: string; name: string }): Project {
  return {
    githubRepo: null,
    location: 'local',
    subpath: null,
    createdAt: 0,
    updatedAt: 0,
    ...overrides,
  };
}

function repo(overrides: Partial<ProjectRepo> & { id: string; githubRepo: string }): ProjectRepo {
  return {
    projectId: 'p',
    subpath: null,
    isPrimary: false,
    reason: null,
    createdAt: 0,
    updatedAt: 0,
    ...overrides,
  };
}

describe('repoKey', () => {
  it('treats a null and an empty subpath as the same repo, like the unique index', () => {
    expect(repoKey('acme/widgets', null)).toBe(repoKey('acme/widgets', ''));
    expect(repoKey('acme/widgets', 'apps/web')).not.toBe(repoKey('acme/widgets', null));
  });
});

describe('branchRepoIdentity', () => {
  it('prefers the branch’s own repo row', () => {
    const identity = branchRepoIdentity(
      repo({ id: 'r1', githubRepo: 'acme/widgets', subpath: 'apps/web' }),
      project({ id: 'p1', name: 'Source', githubRepo: 'acme/other' })
    );

    expect(identity).toEqual({ githubRepo: 'acme/widgets', subpath: 'apps/web' });
  });

  it('falls back to the source project’s primary repo for a branch with no row', () => {
    const identity = branchRepoIdentity(
      null,
      project({ id: 'p1', name: 'Source', githubRepo: 'acme/widgets', subpath: 'apps/web' })
    );

    expect(identity).toEqual({ githubRepo: 'acme/widgets', subpath: 'apps/web' });
  });

  it('has no identity when neither the row nor the project names a repo', () => {
    expect(branchRepoIdentity(null, project({ id: 'p1', name: 'Empty' }))).toBeNull();
  });
});

describe('filterMoveTargets', () => {
  const alpha = project({ id: 'a', name: 'Alpha' });
  const beta = project({ id: 'b', name: 'Beta' });
  const repos = new Map<string, ProjectRepo[]>([
    ['a', [repo({ id: 'r1', githubRepo: 'acme/widgets' })]],
    ['b', [repo({ id: 'r2', githubRepo: 'other/gadgets', subpath: 'apps/web' })]],
  ]);

  it('returns every candidate for an empty query', () => {
    expect(filterMoveTargets([alpha, beta], repos, '  ')).toEqual([alpha, beta]);
  });

  it('matches on the project name', () => {
    expect(filterMoveTargets([alpha, beta], repos, 'bet')).toEqual([beta]);
  });

  it('matches on an attached repo path, including its subpath', () => {
    expect(filterMoveTargets([alpha, beta], repos, 'widgets')).toEqual([alpha]);
    expect(filterMoveTargets([alpha, beta], repos, 'gadgets/apps/web')).toEqual([beta]);
  });

  it('matches nothing when neither the name nor a repo matches', () => {
    expect(filterMoveTargets([alpha, beta], repos, 'zzz')).toEqual([]);
  });

  it('matches every term of a multi-word query against the name, in any order', () => {
    const oneTwoThree = project({ id: 'c', name: 'one two three' });
    const all = [alpha, beta, oneTwoThree];
    expect(filterMoveTargets(all, repos, 'one three')).toEqual([oneTwoThree]);
    expect(filterMoveTargets(all, repos, 'Three ONE')).toEqual([oneTwoThree]);
    expect(filterMoveTargets(all, repos, 'one four')).toEqual([]);
  });

  it('lets terms span the project name and an attached repo', () => {
    expect(filterMoveTargets([alpha, beta], repos, 'alpha widgets')).toEqual([alpha]);
    expect(filterMoveTargets([alpha, beta], repos, 'web beta')).toEqual([beta]);
    expect(filterMoveTargets([alpha, beta], repos, 'alpha gadgets')).toEqual([]);
  });
});

describe('moveTargetInvalidReason', () => {
  const branchRepo = { githubRepo: 'acme/widgets', subpath: null };

  it('rejects a remote project, repos fetched or not', () => {
    const remote = project({ id: 'r', name: 'Remote', location: 'remote' });

    expect(moveTargetInvalidReason(remote, branchRepo, undefined)).toBe(
      "Remote projects can't receive branches."
    );
    expect(moveTargetInvalidReason(remote, branchRepo, [])).toBe(
      "Remote projects can't receive branches."
    );
  });

  it('rejects a project that already has the branch’s repo', () => {
    const target = project({ id: 't', name: 'Target' });

    expect(
      moveTargetInvalidReason(target, branchRepo, [repo({ id: 'r1', githubRepo: 'acme/widgets' })])
    ).toBe('Target already has acme/widgets attached.');
  });

  it('names the subpath when the branch’s repo has one', () => {
    const target = project({ id: 't', name: 'Target' });

    expect(
      moveTargetInvalidReason(target, { githubRepo: 'acme/widgets', subpath: 'apps/web' }, [
        repo({ id: 'r1', githubRepo: 'acme/widgets', subpath: 'apps/web' }),
      ])
    ).toBe('Target already has acme/widgets (apps/web) attached.');
  });

  it('counts an empty destination subpath as the same repo as a null one', () => {
    const target = project({ id: 't', name: 'Target' });

    expect(
      moveTargetInvalidReason(target, branchRepo, [
        repo({ id: 'r1', githubRepo: 'acme/widgets', subpath: '' }),
      ])
    ).toBe('Target already has acme/widgets attached.');
  });

  it('accepts a project holding the same repo at a different subpath', () => {
    const target = project({ id: 't', name: 'Target' });

    expect(
      moveTargetInvalidReason(target, branchRepo, [
        repo({ id: 'r1', githubRepo: 'acme/widgets', subpath: 'apps/web' }),
      ])
    ).toBeNull();
  });

  it('accepts a project with no overlapping repo', () => {
    const target = project({ id: 't', name: 'Target' });

    expect(
      moveTargetInvalidReason(target, branchRepo, [repo({ id: 'r1', githubRepo: 'other/gadgets' })])
    ).toBeNull();
  });
});

describe('nextMoveTargetIndex', () => {
  it('starts at the first row when nothing is selected', () => {
    expect(nextMoveTargetIndex(-1, 1, 3)).toBe(0);
    expect(nextMoveTargetIndex(-1, -1, 3)).toBe(0);
  });

  it('steps within the list and stops at both ends', () => {
    expect(nextMoveTargetIndex(0, 1, 3)).toBe(1);
    expect(nextMoveTargetIndex(2, 1, 3)).toBe(2);
    expect(nextMoveTargetIndex(1, -1, 3)).toBe(0);
    expect(nextMoveTargetIndex(0, -1, 3)).toBe(0);
  });

  it('clamps a cursor left past the end by a narrowing query', () => {
    expect(nextMoveTargetIndex(7, -1, 2)).toBe(1);
    expect(nextMoveTargetIndex(7, 1, 2)).toBe(1);
  });

  it('selects nothing when the query matched nothing', () => {
    expect(nextMoveTargetIndex(-1, 1, 0)).toBe(-1);
    expect(nextMoveTargetIndex(3, -1, 0)).toBe(-1);
  });
});

describe('isMoveTargetChecking', () => {
  it('waits on a local project whose repos have not been fetched', () => {
    expect(isMoveTargetChecking(project({ id: 't', name: 'Target' }), undefined)).toBe(true);
    expect(isMoveTargetChecking(project({ id: 't', name: 'Target' }), [])).toBe(false);
  });

  it('does not wait on a remote project — it is rejected either way', () => {
    expect(
      isMoveTargetChecking(project({ id: 'r', name: 'Remote', location: 'remote' }), undefined)
    ).toBe(false);
  });
});

describe('moveStackWarning', () => {
  type StackBranch = Pick<Branch, 'id' | 'branchName' | 'baseBranch' | 'createdAt' | 'stack'>;

  function stacked(id: string, parentBranchId: string | null, position: number): StackBranch {
    return {
      id,
      branchName: id,
      baseBranch: parentBranchId ? `origin/${parentBranchId}` : 'origin/main',
      createdAt: position,
      stack: { parentBranchId, externalBase: null, depth: 0, position, cycle: false },
    };
  }

  // main ← feat-a ← feat-b ← feat-c ← feat-e
  //                        ← feat-d
  const a = stacked('feat-a', null, 0);
  const b = stacked('feat-b', 'feat-a', 1);
  const c = stacked('feat-c', 'feat-b', 2);
  const e = stacked('feat-e', 'feat-c', 3);
  const d = stacked('feat-d', 'feat-b', 4);
  const solo = stacked('solo', null, 5);
  const branches = [solo, d, e, c, b, a];

  it('is null for a branch that is in no stack', () => {
    expect(moveStackWarning(solo, branches, 'Alpha')).toBeNull();
    expect(moveStackWarning(a, [a, solo], 'Alpha')).toBeNull();
  });

  it('is null for a base the project never had', () => {
    const outside: StackBranch = {
      ...stacked('feat-x', null, 0),
      baseBranch: 'origin/release',
      stack: { parentBranchId: null, externalBase: 'release', depth: 0, position: 0, cycle: false },
    };
    expect(moveStackWarning(outside, [outside, solo], 'Alpha')).toBeNull();
  });

  it('says the parent stays behind', () => {
    expect(moveStackWarning(e, branches, 'Alpha')).toBe(
      "This branch is stacked on 'feat-c', which stays in Alpha. Only this branch moves, and it keeps 'feat-c' as its base."
    );
  });

  it('says a child stays behind', () => {
    expect(moveStackWarning(a, [a, b], 'Alpha')).toBe(
      "'feat-b' is stacked on this branch. It stays in Alpha, stacked on a branch that project no longer has. Only this branch moves."
    );
  });

  it('counts the branches above its children', () => {
    expect(moveStackWarning(a, branches, 'Alpha')).toBe(
      "'feat-b' is stacked on this branch, with 3 more on top. They stay in Alpha, stacked on a branch that project no longer has. Only this branch moves."
    );
  });

  it('names both halves for a branch in the middle of a stack', () => {
    expect(moveStackWarning(b, branches, 'Alpha')).toBe(
      "This branch is stacked on 'feat-a', which stays in Alpha. 'feat-c' and 'feat-d' are stacked on this branch, with 1 more on top. They stay in Alpha, stacked on a branch that project no longer has. Only this branch moves, and it keeps 'feat-a' as its base."
    );
  });

  it('lists three or more children with commas', () => {
    const third = stacked('feat-f', 'feat-b', 6);
    expect(moveStackWarning(b, [...branches, third], 'Alpha')).toContain(
      "'feat-c', 'feat-d' and 'feat-f' are stacked on this branch"
    );
  });

  it("names the parent by the branch's base, its name on origin", () => {
    const parent = { ...stacked('p', null, 0), branchName: 'feature-x-2' };
    const child = { ...stacked('k', 'p', 1), baseBranch: 'origin/feature-x' };
    expect(moveStackWarning(child, [parent, child], 'Alpha')).toContain(
      "stacked on 'feature-x', which stays in Alpha"
    );
  });

  it("reads the link off the project's list for a branch that came without one", () => {
    const unlinked = { ...e, stack: undefined };
    expect(moveStackWarning(unlinked, branches, 'Alpha')).toBe(
      moveStackWarning(e, branches, 'Alpha')
    );
  });

  it('says "this project" while the project\'s name is not known', () => {
    expect(moveStackWarning(e, branches)).toContain("'feat-c', which stays in this project.");
    expect(moveStackWarning(e, branches, '  ')).toContain('which stays in this project.');
  });
});
