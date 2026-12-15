import { describe, expect, it } from 'vitest';
import {
  addBranchBlocker,
  attachedRepoFor,
  branchNamesOnRepo,
  branchNamesPhrase,
  normalizeSubpath,
  reposWithSeveralBranches,
} from './repoBranches';

const widgets = { id: 'r1', githubRepo: 'acme/widgets', subpath: null };
const widgetsApp = { id: 'r2', githubRepo: 'acme/widgets', subpath: 'packages/app' };
const gadgets = { id: 'r3', githubRepo: 'acme/gadgets', subpath: null };
const repos = [widgets, widgetsApp, gadgets];

function branch(
  projectRepoId: string | null,
  branchName: string,
  overrides: { prNumber?: number | null; createdAt?: number } = {}
) {
  return { projectRepoId, branchName, prNumber: null, createdAt: 0, ...overrides };
}

describe('normalizeSubpath', () => {
  it('trims and drops the slashes at either end', () => {
    expect(normalizeSubpath(' /packages/app/ ')).toBe('packages/app');
    expect(normalizeSubpath(null)).toBe('');
    expect(normalizeSubpath('   ')).toBe('');
  });
});

describe('attachedRepoFor', () => {
  it('finds the row for a repo the project has, whatever its case', () => {
    expect(attachedRepoFor(repos, 'acme/widgets', undefined)).toBe(widgets);
    expect(attachedRepoFor(repos, 'Acme/Widgets', '')).toBe(widgets);
  });

  it('tells two subpaths of one repository apart', () => {
    expect(attachedRepoFor(repos, 'acme/widgets', '/packages/app/')).toBe(widgetsApp);
    expect(attachedRepoFor(repos, 'acme/widgets', 'packages/other')).toBeNull();
    expect(attachedRepoFor(repos, 'acme/gadgets', 'packages/app')).toBeNull();
  });

  it('finds nothing for a repository the project lacks', () => {
    expect(attachedRepoFor(repos, 'acme/sprockets', null)).toBeNull();
    expect(attachedRepoFor([], 'acme/widgets', null)).toBeNull();
  });
});

describe('branchNamesOnRepo', () => {
  it("lists the repo row's branches oldest first, and no other row's", () => {
    const branches = [
      branch('r1', 'newest', { createdAt: 30 }),
      branch('r2', 'elsewhere', { createdAt: 5 }),
      branch('r1', 'oldest', { createdAt: 10 }),
      branch(null, 'no-repo', { createdAt: 1 }),
    ];
    expect(branchNamesOnRepo('r1', branches)).toEqual(['oldest', 'newest']);
    expect(branchNamesOnRepo('r3', branches)).toEqual([]);
  });
});

describe('branchNamesPhrase', () => {
  it('reads out one, two and three names in full', () => {
    expect(branchNamesPhrase(['a'])).toBe("the branch 'a'");
    expect(branchNamesPhrase(['a', 'b'])).toBe("the branches 'a' and 'b'");
    expect(branchNamesPhrase(['a', 'b', 'c'])).toBe("the branches 'a', 'b' and 'c'");
  });

  it('counts the names past the third', () => {
    expect(branchNamesPhrase(['a', 'b', 'c', 'd', 'e'])).toBe(
      "the branches 'a', 'b', 'c' and 2 more"
    );
  });

  it('is null for a repo row with no branch', () => {
    expect(branchNamesPhrase([])).toBeNull();
  });
});

describe('addBranchBlocker', () => {
  const branches = [
    branch('r1', 'feature-a'),
    branch('r2', 'feature-app', { prNumber: 7 }),
    branch('r3', 'feature-g', { prNumber: 9 }),
  ];

  it('lets a name the repository does not have in the project through', () => {
    expect(addBranchBlocker({ branchName: 'feature-b' }, widgets, repos, branches)).toBeNull();
  });

  it('refuses a name the repo row already has', () => {
    expect(addBranchBlocker({ branchName: ' feature-a ' }, widgets, repos, branches)).toBe(
      "This project already has the branch 'feature-a' of acme/widgets."
    );
  });

  it('refuses a name another subpath of the same repository has', () => {
    expect(addBranchBlocker({ branchName: 'feature-app' }, widgets, repos, branches)).toContain(
      "'feature-app'"
    );
  });

  it('refuses a pull request the repository already has under another name', () => {
    expect(addBranchBlocker({ branchName: 'renamed', prNumber: 7 }, widgets, repos, branches)).toBe(
      "This project already has pull request #7 of acme/widgets, as the branch 'feature-app'."
    );
  });

  it("ignores another repository's branch names and pull requests", () => {
    expect(addBranchBlocker({ branchName: 'feature-g' }, widgets, repos, branches)).toBeNull();
    expect(
      addBranchBlocker({ branchName: 'other', prNumber: 9 }, widgets, repos, branches)
    ).toBeNull();
  });
});

describe('reposWithSeveralBranches', () => {
  it('is empty while every repo row has one branch', () => {
    expect(reposWithSeveralBranches([branch('r1', 'a'), branch('r2', 'b')]).size).toBe(0);
  });

  it('holds the rows with more than one branch, and ignores branches with no row', () => {
    const several = reposWithSeveralBranches([
      branch('r1', 'a'),
      branch('r2', 'b'),
      branch('r1', 'c'),
      branch(null, 'd'),
      branch(null, 'e'),
    ]);
    expect([...several]).toEqual(['r1']);
  });
});
