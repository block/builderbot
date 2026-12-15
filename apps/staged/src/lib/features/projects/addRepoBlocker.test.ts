import { describe, expect, it } from 'vitest';
import type { Branch, BranchGitState, Project } from '../../types';
import { addRepoBlocker, newBranchOnTopBlocker, unpushedParentBlocker } from './addRepoBlocker';

const remote = { id: 'project-1', location: 'remote' } as Project;
const local = { id: 'project-1', location: 'local' } as Project;

function remoteBranch(workspaceStatus: Branch['workspaceStatus']): Branch {
  return {
    id: `branch-${workspaceStatus}`,
    branchType: 'remote',
    workspaceName: 'stg-project',
    workspaceStatus,
  } as Branch;
}

describe('addRepoBlocker', () => {
  it('never blocks a local project', () => {
    expect(addRepoBlocker(local, [])).toBeNull();
  });

  it('lets a remote project with no workspace yet add the repo that provisions it', () => {
    expect(addRepoBlocker(remote, [])).toBeNull();
  });

  it('ignores a remote branch with a blank workspace name, like the backend', () => {
    const blank = { ...remoteBranch(null), workspaceName: '  ' };
    expect(addRepoBlocker(remote, [blank])).toBeNull();
  });

  it('lets a repo join a running workspace', () => {
    expect(addRepoBlocker(remote, [remoteBranch('running')])).toBeNull();
  });

  it('holds a second repo while the first one provisions the workspace', () => {
    expect(addRepoBlocker(remote, [remoteBranch('starting')])).toBe(
      'Workspace is provisioning. Wait until it is running, then add another repo.'
    );
  });

  it('holds a repo until a stopped, suspended or failed workspace is running', () => {
    for (const status of ['stopped', 'suspended', 'error'] as const) {
      expect(addRepoBlocker(remote, [remoteBranch(status)])).toBe(
        'Workspace must be running before adding another repo.'
      );
    }
  });
});

// A new branch on top of a project branch starts from that branch on
// origin. When the app finds commits on the parent that origin lacks, the
// card says which, why it matters and what to do, before any form opens.
describe('unpushedParentBlocker', () => {
  const parent = { branchName: 'feat-a' };

  function upstream(
    overrides: Partial<BranchGitState['upstream']>
  ): Pick<BranchGitState, 'upstream'> {
    return {
      upstream: {
        ref: 'origin/feat-a',
        exists: true,
        sha: 'abc',
        relation: 'localAhead',
        ahead: 0,
        behind: 0,
        mergeBaseSha: null,
        behindBase: 0,
        ...overrides,
      },
    };
  }

  it('counts the commits origin lacks and says the child would start without them', () => {
    expect(unpushedParentBlocker(parent, upstream({ ahead: 2 }))).toEqual({
      reason:
        "'feat-a' has 2 commits that are not on origin. A branch on top of it starts from origin/feat-a, without them, so push it first.",
      canPush: true,
    });
    expect(unpushedParentBlocker(parent, upstream({ ahead: 1 })).reason).toBe(
      "'feat-a' has 1 commit that is not on origin. A branch on top of it starts from origin/feat-a, without them, so push it first."
    );
  });

  it('says a parent that was never pushed is not on origin yet', () => {
    for (const state of [
      upstream({ exists: false, sha: null, relation: 'missing' }),
      upstream({ exists: false, relation: 'localAhead', ahead: 3 }),
    ]) {
      expect(unpushedParentBlocker(parent, state)).toEqual({
        reason:
          "'feat-a' is not on origin yet. A branch on top of it starts from origin/feat-a, so push it first.",
        canPush: true,
      });
    }
  });

  it('offers no push for a parent that has diverged, which a push would not fix', () => {
    expect(
      unpushedParentBlocker(parent, upstream({ relation: 'diverged', ahead: 2, behind: 1 }))
    ).toEqual({
      reason:
        "'feat-a' has diverged from origin/feat-a: 2 commits here are not on origin, and origin has 1 commit this branch lacks. Force-push or reset it from its card, then add the branch on top.",
      canPush: false,
    });
  });

  it('names the branch on origin a de-duplicated parent pushes to', () => {
    const blocker = unpushedParentBlocker(
      { branchName: 'feat-a-2' },
      upstream({ ref: 'origin/feat-a', ahead: 1 })
    );
    expect(blocker.reason).toBe(
      "'feat-a-2' has 1 commit that is not on origin. A branch on top of it starts from origin/feat-a, without them, so push it first."
    );
  });

  // Whether the parent is unpushed is the app's answer. The card's git
  // state only words it, and may be older than that answer or not loaded.
  it('still explains itself when the git state is missing or looks in sync', () => {
    const generic = {
      reason:
        "'feat-a' has commits that are not on origin. A branch on top of it starts from origin/feat-a, without them, so push it first.",
      canPush: true,
    };
    expect(unpushedParentBlocker(parent, null)).toEqual(generic);
    expect(unpushedParentBlocker(parent, undefined)).toEqual(generic);
    expect(unpushedParentBlocker(parent, upstream({ relation: 'inSync' }))).toEqual(generic);
    expect(unpushedParentBlocker(parent, upstream({ relation: 'originAhead', behind: 2 }))).toEqual(
      generic
    );
  });
});

describe('newBranchOnTopBlocker', () => {
  const plain = { headRepo: null, prNumber: null, prState: null };

  it('lets a branch of the repository itself take a branch on top', () => {
    expect(newBranchOnTopBlocker(plain, 'acme/widgets')).toBeNull();
    expect(
      newBranchOnTopBlocker({ ...plain, prNumber: 7, prState: 'OPEN' }, 'acme/widgets')
    ).toBeNull();
    // A head repo that is the repository itself, in another case, is no fork.
    expect(
      newBranchOnTopBlocker({ ...plain, headRepo: 'Acme/Widgets' }, 'acme/widgets')
    ).toBeNull();
    // A closed pull request leaves its branch where it was.
    expect(
      newBranchOnTopBlocker({ ...plain, prNumber: 7, prState: 'CLOSED' }, 'acme/widgets')
    ).toBeNull();
  });

  it('refuses a pull request from a fork, which has no branch on origin', () => {
    expect(
      newBranchOnTopBlocker(
        { headRepo: 'someone/widgets', prNumber: 7, prState: 'OPEN' },
        'acme/widgets'
      )
    ).toBe(
      "This branch's pull request comes from the fork someone/widgets, so it has no branch on origin for another branch to be based on."
    );
  });

  it('refuses a merged pull request and points at the branch it was merged into', () => {
    expect(
      newBranchOnTopBlocker({ ...plain, prNumber: 12, prState: 'MERGED' }, 'acme/widgets')
    ).toBe('Pull request #12 is merged. Add the new branch on the branch it was merged into.');
  });
});
