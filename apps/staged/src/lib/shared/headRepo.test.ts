import { describe, expect, it } from 'vitest';
import { branchRepoLabel, repoHeadRepo } from './headRepo';

const REPO = { id: 'r1', githubRepo: 'acme/widgets', subpath: 'apps/web' };

const branch = (projectRepoId: string | null, headRepo: string | null) => ({
  projectRepoId,
  headRepo,
});

describe('branchRepoLabel', () => {
  it("labels the repo with the branch's own fork", () => {
    expect(branchRepoLabel(REPO, { headRepo: 'forker/widgets' })).toEqual({
      githubRepo: 'acme/widgets',
      subpath: 'apps/web',
      headRepo: 'forker/widgets',
    });
    expect(branchRepoLabel(REPO, { headRepo: null })?.headRepo).toBeNull();
  });

  it('has no label for a branch with no repo', () => {
    expect(branchRepoLabel(null, { headRepo: 'forker/widgets' })).toBeNull();
  });
});

describe('repoHeadRepo', () => {
  it("is the fork of the repo's one branch", () => {
    expect(repoHeadRepo(REPO, [branch('r1', 'forker/widgets')])).toBe('forker/widgets');
    expect(repoHeadRepo(REPO, [branch('r1', null)])).toBeNull();
  });

  it('ignores branches of other repos and branches with none', () => {
    const branches = [branch('r2', 'other/fork'), branch(null, 'stray/fork'), branch('r1', null)];
    expect(repoHeadRepo(REPO, branches)).toBeNull();
  });

  it('names the fork only when every branch of the repo is headed in it', () => {
    const fork = branch('r1', 'forker/widgets');
    expect(repoHeadRepo(REPO, [fork, { ...fork }])).toBe('forker/widgets');
    // A fork pull request beside a branch created here: the repo is itself.
    expect(repoHeadRepo(REPO, [fork, branch('r1', null)])).toBeNull();
    expect(repoHeadRepo(REPO, [branch('r1', null), fork])).toBeNull();
    expect(repoHeadRepo(REPO, [fork, branch('r1', 'someone/else')])).toBeNull();
  });

  it('knows no fork before the branches load', () => {
    expect(repoHeadRepo(REPO, undefined)).toBeNull();
    expect(repoHeadRepo(REPO, [])).toBeNull();
  });
});
