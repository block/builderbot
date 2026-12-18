// projectAdds.ts — the two adds the project view makes from a repo picker's
// selection: a repository the project lacks, and another branch of one it
// has. Kept out of ProjectHome so both run the same steps after the write.

import { toast } from 'svelte-sonner';
import * as commands from '../../api/commands';
import { projectsDataStore } from '../../stores/projectsData.svelte';
import type { RepoSelection } from '../../shared/githubUrl';

/**
 * Attach the selected repository to the project, with its first branch.
 * A failure is reported in a toast and not thrown.
 */
export function addRepoToProject(projectId: string, selection: RepoSelection): Promise<void> {
  return runAdd(projectId, selection, 'Unable to add repository', () =>
    commands.addProjectRepo(
      projectId,
      selection.nameWithOwner,
      selection.branchName,
      selection.subpath,
      undefined,
      selection.prNumber,
      selection.defaultBranch ?? undefined,
      selection.headRepo ?? undefined
    )
  );
}

/**
 * Add the selected branch to a repository the project already has, on the
 * repo row `projectRepoId`. The selection's repository and subpath are that
 * row's, so only its branch, pull request and base are sent. A failure is
 * reported in a toast and not thrown.
 */
export function addBranchToProject(
  projectId: string,
  projectRepoId: string,
  selection: RepoSelection
): Promise<void> {
  return runAdd(projectId, selection, 'Unable to add branch', () =>
    commands.addProjectBranch(
      projectId,
      projectRepoId,
      selection.branchName ?? '',
      selection.prNumber,
      selection.defaultBranch ?? undefined,
      selection.headRepo ?? undefined
    )
  );
}

/**
 * The write, then what follows either add: the pull request's description as
 * a project note, and the project's lists read again.
 */
async function runAdd(
  projectId: string,
  selection: RepoSelection,
  failureTitle: string,
  write: () => Promise<unknown>
): Promise<void> {
  try {
    await write();
    if (selection.prNumber != null && selection.prTitle) {
      const noteTitle = `PR #${selection.prNumber}: ${selection.prTitle}`;
      await commands.createProjectNote(projectId, noteTitle, selection.prBody ?? '');
    }
    await projectsDataStore.refreshProject(projectId);
  } catch (e) {
    console.error(`${failureTitle}:`, e);
    const message = e instanceof Error ? e.message : String(e);
    toast.error(failureTitle, {
      description: message,
      duration: Infinity,
    });
  }
}
