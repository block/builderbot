/**
 * Which projects a repo is attached to, for the Actions settings panel.
 *
 * A project holds a repo once per subpath and can have several branches on
 * it, so an attachment names every branch on the repo. The repo row carries
 * no branch name of its own.
 */
import type { ActionContext } from '../../api/commands';
import type { Branch, Project, ProjectRepo } from '../../types';

export interface RepoAttachment {
  projectId: string;
  projectName: string;
  projectRepoId: string;
  /** The names of the project's branches on the repo, oldest first. */
  branchNames: string[];
}

/** One project with the repos attached to it and its branches. */
export interface ProjectAttachments {
  project: Pick<Project, 'id' | 'name'>;
  repos: Array<Pick<ProjectRepo, 'id' | 'githubRepo' | 'subpath'>>;
  branches: Array<Pick<Branch, 'projectRepoId' | 'branchName' | 'createdAt'>>;
}

export function repoKey(githubRepo: string, subpath: string | null | undefined): string {
  return `${githubRepo}::${subpath ?? ''}`;
}

/** The repos among `repos` that an action context exists for. */
export function reposWithContext<R extends Pick<ProjectRepo, 'githubRepo' | 'subpath'>>(
  contexts: Array<Pick<ActionContext, 'githubRepo' | 'subpath'>>,
  repos: R[]
): R[] {
  const keys = new Set(contexts.map((context) => repoKey(context.githubRepo, context.subpath)));
  return repos.filter((repo) => keys.has(repoKey(repo.githubRepo, repo.subpath)));
}

/**
 * Each action context's attachments, keyed by context id. Every context has
 * an entry, empty when no project has its repo.
 */
export function repoAttachmentsByContext(
  contexts: Array<Pick<ActionContext, 'id' | 'githubRepo' | 'subpath'>>,
  projects: ProjectAttachments[]
): Record<string, RepoAttachment[]> {
  const byContext: Record<string, RepoAttachment[]> = Object.fromEntries(
    contexts.map((context) => [context.id, [] as RepoAttachment[]])
  );
  const contextIdByRepo = new Map(
    contexts.map((context) => [repoKey(context.githubRepo, context.subpath), context.id])
  );

  for (const { project, repos, branches } of projects) {
    for (const repo of repos) {
      const contextId = contextIdByRepo.get(repoKey(repo.githubRepo, repo.subpath));
      if (!contextId) continue;
      byContext[contextId].push({
        projectId: project.id,
        projectName: project.name,
        projectRepoId: repo.id,
        branchNames: branches
          .filter((branch) => branch.projectRepoId === repo.id)
          .sort((a, b) => a.createdAt - b.createdAt)
          .map((branch) => branch.branchName),
      });
    }
  }
  return byContext;
}

/** An attachment as its chip reads: the project, then its branches on the repo. */
export function attachmentLabel(attachment: RepoAttachment): string {
  if (attachment.branchNames.length === 0) return attachment.projectName;
  return `${attachment.projectName} (${attachment.branchNames.join(', ')})`;
}
