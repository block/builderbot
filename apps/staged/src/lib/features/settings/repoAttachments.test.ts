import { describe, expect, it } from 'vitest';
import {
  attachmentLabel,
  repoAttachmentsByContext,
  reposWithContext,
  type ProjectAttachments,
} from './repoAttachments';

function context(id: string, githubRepo: string, subpath: string | null = null) {
  return { id, githubRepo, subpath };
}

function repo(id: string, githubRepo: string, subpath: string | null = null) {
  return { id, githubRepo, subpath };
}

function branch(projectRepoId: string | null, branchName: string, createdAt: number) {
  return { projectRepoId, branchName, createdAt };
}

describe('repoAttachmentsByContext', () => {
  it('lists every branch a project has on the repo, oldest first', () => {
    const projects: ProjectAttachments[] = [
      {
        project: { id: 'p1', name: 'Fix login' },
        repos: [repo('r1', 'acme/widgets'), repo('r2', 'acme/gadgets')],
        // Listed newest first, as the app lists them.
        branches: [
          branch('r1', 'fix-login-part-2', 300),
          branch('r2', 'fix-gadgets', 200),
          branch('r1', 'fix-login', 100),
        ],
      },
    ];

    const byContext = repoAttachmentsByContext([context('c1', 'acme/widgets')], projects);

    expect(byContext).toEqual({
      c1: [
        {
          projectId: 'p1',
          projectName: 'Fix login',
          projectRepoId: 'r1',
          branchNames: ['fix-login', 'fix-login-part-2'],
        },
      ],
    });
    expect(byContext.c1.map(attachmentLabel)).toEqual(['Fix login (fix-login, fix-login-part-2)']);
  });

  it('labels a repo with one branch as before', () => {
    const byContext = repoAttachmentsByContext(
      [context('c1', 'acme/widgets')],
      [
        {
          project: { id: 'p1', name: 'Fix login' },
          repos: [repo('r1', 'acme/widgets')],
          branches: [branch('r1', 'fix-login', 100)],
        },
      ]
    );

    expect(byContext.c1.map(attachmentLabel)).toEqual(['Fix login (fix-login)']);
  });

  it('keeps one repo under two subpaths apart, each with its own branches', () => {
    const byContext = repoAttachmentsByContext(
      [context('root', 'acme/mono'), context('web', 'acme/mono', 'apps/web')],
      [
        {
          project: { id: 'p1', name: 'Checkout' },
          repos: [repo('r1', 'acme/mono'), repo('r2', 'acme/mono', 'apps/web')],
          branches: [branch('r1', 'checkout', 100), branch('r2', 'checkout-web', 200)],
        },
      ]
    );

    expect(byContext.root.map(attachmentLabel)).toEqual(['Checkout (checkout)']);
    expect(byContext.web.map(attachmentLabel)).toEqual(['Checkout (checkout-web)']);
  });

  it('gives each project its own attachment', () => {
    const byContext = repoAttachmentsByContext(
      [context('c1', 'acme/widgets')],
      [
        {
          project: { id: 'p1', name: 'Fix login' },
          repos: [repo('r1', 'acme/widgets')],
          branches: [branch('r1', 'fix-login', 100)],
        },
        {
          project: { id: 'p2', name: 'Dark mode' },
          repos: [repo('r9', 'acme/widgets')],
          branches: [branch('r9', 'dark-mode', 50)],
        },
      ]
    );

    expect(byContext.c1.map((a) => [a.projectId, a.projectRepoId])).toEqual([
      ['p1', 'r1'],
      ['p2', 'r9'],
    ]);
  });

  it('names the project alone for a repo whose branches are gone', () => {
    const byContext = repoAttachmentsByContext(
      [context('c1', 'acme/widgets')],
      [
        {
          project: { id: 'p1', name: 'Fix login' },
          repos: [repo('r1', 'acme/widgets')],
          // A branch with no repo link belongs to no attachment.
          branches: [branch(null, 'legacy', 100)],
        },
      ]
    );

    expect(byContext.c1).toHaveLength(1);
    expect(byContext.c1[0].branchNames).toEqual([]);
    expect(attachmentLabel(byContext.c1[0])).toBe('Fix login');
  });

  it('has an empty entry for a context no project is attached to', () => {
    const byContext = repoAttachmentsByContext(
      [context('c1', 'acme/widgets'), context('c2', 'acme/gadgets')],
      [
        {
          project: { id: 'p1', name: 'Fix login' },
          repos: [repo('r1', 'acme/widgets')],
          branches: [],
        },
      ]
    );

    expect(byContext.c2).toEqual([]);
    expect(repoAttachmentsByContext([context('c1', 'acme/widgets')], [])).toEqual({ c1: [] });
  });
});

describe('reposWithContext', () => {
  it('keeps the repos an action context exists for, by repo and subpath', () => {
    const repos = [
      repo('r1', 'acme/widgets'),
      repo('r2', 'acme/mono', 'apps/web'),
      repo('r3', 'acme/mono'),
      repo('r4', 'acme/other'),
    ];

    const kept = reposWithContext(
      [context('c1', 'acme/widgets'), context('c2', 'acme/mono', 'apps/web')],
      repos
    );

    expect(kept.map((r) => r.id)).toEqual(['r1', 'r2']);
  });
});
