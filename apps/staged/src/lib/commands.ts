/**
 * Typed invoke wrappers for Tauri commands.
 *
 * One function per command. Each returns a typed promise.
 */

import { invokeCommand, isTauri } from './transport';
import type { ActionType, ProjectAction } from './features/actions/actions';
import type { ProjectOpenAnswer } from './features/layout/navigation.svelte';
import {
  cachedCommand,
  cachedInvoke,
  invalidateCacheByCommand,
  invalidateCache,
  CACHE_SCHEMA_VERSION,
  type SwrResult,
  readCachedEntries,
} from './cache';
import { readSnapshot, writeSnapshot, clearSnapshot, SNAPSHOT_KEYS } from './shared/webSnapshot';
import { SendOrder } from './shared/sendOrder';
import type {
  AcpConfigSelection,
  ActiveSessionInfo,
  AttachmentThumbnail,
  Branch,
  BranchNote,
  BranchPipelineResponse,
  BranchRef,
  BranchSessionLaunchContext,
  BranchSessionResponse,
  BranchSessionType,
  BranchTimeline,
  ChildSessionInfo,
  Comment,
  CommitMode,
  ControlAuthorizationRequest,
  ControlGrantSummary,
  DeferredPushResponse,
  DiffFilesResponse,
  File,
  FileDiff,
  GitHubRepo,
  Image,
  ImageDimensions,
  Issue,
  LaunchRecovery,
  LinkedBranchPr,
  PollWorkspaceResult,
  PrDetectionResult,
  Project,
  ProjectOpenRequest,
  ProjectRepo,
  ProjectTransferDirection,
  ProjectTransferPreflight,
  ProjectTransferProgress,
  ProjectTransferResult,
  PrStatus,
  PullRequest,
  QueuedSessionMessage,
  RecentRepo,
  RestackChildrenPlan,
  RestackChildrenResponse,
  Review,
  Session,
  SessionBackgroundHoldSnapshot,
  SessionLiveDelivery,
  SessionMessage,
  SessionMessageDelivery,
  SessionPoll,
  SessionPollRequest,
  SessionReconcileEvent,
  SessionWakeup,
  StagedctlLinkOutcome,
  StagedctlShownLink,
  StoreIncompatibility,
  SuggestedRepo,
  ToolCallBody,
  WorkspaceInfo,
  DeleteTagGroupMode,
  NewTag,
  Tag,
  TagColor,
  TagGroup,
  TagState,
} from './types';

export type DiffScope = 'branch' | 'commit' | 'worktree';

/**
 * How long an ordered write waits, over HTTP, for the one sent before it for
 * the same key. The ordered writes are single store writes that take
 * milliseconds, and `delete_note`, which can take a few seconds. Well past
 * those, so only a request that has hung is given up on, and it is only
 * given up waiting for: the request itself is left to finish. The writes
 * queued behind it are then sent one after another as before, not all at
 * once.
 */
export const WEB_WRITE_ORDER_MAX_WAIT_MS = 30_000;

/**
 * Keeps the writes the frontend sends without awaiting in the order it sent
 * them. `update_note`, `create_note`, `set_note_read`,
 * `mark_session_chat_read` and `queue_session_message` were synchronous
 * commands, which ran one at a time in arrival order; they now run on the
 * backend's thread pool, like every command over HTTP, where two in flight
 * land in either order. Each wrapper sends through here under the key of
 * what it writes to, so a write waits for the one sent before it for the same
 * note, branch or session and for nothing else. `delete_note` shares its
 * note's key, so it cannot overtake a write sent before it.
 *
 * The rest of the synchronous writes followed them onto the pool. The ones a
 * call site can have two of in flight, or sends without awaiting, are ordered
 * the same way: a repo badge's saves and its delete (`repo-badge:`), pinned
 * repo reorders (`pinned-repos`), a project note's read marks and its delete
 * (`project-note:`), every tag write (`tags`), and a project's renames
 * (`project:`).
 *
 * Only these wrappers are ordered. A command sent through another wrapper
 * while one of these is in flight is not held back for it.
 *
 * Under Tauri a write waits for the one ahead of it however long that takes.
 * Over HTTP it waits at most {@link WEB_WRITE_ORDER_MAX_WAIT_MS}: a request
 * on a dropped connection can stay pending until the page is reloaded, and
 * would otherwise stop every later write for its key (every tag write, for
 * `tags`). See {@link SendOrder}.
 */
const writeOrder = new SendOrder(isTauri ? {} : { maxWaitMs: WEB_WRITE_ORDER_MAX_WAIT_MS });

/** A branch note's saves and read marks share one order. */
function noteWriteKey(noteId: string): string {
  return `note:${noteId}`;
}

export interface WorktreeChangesPreview {
  revertPaths: string[];
  removePaths: string[];
  conflictedPaths: string[];
}

// =============================================================================
// Store status
// =============================================================================

/** Returns null if the store is ready, or version info if a reset is needed. */
export function getStoreStatus(): Promise<StoreIncompatibility | null> {
  return invokeCommand('get_store_status');
}

/** Delete the old database and create a fresh store. Called after user confirms. */
export function confirmResetStore(): Promise<void> {
  return invokeCommand('confirm_reset_store');
}

// =============================================================================
// App lifecycle
// =============================================================================

/**
 * Quit Staged, through the same gate as `Cmd+Q` — the backend raises a native
 * confirmation alert when sessions are still running, and owns the answer.
 * Closing the window only hides it, so UI that means "end the app" (the
 * store-incompatibility screens) needs this.
 *
 * Desktop only: the command is not in the web-mode dispatch table, so a browser
 * client cannot quit the host.
 */
export function quitApp(): Promise<void> {
  return invokeCommand('quit_app');
}

/**
 * The sessions the last quit interrupted, offered until answered: a reload
 * before the answer sees the same set; after `resumeInterruptedSessions` it
 * is `null`. Desktop only — the web-mode dispatch table refuses it, so a
 * browser client never takes the set.
 */
export function getInterruptedSessions(): Promise<LaunchRecovery | null> {
  return invokeCommand('get_interrupted_sessions');
}

/**
 * Record the launch offer as handled and restart `sessionIds` in the
 * background (repo sessions first, then project sessions). An empty list is
 * a dismissal: the marker is recorded and nothing restarts. Progress arrives
 * as `session-status-changed` events.
 */
export function resumeInterruptedSessions(sessionIds: string[]): Promise<void> {
  return invokeCommand('resume_interrupted_sessions', { sessionIds });
}

// =============================================================================
// Connected apps (stagedctl grants)
// =============================================================================

/**
 * The `stagedctl connect` requests awaiting an answer, oldest first. Taken
 * once the `control-authorization-requested` listener is live so a request
 * that arrived before the window loaded is still offered. Desktop only.
 */
export function listPendingControlAuthorizations(): Promise<ControlAuthorizationRequest[]> {
  return invokeCommand('list_pending_control_authorizations');
}

/**
 * Answer a `stagedctl connect` request. Approving stores a thirty-day grant
 * and hands the waiting CLI its credential; denying tells it
 * `authorization_denied`. Dismissing the dialog denies.
 */
export function answerControlAuthorization(requestId: string, approve: boolean): Promise<void> {
  return invokeCommand('answer_control_authorization', { requestId, approve });
}

/** Every approved client that has not been revoked, newest first. Desktop only. */
export function listControlGrants(): Promise<ControlGrantSummary[]> {
  return invokeCommand('list_control_grants');
}

/**
 * Revoke a connected app: its live credentials stop working at once and its
 * next reconnect is refused. The backend emits `control-grants-changed`.
 */
export function revokeControlGrant(grantId: string): Promise<void> {
  return invokeCommand('revoke_control_grant', { grantId });
}

/**
 * The request to show a project that this window has yet to answer: none, or
 * one. Taken once the `project-open-requested` listener is live, so a request
 * parked before the window loaded is still acted on, and again right before
 * the window navigates for a request, to see that its caller has not timed out
 * or been superseded meanwhile. Desktop only.
 */
export function listPendingProjectOpens(): Promise<ProjectOpenRequest[]> {
  return invokeCommand('list_pending_project_opens');
}

/**
 * Tell the waiting `stagedctl project open` what this window did with request
 * `requestId`. Rejects when the request is no longer this window's to answer:
 * a newer one superseded it, or its caller stopped waiting.
 */
export function answerProjectOpen(requestId: string, outcome: ProjectOpenAnswer): Promise<void> {
  return invokeCommand('answer_project_open', { requestId, outcome });
}

/**
 * Link the app's bundled `stagedctl` into `/usr/local/bin`, or into
 * `~/.local/bin` when that cannot be written, so a terminal can run it.
 * Desktop only.
 *
 * Nothing already at the path is overwritten: a `conflict` outcome says what
 * is there. Pass that conflict's `link` and `target` back as `replace` once
 * the user has seen them and asked for the link to be replaced. Rejects with
 * a sentence for the user when nothing could be linked, for one when Staged
 * is running from a location a link should not point at.
 */
export function linkStagedctlOnPath(replace?: StagedctlShownLink): Promise<StagedctlLinkOutcome> {
  return invokeCommand('link_stagedctl_on_path', { replace: replace ?? null });
}

// =============================================================================
// Projects
// =============================================================================

export interface ForceRefreshOptions {
  force?: boolean;
}

export async function listProjects(
  options: ForceRefreshOptions = {}
): Promise<SwrResult<Project[]>> {
  const result = await cachedCommand<Project[]>('list_projects', undefined, {
    ttl: 5 * 60_000,
    bypassRead: options.force,
  });
  return observeListResult(result, noteProjects);
}

/**
 * Pass a list through `observe` as it lands — the immediate value and, when
 * there is one, the revalidated value — so persisted-timeline bookkeeping
 * sees every branch and project list the app receives without the callers
 * having to know about it.
 */
function observeListResult<T>(result: SwrResult<T>, observe: (value: T) => void): SwrResult<T> {
  observe(result.data);
  return {
    data: result.data,
    revalidating: result.revalidating
      ? result.revalidating.then((fresh) => {
          observe(fresh);
          return fresh;
        })
      : null,
  };
}

export async function createProject(
  name: string,
  location: 'local' | 'remote',
  githubRepo?: string,
  subpath?: string,
  branchName?: string,
  prNumber?: number,
  defaultBranch?: string,
  headRepo?: string
): Promise<Project> {
  const project = await invokeCommand<Project>('create_project', {
    name,
    location,
    githubRepo: githubRepo ?? null,
    subpath,
    branchName: branchName ?? null,
    prNumber: prNumber ?? null,
    defaultBranch: defaultBranch ?? null,
    headRepo: headRepo ?? null,
  });
  await invalidateCacheByCommand('list_projects');
  return project;
}

/**
 * Sent behind the project's rename before it (see {@link writeOrder}): each
 * rename carries the whole name, and the last one to land stays. The inline
 * editor sends one at a time, but only while it stays mounted. Leaving the
 * project and coming back while a rename is still out mounts a fresh editor,
 * which can send a second.
 */
export async function renameProject(projectId: string, name: string): Promise<Project> {
  const project = await writeOrder.run(`project:${projectId}`, () =>
    invokeCommand<Project>('rename_project', { projectId, name })
  );
  await invalidateCacheByCommand('list_projects');
  return project;
}

export async function deleteProject(id: string): Promise<void> {
  await invokeCommand('delete_project', { id });
  await Promise.all([
    invalidateCacheByCommand('list_projects'),
    invalidateCacheByCommand('list_branches_for_project'),
    invalidateCacheByCommand('list_project_repos'),
  ]);
}

export function listProjectRepos(
  projectId: string,
  options: ForceRefreshOptions = {}
): Promise<SwrResult<ProjectRepo[]>> {
  return cachedCommand(
    'list_project_repos',
    { projectId },
    {
      ttl: 10 * 60_000,
      bypassRead: options.force,
    }
  );
}

/**
 * Every project's repo list in one reply, keyed by project id: what
 * {@link listProjectRepos} returns for each project. For hydrating many
 * projects at once, where one reply per project means one pass over every
 * mounted card per project. A project the backend did not hold, or could
 * not read, is absent.
 *
 * Cached on the web like the per-project list, under one argless key. An
 * invalidation of one project's repo list takes that project out of the
 * cached reply and keeps the rest, so a cached reply can also lack a project
 * the backend holds; a wider invalidation drops it (see
 * `ALL_PROJECTS_COMMAND` in cache.ts). Either way the caller settles a
 * project the reply lacks from another read (see projectsData's bulk
 * hydration).
 */
export function listProjectReposByProject(
  options: ForceRefreshOptions = {}
): Promise<SwrResult<Record<string, ProjectRepo[]>>> {
  return cachedCommand('list_project_repos_by_project', undefined, {
    ttl: 10 * 60_000,
    bypassRead: options.force,
  });
}

export function listRecentRepos(limit?: number): Promise<RecentRepo[]> {
  return invokeCommand('list_recent_repos', { limit: limit ?? 10 });
}

export async function addProjectRepo(
  projectId: string,
  githubRepo: string,
  branchName?: string,
  subpath?: string,
  setAsPrimary?: boolean,
  prNumber?: number,
  defaultBranch?: string,
  headRepo?: string
): Promise<ProjectRepo> {
  const repo = await invokeCommand<ProjectRepo>('add_project_repo', {
    projectId,
    githubRepo,
    branchName: branchName ?? null,
    subpath: subpath ?? null,
    setAsPrimary: setAsPrimary ?? null,
    prNumber: prNumber ?? null,
    defaultBranch: defaultBranch ?? null,
    headRepo: headRepo ?? null,
  });
  await invalidateCache('list_project_repos', { projectId });
  return repo;
}

/**
 * Add another branch to a repository the project already has. The app writes
 * the branch on the repo row and starts its setup (the worktree, then the
 * repo's prerun actions) in the background, so the branch comes back with no
 * worktree path yet.
 *
 * `defaultBranch` is the branch the new one starts from, named as
 * `addProjectRepo` names it: a branch on origin or a pull request's base.
 * Left out, the app uses the repository's default branch.
 *
 * Refused for a remote project, whose workspace has one checkout per
 * repository, and for a branch or pull request the repository already has in
 * the project.
 */
export async function addProjectBranch(
  projectId: string,
  projectRepoId: string,
  branchName: string,
  prNumber?: number,
  defaultBranch?: string,
  headRepo?: string
): Promise<Branch> {
  const branch = await invokeCommand<Branch>('add_project_branch', {
    projectId,
    projectRepoId,
    branchName,
    prNumber: prNumber ?? null,
    defaultBranch: defaultBranch ?? null,
    headRepo: headRepo ?? null,
  });
  await invalidateCache('list_branches_for_project', { projectId });
  return branch;
}

export async function removeProjectRepo(projectId: string, projectRepoId: string): Promise<void> {
  await invokeCommand('remove_project_repo', { projectId, projectRepoId });
  await invalidateCache('list_project_repos', { projectId });
}

export async function setPrimaryProjectRepo(
  projectId: string,
  projectRepoId: string
): Promise<void> {
  await invokeCommand('set_primary_project_repo', { projectId, projectRepoId });
  await invalidateCache('list_project_repos', { projectId });
}

export function getSuggestedRepos(projectId: string, limit?: number): Promise<SuggestedRepo[]> {
  return invokeCommand('get_suggested_repos', { projectId, limit: limit ?? null });
}

/** List the authenticated user's GitHub organization memberships. */
export function listGithubOrgs(): Promise<string[]> {
  return invokeCommand('list_github_orgs');
}

/** List GitHub repositories for the authenticated user or a specific owner. */
export function listGithubRepos(owner?: string): Promise<GitHubRepo[]> {
  return invokeCommand('list_github_repos', { owner: owner ?? null });
}

/** List repositories the authenticated user has recently pushed to.
 *  Returns repos across all orgs, sorted by most recently pushed. */
export function listUserRepos(limit?: number): Promise<GitHubRepo[]> {
  return invokeCommand('list_user_repos', { limit: limit ?? null });
}

/** Fetch a single GitHub repository by owner/repo.
 *  Returns null if the repo doesn't exist or user lacks access. */
export function getGithubRepo(owner: string, repo: string): Promise<GitHubRepo | null> {
  return invokeCommand('get_github_repo', { owner, repo });
}

/** Search GitHub repositories for the authenticated user or a specific owner. */
export function searchGithubRepos(query: string, owner?: string): Promise<GitHubRepo[]> {
  return invokeCommand('search_github_repos', { query, owner: owner ?? null });
}

/** Check if a repository is likely a monorepo by counting modules in MODULES.yaml.
 *  Returns the module count (0 if file doesn't exist). */
export function checkMonorepoModules(githubRepo: string): Promise<number> {
  return invokeCommand('check_monorepo_modules', { githubRepo });
}

/** Validate that a subpath exists as a directory in a GitHub repository. */
export function validateSubpath(githubRepo: string, subpath: string): Promise<void> {
  return invokeCommand('validate_subpath', { githubRepo, subpath });
}

/** List directories at a given path in a GitHub repository. */
export function listRepoDirectories(githubRepo: string, path: string): Promise<string[]> {
  return invokeCommand('list_repo_directories', { githubRepo, path });
}

// =============================================================================
// Project transfer
// =============================================================================

/**
 * What moving a project to its other location (local ↔ Blox) would carry, and
 * what stops it. Read-only.
 */
export function getProjectTransferPreflight(projectId: string): Promise<ProjectTransferPreflight> {
  return invokeCommand('get_project_transfer_preflight', { projectId });
}

/**
 * Start a preflight scan that streams `project-transfer-preflight` events
 * (see ProjectTransferPreflightEvent) under `scanId`, a fresh id the caller
 * picks so it can tell its scan's events from another dialog's. Resolves as
 * soon as the scan is running; listen before calling so no event is missed.
 */
export function startProjectTransferPreflight(projectId: string, scanId: string): Promise<void> {
  return invokeCommand('start_project_transfer_preflight', { projectId, scanId });
}

/** Stop a streaming preflight scan. Resolves whether one was running; a
 *  stopped scan still emits its final event, with `cancelled`. */
export function cancelProjectTransferPreflight(scanId: string): Promise<boolean> {
  return invokeCommand('cancel_project_transfer_preflight', { scanId });
}

/**
 * Move a project to its other location, emitting `project-transfer-progress`
 * as it goes. Resolves once the project has switched; rejects with everything
 * undone. `direction` is the one the preflight showed: a project that has
 * moved since (another window transferred it) is refused, with nothing done
 * (see isTransferStaleError). `includeIgnored` also carries ignored files
 * (`.env`) outside ignored folders; they are backed up either way.
 */
export async function transferProject(
  projectId: string,
  direction: ProjectTransferDirection,
  includeUncommitted: boolean,
  includeIgnored: boolean
): Promise<ProjectTransferResult> {
  const result = await invokeCommand<ProjectTransferResult>('transfer_project', {
    projectId,
    direction,
    includeUncommitted,
    includeIgnored,
  });
  await Promise.all([
    invalidateCacheByCommand('list_projects'),
    invalidateCacheByCommand('list_branches_for_project'),
    invalidateCacheByCommand('list_project_repos'),
  ]);
  return result;
}

/**
 * Ask a running transfer to stop before it switches the project over.
 * Resolves whether one was running.
 */
export function cancelProjectTransfer(projectId: string): Promise<boolean> {
  return invokeCommand('cancel_project_transfer', { projectId });
}

/**
 * Every transfer the backend is running, each at its latest progress: what a
 * window that loads or reconnects mid-transfer shows until the next
 * `project-transfer-progress` event.
 */
export function listTransferringProjects(): Promise<ProjectTransferProgress[]> {
  return invokeCommand('list_transferring_projects');
}

// =============================================================================
// Project notes & sessions
// =============================================================================

export function listProjectNotes(projectId: string): Promise<import('./types').ProjectNote[]> {
  return invokeCommand('list_project_notes', { projectId });
}

/**
 * Every note, project-note and review title across all projects: the index
 * project search matches on beyond names, branches and repos. Titles only, so
 * it is small; projectSearchIndex loads it lazily rather than through the cache.
 */
export function getProjectSearchIndex(): Promise<import('./types').ProjectSearchItem[]> {
  return invokeCommand('get_project_search_index');
}

/**
 * When each project last saw activity, for sorting by "Last updated": the
 * time its most recent top-level session finished. One row per project that
 * has a finished top-level session; a project without one is absent, and the
 * caller falls back to its creation time. Like the search index, it is read
 * uncached and refetched as sessions finish and on the change feed.
 */
export function getProjectActivity(): Promise<import('./types').ProjectActivity[]> {
  return invokeCommand('get_project_activity');
}

export function createProjectNote(
  projectId: string,
  title: string,
  content: string
): Promise<import('./types').ProjectNote> {
  return invokeCommand('create_project_note', { projectId, title, content });
}

/**
 * Fetch a single project note by id (no project filter). The
 * `#project-note:<id>` counterpart of {@link getNote}: used to open a reference
 * that points outside the current project's note list.
 */
export function getProjectNote(
  projectNoteId: string
): Promise<import('./types').ProjectNote | null> {
  return invokeCommand('get_project_note', { projectNoteId });
}

export function getProjectNoteBySession(
  sessionId: string
): Promise<import('./types').ProjectNote | null> {
  return invokeCommand('get_project_note_by_session', { sessionId });
}

/**
 * Sent behind the note's read marks (see {@link writeOrder}), so a mark still
 * in flight cannot land after the delete and fail on the missing note.
 */
export function deleteProjectNote(noteId: string): Promise<void> {
  return writeOrder.run(`project-note:${noteId}`, () =>
    invokeCommand('delete_project_note', { noteId })
  );
}

/**
 * Fetch a single note by id (no branch filter). Used to open a `#note:<id>`
 * hashtag reference from a rendered note body, including child notes that live
 * on other repo branches.
 */
export function getNote(noteId: string): Promise<import('./types').NoteTimelineItem | null> {
  return invokeCommand('get_note', { noteId });
}

/**
 * The title and body a note held before its latest revision, for a branch
 * note or a project note. Null when the note has not been revised since
 * versions were first kept, which includes every note older than that.
 */
export function getNotePreviousVersion(
  noteId: string
): Promise<import('./types').NoteVersion | null> {
  return invokeCommand('get_note_previous_version', { noteId });
}

/**
 * Mark a branch note read or unread, returning the row as it now reads. A
 * write that changes the read state publishes `notes-changed`; marking a read
 * note read, or a note still being written, writes nothing.
 *
 * Sent in order with the note's other writes (see {@link writeOrder}): the
 * timeline's "Mark as unread" is not awaited, and opening the note straight
 * after sends the read mark that must land second.
 */
export function setNoteRead(noteId: string, read: boolean): Promise<BranchNote> {
  return writeOrder.run(noteWriteKey(noteId), () =>
    invokeCommand('set_note_read', { noteId, read })
  );
}

/**
 * The project-note counterpart of {@link setNoteRead}, ordered the same way
 * (see {@link writeOrder}): "Mark as unread" from the row menu is not awaited,
 * and the viewer's own read mark can be sent right behind it.
 */
export function setProjectNoteRead(
  projectNoteId: string,
  read: boolean
): Promise<import('./types').ProjectNote> {
  return writeOrder.run(`project-note:${projectNoteId}`, () =>
    invokeCommand('set_project_note_read', { projectNoteId, read })
  );
}

/**
 * List the child notes aggregated under a given project note. Children are
 * hidden from branch timelines, so this is the dedicated path the project-note
 * view uses to resolve `#note:<id>` references to their titles.
 */
export function listChildNotes(
  parentProjectNoteId: string
): Promise<import('./types').NoteTimelineItem[]> {
  return invokeCommand('list_child_notes', { parentProjectNoteId });
}

export function startProjectSession(
  projectId: string,
  prompt: string,
  provider?: string,
  imageIds?: string[],
  acpConfigSelection?: AcpConfigSelection
): Promise<import('./types').ProjectSessionResponse> {
  return invokeCommand('start_project_session', {
    projectId,
    prompt,
    provider: provider ?? null,
    imageIds: imageIds?.length ? imageIds : null,
    acpConfigSelection: acpConfigSelection ?? null,
  });
}

// =============================================================================
// Branches
// =============================================================================

export async function listBranchesForProject(
  projectId: string,
  options: ForceRefreshOptions = {}
): Promise<SwrResult<Branch[]>> {
  const result = await cachedCommand<Branch[]>(
    'list_branches_for_project',
    { projectId },
    {
      ttl: 2 * 60_000,
      bypassRead: options.force,
    }
  );
  return observeListResult(result, (branches) => noteProjectBranches(projectId, branches));
}

/**
 * Every project's branch list in one reply, keyed by project id: what
 * {@link listBranchesForProject} returns for each project, and observed the
 * same way, so the persisted-timeline bookkeeping sees these lists too. For
 * hydrating many projects at once (see {@link listProjectReposByProject}).
 */
export async function listBranchesByProject(
  options: ForceRefreshOptions = {}
): Promise<SwrResult<Record<string, Branch[]>>> {
  const result = await cachedCommand<Record<string, Branch[]>>(
    'list_branches_by_project',
    undefined,
    {
      ttl: 2 * 60_000,
      bypassRead: options.force,
    }
  );
  return observeListResult(result, noteBranchesByProject);
}

/** Get a single branch by ID. */
export function getBranch(branchId: string): Promise<Branch | null> {
  return invokeCommand('get_branch', { branchId });
}

/** Create a local branch record (DB only — no git worktree yet).
 *  Returns immediately with worktreePath = null.
 *  Call `setupWorktree` separately to create the git worktree. */
export async function createBranch(
  projectId: string,
  branchName: string,
  baseBranch?: string,
  projectRepoId?: string
): Promise<Branch> {
  const branch = await invokeCommand<Branch>('create_branch', {
    projectId,
    branchName,
    baseBranch,
    projectRepoId,
  });
  await invalidateCacheByCommand('list_branches_for_project');
  return branch;
}

/** Create the git worktree for a local branch and record its workdir.
 *  Returns the updated branch with worktreePath populated. */
export function setupWorktree(branchId: string): Promise<Branch> {
  return invokeCommand('setup_worktree', { branchId });
}

/** Like setupWorktree, but also runs prerun actions after the worktree is ready.
 *  Used by the retry path so prerun actions aren't skipped on recovery. */
export function setupWorktreeAndRunPrerun(branchId: string, provider?: string): Promise<Branch> {
  return invokeCommand('setup_worktree_and_run_prerun', { branchId, provider });
}

/** Import a GitHub PR: fetch its head ref, create a local branch + worktree,
 *  and record everything in the DB. Returns the branch with worktreePath
 *  already populated (no separate setupWorktree call needed). */
export function setupWorktreeFromPr(
  projectId: string,
  prNumber: number,
  headRef: string,
  baseRef: string,
  projectRepoId?: string
): Promise<Branch> {
  return invokeCommand('setup_worktree_from_pr', {
    projectId,
    prNumber,
    headRef,
    baseRef,
    projectRepoId,
  });
}

/** Create a remote branch record (does not start the workspace). */
export function createRemoteBranch(
  projectId: string,
  branchName: string,
  workspaceName: string,
  baseBranch?: string,
  projectRepoId?: string
): Promise<Branch> {
  return invokeCommand('create_remote_branch', {
    projectId,
    branchName,
    baseBranch,
    workspaceName,
    projectRepoId,
  });
}

/**
 * Ask the backend to set up a remote branch on its Blox workstation (or to
 * retry one in `error`). Only asks: it resolves once the backend's setup run
 * is under way, the branch's status says how it ends, and a failure's reason
 * arrives as a `workspace-setup-error` event. Rejects only when the request
 * itself could not be made.
 */
export function startWorkspace(branchId: string): Promise<void> {
  return invokeCommand('start_workspace', { branchId });
}

/**
 * Why each remote branch's last setup run failed, by branch id, for a window
 * that missed the `workspace-setup-error` events. Held in memory by the
 * backend, so it is empty after an app restart.
 */
export function getWorkspaceSetupErrors(): Promise<Record<string, string>> {
  return invokeCommand('get_workspace_setup_errors');
}

/** Resume a suspended Blox workspace. Returns IDs of all affected branches. */
export function resumeWorkspace(workspaceName: string): Promise<string[]> {
  return invokeCommand('resume_workspace', { workspaceName });
}

/**
 * Delete one branch. Its siblings on the same project repo stay. The last
 * branch on a repo takes the repo out of the project with it, so the repo
 * lists are dropped as well as the branch lists.
 */
export async function deleteBranch(branchId: string): Promise<void> {
  await invokeCommand('delete_branch', { branchId });
  await Promise.all([
    invalidateCacheByCommand('list_branches_for_project'),
    invalidateCacheByCommand('list_project_repos'),
    invalidateCache('get_branch_timeline', { branchId }),
  ]);
}

export function renameBranch(branchId: string, branchName: string): Promise<Branch> {
  return invokeCommand('rename_branch', { branchId, branchName });
}

/**
 * Move a branch into another project, taking its notes, commits, reviews,
 * sessions and images with it. Both projects must be local.
 *
 * A move reshapes both ends — each project's branch list, its repos, and the
 * `github_repo` each one denormalizes from its primary — so all three caches go
 * stale, the way `deleteProject` treats them.
 */
export async function moveBranch(branchId: string, targetProjectId: string): Promise<Branch> {
  const branch = await invokeCommand<Branch>('move_branch', { branchId, targetProjectId });
  await Promise.all([
    invalidateCacheByCommand('list_projects'),
    invalidateCacheByCommand('list_branches_for_project'),
    invalidateCacheByCommand('list_project_repos'),
  ]);
  return branch;
}

/** Return the BLOX_ENV environment variable value, or null if unset. */
export function getBloxEnv(): Promise<string | null> {
  return invokeCommand('get_blox_env');
}

/** Get info about a remote branch's Blox workspace. */
export function getWorkspaceInfo(branchId: string): Promise<WorkspaceInfo> {
  return invokeCommand('get_workspace_info', { branchId });
}

/** Poll a remote branch's workspace status and return updated status + workstation ID. */
export function pollWorkspaceStatus(branchId: string): Promise<PollWorkspaceResult> {
  return invokeCommand('poll_workspace_status', { branchId });
}

/** Poll workspace statuses for multiple branches in a single `sq blox ws list` call. */
export function pollAllWorkspaceStatuses(
  branchIds: string[]
): Promise<Record<string, PollWorkspaceResult>> {
  return invokeCommand('poll_all_workspace_statuses', { branchIds });
}

// =============================================================================
// Timeline
// =============================================================================

const TIMELINE_FRESH_MS = 10_000;
const TIMELINE_CACHE_TTL = 30_000;
const timelineCache = new Map<string, { timeline: BranchTimeline; fetchedAt: number }>();
const inFlightTimelines = new Map<string, Promise<BranchTimeline>>();

/** Cap snapshot size so it stays comfortably under the localStorage quota. */
const MAX_SNAPSHOT_TIMELINES = 40;

/**
 * Cap on timelines kept in IndexedDB across launches, on both platforms. Each
 * is a few KB to a few tens of KB; the desktop boot seed reads them all in one
 * request, so the cap bounds both the store and the time to first cached
 * paint, and on the web it bounds a store that previously grew until the
 * seven-day sweep. Oldest fetched go first, and every card view refetches, so
 * this is "least recently viewed": a web card beyond the cap misses IndexedDB
 * and fetches, exactly as it did before anything was persisted for it.
 */
const MAX_PERSISTED_TIMELINES = 200;

/**
 * Oldest persisted timeline the desktop boot seed will paint. Older entries
 * are dropped at boot instead: the card would refetch anyway, and a day-old
 * commit list is more misleading than "Looking for changes…" for the second
 * or two the rebuild takes.
 */
const MAX_SEED_AGE_MS = 24 * 60 * 60 * 1000;

type TimelineCacheEntry = { timeline: BranchTimeline; fetchedAt: number };

// -----------------------------------------------------------------------------
// Persisted timelines (desktop)
//
// Under Tauri the IndexedDB layer in `cache.ts` is used for one command,
// `get_branch_timeline`, so a card's last timeline can paint on launch while
// git rebuilds it. Each persisted entry is stamped with the branch's identity
// at write time (`timelineScopeOf`) and is only ever shown again if the branch
// still exists with that identity; the backend's branch and project lists are
// the authority, observed as they arrive. A seeded entry keeps its original
// `fetchedAt`, so `getBranchTimelineWithRevalidation` reads it as stale and
// issues the one forced refetch that overwrites it.
//
// A seeded entry is a paint, never an answer: while it is still the seeded
// one, a plain `getBranchTimeline` read treats it as a miss (joining the
// card's refetch when one is in flight), so no caller resolves with a
// previous launch's timeline. Entries older than `MAX_SEED_AGE_MS` are not
// seeded at all. The web's localStorage snapshot is a separate, older
// mechanism and is not covered by either rule.
// -----------------------------------------------------------------------------

type TimelineScopeBranch = Pick<
  Branch,
  | 'projectId'
  | 'projectRepoId'
  | 'branchType'
  | 'branchName'
  | 'baseBranch'
  | 'workspaceName'
  | 'worktreePath'
>;

/**
 * The identity a persisted timeline is bound to: everything that decides
 * which git history the timeline describes. A rename, a move to another
 * project, a recreated worktree or a different Blox workspace all change it,
 * and the old entry is dropped rather than painted. The project id leads so
 * `projectIdOfScope` can read it back without a full parse.
 */
function timelineScopeOf(branch: TimelineScopeBranch): string {
  return JSON.stringify({
    projectId: branch.projectId,
    projectRepoId: branch.projectRepoId ?? null,
    branchType: branch.branchType,
    branchName: branch.branchName,
    baseBranch: branch.baseBranch,
    workspaceName: branch.workspaceName ?? null,
    worktreePath: branch.worktreePath ?? null,
  });
}

function projectIdOfScope(scope: string): string | null {
  try {
    const parsed = JSON.parse(scope) as { projectId?: unknown };
    return typeof parsed.projectId === 'string' ? parsed.projectId : null;
  } catch {
    return null;
  }
}

/** Current identity of every branch the backend has listed this session. */
const branchScopes = new Map<string, string>();
/** Branch ids per project, from the latest list the backend returned for it. */
const listedProjectBranches = new Map<string, Set<string>>();
/** Project ids from the latest project list, or null until the first one lands. */
let listedProjectIds: Set<string> | null = null;
/** Entries the boot seed placed in `timelineCache`, with the scope each was written under. */
const seededTimelines = new Map<string, { entry: TimelineCacheEntry; scope: string }>();

/**
 * Whether a persisted entry written under `scope` may still be shown for
 * `branchId`, given what the backend has told us so far. Unknown is allowed:
 * an entry is only dropped once a list that should contain its branch or
 * project has arrived without it.
 */
function isSeedScopeValid(branchId: string, scope: string): boolean {
  const projectId = projectIdOfScope(scope);
  if (!projectId) return false;
  if (listedProjectIds && !listedProjectIds.has(projectId)) return false;
  const listed = listedProjectBranches.get(projectId);
  if (listed) {
    if (!listed.has(branchId)) return false;
    if (branchScopes.get(branchId) !== scope) return false;
  }
  return true;
}

/**
 * Remove a seeded entry from memory (only while it is still the seeded one,
 * never a timeline fetched since) and from IndexedDB.
 */
function dropSeededTimeline(branchId: string): void {
  const seeded = seededTimelines.get(branchId);
  if (!seeded) return;
  seededTimelines.delete(branchId);
  if (timelineCache.get(branchId) === seeded.entry) {
    timelineCache.delete(branchId);
  }
  void invalidateCache('get_branch_timeline', { branchId });
}

function dropInvalidSeededTimelines(): void {
  for (const [branchId, { scope }] of seededTimelines) {
    if (!isSeedScopeValid(branchId, scope)) dropSeededTimeline(branchId);
  }
}

function noteProjects(projects: ReadonlyArray<Pick<Project, 'id'>>): void {
  listedProjectIds = new Set(projects.map((p) => p.id));
  dropInvalidSeededTimelines();
}

type ListedBranch = Pick<Branch, 'id'> & TimelineScopeBranch;

function recordProjectBranches(projectId: string, branches: ReadonlyArray<ListedBranch>): void {
  for (const branch of branches) {
    branchScopes.set(branch.id, timelineScopeOf(branch));
  }
  listedProjectBranches.set(projectId, new Set(branches.map((b) => b.id)));
}

function noteProjectBranches(projectId: string, branches: ReadonlyArray<ListedBranch>): void {
  recordProjectBranches(projectId, branches);
  dropInvalidSeededTimelines();
}

/**
 * {@link noteProjectBranches} for an all-projects reply: every list in it is
 * recorded, then the seeded timelines are checked once against all of them
 * rather than once per project.
 */
function noteBranchesByProject(
  branchesByProject: Readonly<Record<string, ReadonlyArray<ListedBranch>>>
): void {
  for (const [projectId, branches] of Object.entries(branchesByProject)) {
    recordProjectBranches(projectId, branches);
  }
  dropInvalidSeededTimelines();
}

/**
 * Seed the in-memory timeline cache from the previous launch's IndexedDB
 * entries. Desktop only — on the web the localStorage snapshot below and the
 * per-card SWR reads already cover a cold boot. Runs once at module init and
 * resolves without throwing whatever IndexedDB does; a failure is a cold
 * cache, never a blocked paint.
 *
 * An entry is skipped when a fetch for its branch is already in memory or in
 * flight (the seed lost the race to a card and must not roll a fresher
 * timeline back). It is skipped and removed when its identity has already
 * been contradicted by a list, when it carries no identity at all, or when it
 * is older than `MAX_SEED_AGE_MS`.
 */
async function seedTimelineCacheFromIndexedDb(): Promise<void> {
  if (!isTauri) return;
  const entries = await readCachedEntries<BranchTimeline>('get_branch_timeline');
  const now = Date.now();
  for (const { args, data, fetchedAt, scope } of entries) {
    const branchId = args?.branchId;
    if (typeof branchId !== 'string') continue;
    if (!scope || !isSeedScopeValid(branchId, scope) || now - fetchedAt > MAX_SEED_AGE_MS) {
      void invalidateCache('get_branch_timeline', { branchId });
      continue;
    }
    if (timelineCache.has(branchId) || inFlightTimelines.has(branchId)) continue;
    const entry: TimelineCacheEntry = { timeline: data, fetchedAt };
    timelineCache.set(branchId, entry);
    seededTimelines.set(branchId, { entry, scope });
  }
}

const timelineCacheSeeded: Promise<void> = seedTimelineCacheFromIndexedDb().catch(() => {});

/**
 * Resolves once the desktop boot seed has settled (immediately on the web).
 * Cards do not wait on this — a card that mounts first simply fetches — but
 * tests and boot diagnostics can.
 */
export function whenTimelineCacheSeeded(): Promise<void> {
  return timelineCacheSeeded;
}

/**
 * Persisted shape of the boot snapshot. Stamped with the shared
 * `CACHE_SCHEMA_VERSION` because this snapshot outlives a deploy just like the
 * IndexedDB cache does, and seeds the same timelines the UI reads fields off.
 */
type TimelineSnapshot = {
  schemaVersion: number;
  timelines: Record<string, TimelineCacheEntry>;
};

/**
 * Seed the in-memory timeline cache synchronously from the previous session's
 * localStorage snapshot. This runs at module init (before any BranchCard mounts)
 * so cached timelines can paint on the first frame of a cold iOS reload, instead
 * of each card awaiting its own asynchronous IndexedDB read. IndexedDB remains
 * the source of truth; the snapshot is only a paint-on-first-frame accelerator.
 * The desktop app has no such snapshot: `seedTimelineCacheFromIndexedDb` reads
 * the IndexedDB entries directly, which it can afford because the native
 * window is never torn down and reloaded the way an iOS tab is.
 * The seeded entries carry their original `fetchedAt`, so an older snapshot
 * reads as stale and `getBranchTimelineWithRevalidation` still kicks off a
 * fresh fetch.
 *
 * Entries a previous build wrote are dropped: one restored inside
 * `TIMELINE_FRESH_MS` suppresses revalidation entirely, so seeding a stale
 * payload shape would hand the UI missing fields with no fetch to correct them.
 * A pre-versioning snapshot is a bare record with no `schemaVersion`, so it
 * fails the same check.
 */
function seedTimelineCacheFromSnapshot(): void {
  const snapshot = readSnapshot<TimelineSnapshot>(SNAPSHOT_KEYS.timelines);
  if (!snapshot) return;
  if (snapshot.schemaVersion !== CACHE_SCHEMA_VERSION || !snapshot.timelines) {
    // Clear rather than leave it: it can never be read again, and it's the
    // largest thing we put in localStorage.
    clearSnapshot(SNAPSHOT_KEYS.timelines);
    return;
  }
  for (const [branchId, entry] of Object.entries(snapshot.timelines)) {
    if (entry?.timeline && !timelineCache.has(branchId)) {
      timelineCache.set(branchId, entry);
    }
  }
}
seedTimelineCacheFromSnapshot();

/**
 * Persist a compact snapshot of the in-memory timeline cache to localStorage so
 * the next cold boot can re-seed it synchronously. Called from the page
 * lifecycle listener right before the tab is hidden/torn down (the last moment
 * we can capture state synchronously on iOS). Keeps only the most recently
 * fetched entries to bound the serialized size.
 */
export function persistTimelineSnapshot(): void {
  if (isTauri || timelineCache.size === 0) return;
  const timelines: Record<string, TimelineCacheEntry> = Object.fromEntries(
    [...timelineCache.entries()]
      .sort((a, b) => b[1].fetchedAt - a[1].fetchedAt)
      .slice(0, MAX_SNAPSHOT_TIMELINES)
  );
  writeSnapshot<TimelineSnapshot>(SNAPSHOT_KEYS.timelines, {
    schemaVersion: CACHE_SCHEMA_VERSION,
    timelines,
  });
}

/**
 * Eagerly warm the in-memory timeline cache for every branch of a project, in
 * parallel. Called during boot for the restored project so cards find data
 * ready instead of each kicking off its own serialized IndexedDB read after
 * `ProjectHome` mounts. Requests dedupe against `inFlightTimelines`, so this is
 * safe to run alongside the per-card reads.
 */
export async function warmProjectTimelines(projectId: string): Promise<void> {
  if (isTauri) return;
  try {
    const { data: branches } = await listBranchesForProject(projectId);
    await Promise.allSettled(branches.map((b) => getBranchTimeline(b.id)));
  } catch {
    // Best-effort warm — cards fall back to their own lazy reads.
  }
}

/**
 * Drop a branch's timeline from every cache layer and tell open views to
 * refetch.
 *
 * Don't call this after a store-backed mutation — those publish
 * branch-changed / notes-changed / review-changed, and
 * cacheInvalidationListener already invalidates centrally in every window.
 * The remaining call sites cover what the change feed deliberately doesn't:
 * git-only worktree operations (reset, discard) and session-family writes
 * (queueing or cancelling sessions), which publish nothing.
 */
export function invalidateBranchTimeline(branchId: string): void {
  timelineCache.delete(branchId);
  inFlightTimelines.delete(branchId);
  seededTimelines.delete(branchId);
  invalidateCache('get_branch_timeline', { branchId });
  window.dispatchEvent(
    new CustomEvent('timeline-invalidated', { detail: { branchIds: [branchId] } })
  );
}

/**
 * Drop *every* branch's timeline and tell all open views to refetch — the
 * blunt version of `invalidateBranchTimeline` for when we don't know which
 * branches changed. Reserved for the store change feed's lag recovery
 * (`branch-changed` with a null branchId); nothing else should need it.
 */
export function invalidateAllBranchTimelines(): void {
  timelineCache.clear();
  inFlightTimelines.clear();
  seededTimelines.clear();
  invalidateCacheByCommand('get_branch_timeline');
  // `branchIds: null` means "all" — every listening card reloads.
  window.dispatchEvent(new CustomEvent('timeline-invalidated', { detail: { branchIds: null } }));
}

interface GetBranchTimelineOptions {
  force?: boolean;
}

/**
 * Whether `entry` is still the one the desktop boot seed placed for
 * `branchId`: a previous launch's timeline, kept only to paint while this
 * launch's refetch runs. False once any fetch has replaced it.
 */
function isSeededTimeline(branchId: string, entry: TimelineCacheEntry | undefined): boolean {
  return entry !== undefined && seededTimelines.get(branchId)?.entry === entry;
}

export function getBranchTimeline(
  branchId: string,
  { force = false }: GetBranchTimelineOptions = {}
): Promise<BranchTimeline> {
  // A seeded entry is a miss for a plain read: `getBranchTimelineWithRevalidation`
  // paints it, but a caller that wants the timeline (hashtag items, the diff
  // session launcher) must not resolve with a previous launch's. It joins the
  // card's forced refetch when one is in flight, and otherwise bypasses the
  // IndexedDB read, which holds the very entry being skipped.
  const seeded = isSeededTimeline(branchId, timelineCache.get(branchId));
  if (!force) {
    const cached = timelineCache.get(branchId);
    if (cached && !seeded) {
      return Promise.resolve(cached.timeline);
    }

    const existing = inFlightTimelines.get(branchId);
    if (existing) {
      return existing;
    }
  }

  // Use cachedInvoke so IndexedDB serves data on cold start while the network
  // fetch runs in parallel (SWR). The first yield may be cached; the last is
  // always the freshest available value. The write is stamped with the
  // branch's current identity so the next launch can tell whether the entry
  // still describes this branch (see "Persisted timelines" above).
  let request: Promise<BranchTimeline> | undefined;
  const timelineRequest = (async () => {
    let timeline: BranchTimeline | undefined;
    for await (const { data, fetchedAt } of cachedInvoke<BranchTimeline>(
      'get_branch_timeline',
      { branchId },
      {
        ttl: TIMELINE_CACHE_TTL,
        bypassRead: force || seeded,
        maxEntries: MAX_PERSISTED_TIMELINES,
        // Before the first branch list of a launch, the refetch of a seeded
        // entry inherits the identity it was persisted under; a list that
        // contradicts it later drops the entry either way.
        scope: branchScopes.get(branchId) ?? seededTimelines.get(branchId)?.scope,
      }
    )) {
      timeline = data;
      if (request && inFlightTimelines.get(branchId) === request) {
        timelineCache.set(branchId, { timeline, fetchedAt });
      }
    }
    return timeline!;
  })();

  request = timelineRequest.finally(() => {
    if (request && inFlightTimelines.get(branchId) === request) {
      inFlightTimelines.delete(branchId);
    }
  });

  inFlightTimelines.set(branchId, request);
  return request;
}

export function getBranchTimelineWithRevalidation(branchId: string): {
  cached: BranchTimeline | null;
  fresh: Promise<BranchTimeline> | null;
} {
  const entry = timelineCache.get(branchId);
  if (!entry) {
    return { cached: null, fresh: getBranchTimeline(branchId) };
  }
  // A seeded entry is never fresh, whatever its fetchedAt says: it is a
  // previous launch's timeline, and the backend map that would otherwise
  // refresh it is per process, so the paint must always come with a refetch.
  const isFresh =
    Date.now() - entry.fetchedAt < TIMELINE_FRESH_MS && !isSeededTimeline(branchId, entry);
  return {
    cached: entry.timeline,
    fresh: isFresh ? null : getBranchTimeline(branchId, { force: true }),
  };
}

export function refreshBranchGitState(
  branchId: string,
  options: { force?: boolean } = {}
): Promise<void> {
  return invokeCommand('refresh_branch_git_state', {
    branchId,
    force: options.force ?? false,
  });
}

export interface ParentBranchCommit {
  sha: string;
  shortSha: string;
  subject: string;
  author: string;
  authorEmail: string;
  timestamp: number;
}

export function listParentBranchCommits(branchId: string): Promise<ParentBranchCommit[]> {
  return invokeCommand('list_parent_branch_commits', { branchId });
}

export function invalidateProjectBranchTimelines(branchIds: string[]): void {
  for (const id of branchIds) {
    timelineCache.delete(id);
    inFlightTimelines.delete(id);
    seededTimelines.delete(id);
    invalidateCache('get_branch_timeline', { branchId: id });
  }
  window.dispatchEvent(new CustomEvent('timeline-invalidated', { detail: { branchIds } }));
}

/** Fast-forward a branch to origin, or queue the pull behind in-flight branch
 *  sessions. The backend owns that decision: it resolves to the queued session's
 *  ID when the pull has to wait, and to `null` when the pull already ran. */
export function pullOrQueueBranch(branchId: string): Promise<string | null> {
  return invokeCommand('pull_or_queue_branch', { branchId });
}

export function resetBranchToRemote(branchId: string): Promise<void> {
  return invokeCommand('reset_branch_to_remote', { branchId });
}

// =============================================================================
// Actions
// =============================================================================

export type { ProjectAction } from './features/actions/actions';

export function listProjectActions(
  projectId: string,
  projectRepoId?: string | null
): Promise<ProjectAction[]> {
  return invokeCommand('list_project_actions', { projectId, projectRepoId: projectRepoId ?? null });
}

export function updateProjectAction(
  actionId: string,
  name: string,
  command: string,
  actionType: ActionType,
  sortOrder: number,
  pinned: boolean,
  icon: string | null
): Promise<void> {
  return invokeCommand('update_project_action', {
    actionId,
    name,
    command,
    actionType,
    sortOrder,
    pinned,
    icon,
  });
}

export function deleteProjectAction(actionId: string): Promise<void> {
  return invokeCommand('delete_project_action', { actionId });
}

export interface ActionContext {
  id: string;
  githubRepo: string;
  subpath: string | null;
  hasDetectedActions: boolean;
  detectingActions: boolean;
  createdAt: number;
  updatedAt: number;
}

export function listActionContexts(): Promise<ActionContext[]> {
  return invokeCommand('list_action_contexts');
}

export function listRepoActions(githubRepo: string, subpath?: string): Promise<ProjectAction[]> {
  return invokeCommand('list_repo_actions', { githubRepo, subpath: subpath ?? null });
}

/**
 * Build the synthetic scope id under which repo-scoped action executions are
 * routed: `repo:{githubRepo}` or `repo:{githubRepo}:{subpath}`. Running-action
 * queries and action events carry it where branch runs carry a branch id.
 * Mirrors `repo_action_scope_id` in src-tauri/src/actions/commands.rs.
 */
export function repoActionScopeId(githubRepo: string, subpath?: string): string {
  return subpath ? `repo:${githubRepo}:${subpath}` : `repo:${githubRepo}`;
}

/**
 * Run a repo-scoped action against the repo's local clone.
 * Requires the local clone to exist on disk — the working dir is the user's
 * default-branch checkout, not a worktree.
 * Returns an execution ID routed under `repoActionScopeId(githubRepo, subpath)`.
 */
export function runRepoAction(
  githubRepo: string,
  subpath: string | undefined,
  actionId: string,
  provider?: string
): Promise<string> {
  return invokeCommand('run_repo_action', {
    githubRepo,
    subpath: subpath ?? null,
    actionId,
    provider: provider ?? null,
  });
}

export function createRepoAction(
  githubRepo: string,
  subpath: string | undefined,
  name: string,
  command: string,
  actionType: ActionType,
  sortOrder: number,
  pinned: boolean,
  icon: string | null
): Promise<ProjectAction> {
  return invokeCommand('create_repo_action', {
    githubRepo,
    subpath: subpath ?? null,
    name,
    command,
    actionType,
    sortOrder,
    pinned,
    icon,
  });
}

export function deleteAllRepoActions(contextId: string): Promise<void> {
  return invokeCommand('delete_all_repo_actions', { contextId });
}

export function deleteActionContext(contextId: string): Promise<void> {
  return invokeCommand('delete_action_context', { contextId });
}

// =============================================================================
// Utilities
// =============================================================================

/** Open a URL in the user's default browser. */
export function openUrl(url: string): Promise<void> {
  if (!isTauri) {
    const opened = window.open(url, '_blank');
    if (!opened) {
      window.location.assign(url);
    } else {
      opened.opener = null;
    }
    return Promise.resolve();
  }

  return invokeCommand('open_url', { url });
}

/** Read a text file from an absolute path (used for Tauri native drag-and-drop). */
export function readTextFile(filePath: string): Promise<string> {
  return invokeCommand('read_text_file', { filePath });
}

/** Resolve equivalent display roots for paths that may involve symlinks. */
export function resolvePathAliases(paths: string[]): Promise<string[]> {
  return invokeCommand('resolve_path_aliases', { paths });
}

/** Intercept link clicks so they open in the system browser, not the webview. */
export function handleExternalLinkClick(e: MouseEvent): void {
  const anchor = (e.target as HTMLElement).closest('a');
  if (!anchor) return;
  const href = anchor.getAttribute('href');
  if (href && (href.startsWith('http://') || href.startsWith('https://'))) {
    e.preventDefault();
    openUrl(href);
  }
}

// =============================================================================
// Agent discovery
// =============================================================================

export interface AcpProviderInfo {
  id: string;
  label: string;
  /**
   * Whether a commit session run by this provider may be an independent one
   * (Rust `acp_client::supports_independent_sessions`). The backend keeps the
   * list; this is how the composer knows whether to offer "Run in parallel".
   */
  supportsIndependentSessions?: boolean;
}

export interface AcpConfigValueOption {
  valueId: string;
  label: string;
  groupLabel?: string | null;
}

export interface AcpConfigSelector {
  configId: string;
  label: string;
  currentValueId: string;
  options: AcpConfigValueOption[];
}

export interface AcpConfigDiscovery {
  providerId: string;
  model?: AcpConfigSelector | null;
  effort?: AcpConfigSelector | null;
}

export interface DiscoverAcpProvidersOptions {
  force?: boolean;
}

export interface DiscoverAcpConfigOptions {
  force?: boolean;
  selectedModelValue?: string | null;
}

const ACP_PROVIDER_CACHE_TTL = 30 * 60_000;

/** Scan the system for installed ACP-compatible agents. */
export function discoverAcpProviders(
  options: DiscoverAcpProvidersOptions = {}
): Promise<SwrResult<AcpProviderInfo[]>> {
  return cachedCommand('discover_acp_providers', undefined, {
    ttl: options.force ? 0 : ACP_PROVIDER_CACHE_TTL,
  });
}

/** Discover model/effort selectors exposed by a provider for a working directory. */
export async function discoverAcpConfig(
  providerId: string,
  workingDir?: string | null,
  options: DiscoverAcpConfigOptions = {}
): Promise<SwrResult<AcpConfigDiscovery>> {
  const data = await invokeCommand<AcpConfigDiscovery>('discover_acp_config', {
    providerId,
    workingDir: workingDir ?? null,
    force: options.force ?? false,
    selectedModelValue: options.selectedModelValue ?? null,
  });
  return { data, revalidating: null };
}

// =============================================================================
// Sessions
// =============================================================================

export function getSession(sessionId: string): Promise<Session | null> {
  return invokeCommand('get_session', { sessionId });
}

/**
 * Busy-state snapshot: all running and queued sessions projected to their
 * branch/project context. Clients hydrate from this on load or reconnect,
 * then apply `session-status-changed` deltas on top.
 */
export function getActiveSessions(): Promise<ActiveSessionInfo[]> {
  return invokeCommand('get_active_sessions');
}

/**
 * The in-flight repo sessions a project session spawned, in start order:
 * queued children included, since the branch queue holds all but one of a
 * burst of `start_repo_session` calls at the same repo, and paused ones,
 * which have not ended either.
 */
export function listChildSessions(parentSessionId: string): Promise<ChildSessionInfo[]> {
  return invokeCommand('list_child_sessions', { parentSessionId });
}

/**
 * {@link listChildSessions} for many project sessions in one request, keyed
 * by parent session: what a notes list asks for all of its rows. The backend
 * answers under one store reader. A parent with nothing in flight has no
 * entry.
 *
 * The backend refuses a request that names more than `MAX_KEYS_PER_REQUEST`
 * sessions (`shared/tickBatch`). Call it through a tick batch, which sends a
 * larger set as several requests.
 */
export function listChildSessionsByParent(
  parentSessionIds: string[]
): Promise<Record<string, ChildSessionInfo[]>> {
  return invokeCommand('list_child_sessions_by_parent', { parentSessionIds });
}

const SESSION_MESSAGES_CACHE_TTL = 5 * 60_000;

/**
 * The newest `limit` visible rows, oldest first — what the session pane opens
 * with. Cached under a key that includes `limit`, so a window of one size
 * is never served for another. `bypassCache` reads from the server and
 * refreshes the entry.
 */
export function getLatestSessionMessages(
  sessionId: string,
  limit: number,
  options: { bypassCache?: boolean } = {}
): Promise<SwrResult<SessionMessage[]>> {
  return cachedCommand(
    'get_session_messages',
    { sessionId, limit },
    { ttl: SESSION_MESSAGES_CACHE_TTL, bypassRead: options.bypassCache }
  );
}

/**
 * The `limit` visible rows older than `beforeId`, oldest first — the page the
 * pane fetches when the user scrolls towards the top. Not cached: history is
 * immutable, so a page is only ever requested once per open.
 */
export function getOlderSessionMessages(
  sessionId: string,
  limit: number,
  beforeId: number
): Promise<SessionMessage[]> {
  return invokeCommand('get_session_messages', { sessionId, limit, beforeId });
}

/** Fetch session messages without SWR cache, for terminal status handlers. */
export function getFreshSessionMessages(sessionId: string): Promise<SessionMessage[]> {
  return invokeCommand('get_session_messages', { sessionId });
}

export function getSessionAcpMetadataMessages(sessionId: string): Promise<SessionMessage[]> {
  return invokeCommand('get_session_acp_metadata_messages', { sessionId });
}

/**
 * Incremental variant of getSessionAcpMetadataMessages: returns metadata rows
 * with id > sinceId plus fresh copies of refetchIds — rows the caller knows
 * may still be mutated in place (tool calls without a terminal status).
 */
export function getSessionAcpMetadataMessagesSince(
  sessionId: string,
  sinceId: number,
  refetchIds: number[]
): Promise<SessionMessage[]> {
  return invokeCommand('get_session_acp_metadata_messages_since', {
    sessionId,
    sinceId,
    refetchIds,
  });
}

/**
 * One read of a session for the pane that shows it: the session row, its
 * follow-up queue and both transcript increments (the visible rows with id >=
 * `sinceId` plus fresh copies of `refetchIds`, and the metadata rows as
 * getSessionAcpMetadataMessagesSince returns them) from one backend snapshot.
 * Never cached — every read must see the server.
 *
 * The session stream pushes the same content to an open pane, so this is not
 * called on a timer while the stream is established: a reopened pane calls
 * it once to catch up, and an open one falls back to it while the stream is
 * unavailable (`SessionChatPane.svelte`).
 */
export function pollSession(sessionId: string, request: SessionPollRequest): Promise<SessionPoll> {
  return invokeCommand('poll_session', { sessionId, request });
}

export function countAssistantMessagesAfter(
  sessionId: string,
  afterTimestamp: number
): Promise<number> {
  return invokeCommand('count_assistant_messages_after', { sessionId, afterTimestamp });
}

/**
 * Record that the user has read the session's chat, clearing its note row's
 * unread dot. The note viewer sends one when the chat opens and one when it
 * closes, awaiting neither; they are sent in that order (see
 * {@link writeOrder}).
 */
export function markSessionChatRead(sessionId: string): Promise<void> {
  return writeOrder.run(`chat-read:${sessionId}`, () =>
    invokeCommand('mark_session_chat_read', { sessionId })
  );
}

/** Create a session and immediately start the agent. */
export function startSession(
  prompt: string,
  workingDir: string,
  provider?: string,
  acpConfigSelection?: AcpConfigSelection
): Promise<Session> {
  return invokeCommand('start_session', {
    prompt,
    workingDir,
    provider: provider ?? null,
    acpConfigSelection: acpConfigSelection ?? null,
  });
}

/**
 * Rust `ResumeSessionOutcome`: the follow-up started a new turn; or the
 * session's project is being transferred and the backend held the message as
 * a queued follow-up it sends once the transfer completes; or the session is
 * an independent commit session that has yet to land its commits, so it is
 * on its branch's queue to land instead of running again where it stopped.
 * Its `message` is the follow-up queued to go with the request to land, and
 * null when the resume carried no message of the user's (a Resume button).
 */
export type ResumeSessionOutcome =
  | { outcome: 'started' }
  | { outcome: 'queuedForTransfer'; message: QueuedSessionMessage }
  | { outcome: 'queuedForIntegration'; message: QueuedSessionMessage | null };

/** Send a follow-up message to an existing session.
 *  The backend uses the provider that originally created the session. */
export function resumeSession(
  sessionId: string,
  prompt: string,
  imageIds?: string[],
  branchId?: string | null,
  acpConfigSelection?: AcpConfigSelection
): Promise<ResumeSessionOutcome> {
  return invokeCommand('resume_session', {
    sessionId,
    prompt,
    imageIds: imageIds ?? null,
    branchId: branchId ?? null,
    acpConfigSelection: acpConfigSelection ?? null,
  });
}

/**
 * Queue a follow-up behind a running session's turn. The queue drains in the
 * order its rows were stamped, and the composer accepts the next message
 * while this one is still being queued, so a session's messages are sent one
 * at a time (see {@link writeOrder}): the agent gets them in the order they
 * were typed.
 */
export function queueSessionMessage(
  sessionId: string,
  content: string,
  imageIds?: string[],
  branchId?: string | null
): Promise<QueuedSessionMessage> {
  return writeOrder.run(`queue:${sessionId}`, () =>
    invokeCommand('queue_session_message', {
      sessionId,
      content,
      imageIds: imageIds ?? null,
      branchId: branchId ?? null,
    })
  );
}

export function listQueuedSessionMessages(sessionId: string): Promise<QueuedSessionMessage[]> {
  return invokeCommand('list_queued_session_messages', { sessionId });
}

export function deleteQueuedSessionMessage(id: string): Promise<boolean> {
  return invokeCommand('delete_queued_session_message', { id });
}

export function sendQueuedSessionMessage(id: string): Promise<void> {
  return invokeCommand('send_queued_session_message', { id });
}

export function buildNoteFollowupMessage(
  sessionId: string,
  branchId: string | null | undefined,
  hasParsedNote: boolean
): Promise<string> {
  return invokeCommand('build_note_followup_message', {
    sessionId,
    branchId: branchId ?? null,
    hasParsedNote,
  });
}

export function cancelSession(sessionId: string): Promise<void> {
  return invokeCommand('cancel_session', { sessionId });
}

/**
 * Check a `disconnected` Blox session against its workstation now, ignoring
 * its backoff ("Check now"). Resolves at once: progress arrives as
 * `session-reconcile-changed` events, and the outcome as
 * `session-status-changed`. A no-op when a check is already in flight.
 */
export function reconcileSession(sessionId: string): Promise<void> {
  return invokeCommand('reconcile_session', { sessionId });
}

/**
 * Where reconciling each `disconnected` session stands, for a client that
 * missed the `session-reconcile-changed` events. Rows the backend hasn't
 * looked at yet, and rows that have settled, are absent.
 */
export function getSessionReconcileStates(): Promise<SessionReconcileEvent[]> {
  return invokeCommand('get_session_reconcile_states');
}

/**
 * Stop one background task on a held session without cancelling the session —
 * the hold then settles on its own once the rest of the task set drains.
 * Resolves with the agent's own answer: `false` means it didn't stop the task
 * (unknown id, already finished, or a stop already in flight).
 */
export function stopSessionAsyncTask(sessionId: string, taskId: string): Promise<boolean> {
  return invokeCommand('stop_session_async_task', { sessionId, taskId });
}

/**
 * The wake-ups armed right now among `sessionIds`, keyed by session.
 * `session-wakeup-changed` is emitted on change, so a client that starts
 * listening while a session is already waiting (a reloaded window, a project
 * opened later) asks for what it missed.
 *
 * One request for every session asked about, which the backend answers under
 * one store reader. A session with no wake-up armed has no entry.
 *
 * The backend refuses a request that names more than `MAX_KEYS_PER_REQUEST`
 * sessions (`shared/tickBatch`). Call it through a tick batch, which sends a
 * larger set as several requests.
 */
export function getSessionWakeups(sessionIds: string[]): Promise<Record<string, SessionWakeup>> {
  return invokeCommand('get_session_wakeups', { sessionIds });
}

/**
 * Stop the session waiting: remove its wake-up without waking it. Resolves
 * to whether it had one. The repo sessions it was waiting on keep running,
 * and the session stays as its last turn left it.
 */
export function cancelSessionWakeup(sessionId: string): Promise<boolean> {
  return invokeCommand('cancel_session_wakeup', { sessionId });
}

/**
 * The background hold a session is reporting right now. `session-background-hold`
 * is emitted on change, so a pane that mounts mid-hold (a reloaded window, a
 * newly opened peer window, a pane switched back to) asks for the wait it
 * missed rather than showing a plain running indicator until the task set next
 * changes. Answers a cleared hold for a session that isn't holding.
 */
export function getSessionBackgroundHold(
  sessionId: string
): Promise<SessionBackgroundHoldSnapshot> {
  return invokeCommand('get_session_background_hold', { sessionId });
}

/**
 * Whether the session can take a message right now (composer "Send" mode).
 * Cheap: a registry lookup, no agent round trip.
 */
export function getSessionLiveDelivery(sessionId: string): Promise<SessionLiveDelivery> {
  return invokeCommand('get_session_live_delivery', { sessionId });
}

/**
 * Deliver a message to the running session now instead of queueing it:
 * steered into the running turn (or interrupting it) over the live
 * connection, as the `continue_repo_session` MCP tool does. Unlike the tool
 * it does not resume a stopped session: that comes back `not_running`, and
 * the caller resumes through `resumeSession` so the branch override and
 * follow-up config apply.
 */
export function sendSessionMessageNow(
  sessionId: string,
  content: string,
  imageIds?: string[]
): Promise<SessionMessageDelivery> {
  return invokeCommand('send_session_message_now', {
    sessionId,
    content,
    imageIds: imageIds ?? null,
  });
}

export function deleteSession(sessionId: string): Promise<void> {
  return invokeCommand('delete_session', { sessionId });
}

/**
 * Start a branch-scoped session (note or commit).
 *
 * `commitMode: 'independent'` asks for a commit session that implements in a
 * side worktree of its own. Here and in the two commands below it is refused,
 * with the reason, for a note or review, on a remote branch, and for an agent
 * that cannot work in a second directory.
 */
export function startBranchSession(
  branchId: string,
  prompt: string,
  sessionType: BranchSessionType,
  provider?: string,
  imageIds?: string[],
  launchContext?: BranchSessionLaunchContext,
  acpConfigSelection?: AcpConfigSelection,
  commitMode?: CommitMode
): Promise<BranchSessionResponse> {
  return invokeCommand('start_branch_session', {
    branchId,
    prompt,
    sessionType,
    provider: provider ?? null,
    imageIds: imageIds ?? null,
    launchContext: launchContext ?? null,
    acpConfigSelection: acpConfigSelection ?? null,
    commitMode: commitMode ?? null,
  });
}

/** Start a branch session immediately when compatible, otherwise queue it. */
export function startOrQueueBranchSession(
  branchId: string,
  prompt: string,
  sessionType: BranchSessionType,
  provider?: string,
  imageIds?: string[],
  launchContext?: BranchSessionLaunchContext,
  acpConfigSelection?: AcpConfigSelection,
  commitMode?: CommitMode
): Promise<BranchSessionResponse> {
  return invokeCommand('start_or_queue_branch_session', {
    branchId,
    prompt,
    sessionType,
    provider: provider ?? null,
    imageIds: imageIds ?? null,
    launchContext: launchContext ?? null,
    acpConfigSelection: acpConfigSelection ?? null,
    commitMode: commitMode ?? null,
  });
}

/** Queue a branch-scoped session to run after current work completes. */
export function queueBranchSession(
  branchId: string,
  prompt: string,
  sessionType: BranchSessionType,
  provider?: string,
  imageIds?: string[],
  launchContext?: BranchSessionLaunchContext,
  acpConfigSelection?: AcpConfigSelection,
  commitMode?: CommitMode
): Promise<BranchSessionResponse> {
  return invokeCommand('queue_branch_session', {
    branchId,
    prompt,
    sessionType,
    provider: provider ?? null,
    imageIds: imageIds ?? null,
    launchContext: launchContext ?? null,
    acpConfigSelection: acpConfigSelection ?? null,
    commitMode: commitMode ?? null,
  });
}

/** Start one queued session ahead of the branch queue ("Start now").
 *  Returns false when a concurrent drain claimed the session first; rejects when
 *  the branch is still provisioning or something already holds its worktree. */
export function startQueuedSessionNow(branchId: string, sessionId: string): Promise<boolean> {
  return invokeCommand('start_queued_session_now', {
    branchId,
    sessionId,
    provider: null,
  });
}

/** Turn one queued commit session into an independent one and start it now,
 *  in a worktree of its own, beside the branch's other work ("Start in
 *  parallel"). Rejects with the reason when the session is no longer a queued
 *  commit session that has never started, or the branch or its agent cannot
 *  run it in parallel right now; the session is then left as it was. Also
 *  rejects when the start fails after the session was claimed: it has been
 *  converted by then, and is left as a failed independent session. */
export function startQueuedSessionInParallel(branchId: string, sessionId: string): Promise<void> {
  return invokeCommand('start_queued_session_in_parallel', {
    branchId,
    sessionId,
    provider: null,
  });
}

// =============================================================================
// Timeline item deletion
// =============================================================================

/**
 * Create a standalone note (no session) for a branch.
 *
 * `subtype` is `'written'` when the user authored the note in the editor
 * dialog; the drag-drop and save-action-output paths leave it unset.
 *
 * A branch's creates are sent one at a time (see {@link writeOrder}), in the
 * order this is called in. A drop of several files creates its notes without
 * awaiting each, and the order they land in is the order the timeline lists
 * them in and the order same-titled ones get their ` (2)`, ` (3)` suffixes
 * in. Keeping the call order is all this does: a caller that reads each file
 * before creating its note has to finish the reads first, or the reads
 * decide the order (see `addTextFileNotes` in BranchCard).
 */
export function createNote(
  branchId: string,
  title: string,
  content: string,
  subtype: import('./types').NoteSubtype = null
): Promise<import('./types').NoteTimelineItem> {
  return writeOrder.run(`branch-notes:${branchId}`, () =>
    invokeCommand('create_note', { branchId, title, content, subtype })
  );
}

/**
 * Save an edit to a user-authored ("written") note. Rejects notes an agent
 * session produced — their content belongs to that session.
 *
 * Like the other note mutations this publishes `notes-changed`, so other views
 * refresh on their own; the calling card still invalidates locally so its own
 * timeline updates without waiting for the round trip.
 *
 * A note's saves are sent in order (see {@link writeOrder}): the editor's
 * save before a transfer does not hold its Save button, so a second save can
 * be sent while the first is in flight, and the older one must not land last.
 */
export function updateNote(
  noteId: string,
  title: string,
  content: string
): Promise<import('./types').NoteTimelineItem> {
  return writeOrder.run(noteWriteKey(noteId), () =>
    invokeCommand('update_note', { noteId, title, content })
  );
}

/**
 * Delete a note and optionally its linked session.
 *
 * Sent after the note's saves and read marks still in flight (see
 * {@link writeOrder}). The timeline's "Mark as unread" is not awaited, and
 * landing after a delete sent behind it would fail on the missing note and
 * toast an error for a note the user had just deleted.
 */
export function deleteNote(noteId: string, deleteSession = true): Promise<void> {
  return writeOrder.run(noteWriteKey(noteId), () =>
    invokeCommand('delete_note', { noteId, deleteSession })
  );
}

/**
 * The repo a branch note is bound to, read from the stored note's branch:
 * the repo {@link moveNoteToProject} and {@link copyNoteToProject} add to the
 * destination. `null` when the branch is bound to none.
 */
export function getNoteRepo(noteId: string): Promise<ProjectRepo | null> {
  return invokeCommand('get_note_repo', { noteId });
}

/**
 * Move a branch note into another project. The note lands on that project's
 * branch for the same repo + subpath: the one named like the note's branch
 * when the project has several, else the oldest. When the project doesn't
 * track the repo yet it is added first, through the regular add-repo path.
 * Rejects a move into the note's current project.
 *
 * The backend publishes `notes-changed` for both branches (and a project
 * change when a repo was added), so timelines and the sidebar refresh on
 * their own.
 */
export function moveNoteToProject(
  noteId: string,
  targetProjectId: string
): Promise<import('./types').NoteTimelineItem> {
  return invokeCommand('move_note_to_project', { noteId, targetProjectId });
}

/**
 * Copy a branch note (body and inline media) into another project, or
 * duplicate it in the same one. The copy is a standalone, editable note; the
 * original is untouched. Same repo handling as {@link moveNoteToProject}.
 */
export function copyNoteToProject(
  noteId: string,
  targetProjectId: string
): Promise<import('./types').NoteTimelineItem> {
  return invokeCommand('copy_note_to_project', { noteId, targetProjectId });
}

/** Move a project note into another project. Child notes are detached, not moved. */
export function moveProjectNoteToProject(
  projectNoteId: string,
  targetProjectId: string
): Promise<import('./types').ProjectNote> {
  return invokeCommand('move_project_note_to_project', { projectNoteId, targetProjectId });
}

/** Copy a project note (body and inline media) into another project. */
export function copyProjectNoteToProject(
  projectNoteId: string,
  targetProjectId: string
): Promise<import('./types').ProjectNote> {
  return invokeCommand('copy_project_note_to_project', { projectNoteId, targetProjectId });
}

/** Delete a commit (git reset --hard to parent) and optionally its session.
 *  Only works for the tip commit (HEAD) of the branch. */
export function deleteCommit(
  branchId: string,
  commitSha: string,
  deleteSession = true
): Promise<void> {
  return invokeCommand('delete_commit', { branchId, commitSha, deleteSession });
}

/** Delete a pending commit (no SHA) by its DB id, optionally its session. */
export function deletePendingCommit(commitId: string, deleteSession = true): Promise<void> {
  return invokeCommand('delete_pending_commit', { commitId, deleteSession });
}

/** Preview the exact worktree paths that would be reverted or removed. */
export function getWorktreeChangesPreview(branchId: string): Promise<WorktreeChangesPreview> {
  return invokeCommand('get_worktree_changes_preview', { branchId });
}

/** Discard all uncommitted worktree changes after backend safety checks. */
export function discardWorktreeChanges(
  branchId: string,
  expectedPreview?: WorktreeChangesPreview
): Promise<void> {
  return invokeCommand('discard_worktree_changes', { branchId, expectedPreview });
}

/** Delete a review and all its comments, optionally its linked session. */
export function deleteReview(reviewId: string, deleteSession = true): Promise<void> {
  return invokeCommand('delete_review', { reviewId, deleteSession });
}

// =============================================================================
// Diff
// =============================================================================

/**
 * List files changed in a branch or commit diff.
 *
 * For branch scope: merge-base(base, tip)..tip
 * For commit scope: parent..sha
 *
 * `commitSha` is optional for branch scope (resolves to current tip).
 * Returns the resolved SHA alongside the file list.
 */
export function getDiffFiles(
  branchId: string,
  commitSha?: string,
  scope: DiffScope = 'branch'
): Promise<SwrResult<DiffFilesResponse>> {
  return cachedCommand('get_diff_files', { branchId, commitSha, scope }, { ttl: 2 * 60_000 });
}

/** Get the full diff content for a single file. */
export function getFileDiff(
  branchId: string,
  commitSha: string,
  scope: DiffScope,
  path: string
): Promise<SwrResult<FileDiff>> {
  return cachedCommand('get_file_diff', { branchId, commitSha, scope, path }, { ttl: 2 * 60_000 });
}

/** Get file content at a specific ref (for reference files). */
export function getFileAtRef(branchId: string, refName: string, path: string): Promise<File> {
  return invokeCommand('get_file_at_ref', { branchId, refName, path });
}

// =============================================================================
// Review
// =============================================================================

/**
 * Get or create a review for a branch + commit + scope.
 * Lazy creation — only called on first persistent action.
 */
export function ensureReview(
  branchId: string,
  commitSha: string,
  scope: 'branch' | 'commit'
): Promise<Review> {
  return invokeCommand('ensure_review', { branchId, commitSha, scope });
}

/** Find an existing review by (branch, commit, scope) without creating one. */
export function findReview(
  branchId: string,
  commitSha: string,
  scope: 'branch' | 'commit'
): Promise<Review | null> {
  return invokeCommand('find_review', { branchId, commitSha, scope });
}

/** Get a review by ID with all child data. */
export function getReview(reviewId: string): Promise<Review | null> {
  return invokeCommand('get_review', { reviewId });
}

/** Mark a file as reviewed. */
export function markReviewed(reviewId: string, path: string): Promise<void> {
  return invokeCommand('mark_reviewed', { reviewId, path });
}

/** Unmark a file as reviewed. */
export function unmarkReviewed(reviewId: string, path: string): Promise<void> {
  return invokeCommand('unmark_reviewed', { reviewId, path });
}

/** Add a comment to a review. */
export function addComment(
  reviewId: string,
  path: string,
  spanStart: number,
  spanEnd: number,
  content: string
): Promise<Comment> {
  return invokeCommand('add_comment', { reviewId, path, spanStart, spanEnd, content });
}

/** Update a comment's content. */
export function updateComment(commentId: string, content: string): Promise<void> {
  return invokeCommand('update_comment', { commentId, content });
}

/** Link a review comment to the note/commit session started from its button.
 *  The two links are independent, so a single comment can have both. */
export function linkCommentSession(
  commentId: string,
  sessionId: string,
  sessionType: 'note' | 'commit'
): Promise<void> {
  return invokeCommand('link_comment_session', { commentId, sessionId, sessionType });
}

/** Resolve the branch note produced by a session (for NoteModal).
 *  Returns null if no note is linked to the session. */
export function getBranchNoteBySession(sessionId: string): Promise<BranchNote | null> {
  return invokeCommand('get_branch_note_by_session', { sessionId });
}

/** Resolve the commit SHA produced by a session.
 *  Returns null if no commit is linked, or its SHA is still pending. */
export function getBranchCommitBySession(sessionId: string): Promise<string | null> {
  return invokeCommand('get_branch_commit_by_session', { sessionId });
}

/** Delete a comment (soft delete). */
export function deleteComment(commentId: string): Promise<void> {
  return invokeCommand('delete_comment', { commentId });
}

/** Soft-delete all active comments for a review in one atomic operation. */
export function deleteAllComments(reviewId: string): Promise<void> {
  return invokeCommand('delete_all_comments', { reviewId });
}

/** Restore a soft-deleted comment. */
export function restoreComment(commentId: string): Promise<void> {
  return invokeCommand('restore_comment', { commentId });
}

/** Get soft-deleted comments for a review. */
export function getDeletedComments(reviewId: string): Promise<Comment[]> {
  return invokeCommand('get_deleted_comments', { reviewId });
}

/** Add a reference file to a review. */
export function addReferenceFile(reviewId: string, path: string): Promise<void> {
  return invokeCommand('add_reference_file', { reviewId, path });
}

/** Remove a reference file from a review. */
export function removeReferenceFile(reviewId: string, path: string): Promise<void> {
  return invokeCommand('remove_reference_file', { reviewId, path });
}

// =============================================================================
// Git helpers
// =============================================================================

/** Check whether the `sq` CLI is available on this system. */
export function isSqAvailable(): Promise<boolean> {
  return invokeCommand('is_sq_available');
}

/** Check whether the user is authenticated with Blox.
 *  Resolves if authenticated, rejects with an error message if not. */
export function checkBloxAuth(): Promise<void> {
  return invokeCommand('check_blox_auth');
}

export function listGitBranches(githubRepo: string): Promise<BranchRef[]> {
  return invokeCommand('list_git_branches', { githubRepo });
}

export function detectDefaultBranch(githubRepo: string): Promise<string> {
  return invokeCommand('detect_default_branch_cmd', { githubRepo });
}

/** Prune stale remote-tracking refs in the background.
 *  With GitHub-repo-based projects, this is a no-op. */
export function pruneRemoteRefs(githubRepo: string): Promise<void> {
  return invokeCommand('prune_remote_refs', { githubRepo });
}

/** Check whether a branch already exists locally for this project. */
export function checkExistingLocalBranch(projectId: string, branchName: string): Promise<boolean> {
  return invokeCommand('check_existing_local_branch', { projectId, branchName });
}

/** Fetch a single PR by number. Throws if not found. */
export function getPrForRepo(githubRepo: string, prNumber: number): Promise<PullRequest> {
  return invokeCommand('get_pr_for_repo', { githubRepo, prNumber });
}

/** Find the open PR (if any) whose head branch matches `branchName`. */
export function getPrForBranch(
  githubRepo: string,
  branchName: string
): Promise<PullRequest | null> {
  return invokeCommand('get_pr_for_branch', { githubRepo, branchName });
}

export function listPullRequests(githubRepo: string): Promise<PullRequest[]> {
  return invokeCommand('list_pull_requests', { githubRepo });
}

/** If the repo is a fork, return the parent repo slug (e.g. `"base-owner/repo"`). */
export function getParentRepo(githubRepo: string): Promise<string | null> {
  return invokeCommand('get_parent_repo', { githubRepo });
}

export function listIssues(githubRepo: string): Promise<Issue[]> {
  return invokeCommand('list_issues', { githubRepo });
}

// =============================================================================
// PR creation
// =============================================================================

/** Kick off an agent session to push the branch and create a PR via `gh`.
 *  Returns the session ID so the frontend can track progress.
 *  When `draft` is true the PR is created with `--draft`. */
export function createPr(branchId: string, provider?: string, draft?: boolean): Promise<string> {
  return invokeCommand('create_pr', { branchId, provider: provider ?? null, draft: draft ?? null });
}

/** Build the GitHub PR URL from the repo's origin remote and a PR number. */
export function getPrUrl(branchId: string, prNumber: number): Promise<string> {
  return invokeCommand('get_pr_url', { branchId, prNumber });
}

/** Update the PR number stored for a branch. */
export function updateBranchPr(branchId: string, prNumber: number | null): Promise<void> {
  return invokeCommand('update_branch_pr', { branchId, prNumber });
}

/** Look up an existing open PR for a branch on GitHub and persist it.
 *  Returns the recovered PR number, or null if no PR exists. */
export function recoverBranchPr(branchId: string): Promise<number | null> {
  return invokeCommand('recover_branch_pr', { branchId });
}

/** Look up PRs on GitHub whose head is this branch and link the first one
 *  that belongs to it (open, same base, same head repo). Candidates that
 *  matched only on branch name come back as `rejected` with reasons. */
export function detectBranchPr(branchId: string): Promise<PrDetectionResult> {
  return invokeCommand('detect_branch_pr', { branchId });
}

/** Link a PR that `detectBranchPr` reported as `linkable` (rejected on its
 *  base branch alone). The backend re-checks the PR and refuses one that is
 *  closed, merged or whose head lives in another repository. */
export function linkBranchPr(branchId: string, prNumber: number): Promise<LinkedBranchPr> {
  return invokeCommand('link_branch_pr', { branchId, prNumber });
}

/**
 * "Change base": give a branch another base. An open pull request is
 * retargeted on GitHub first, and the base is written only once GitHub has
 * accepted, so a refusal leaves the branch as it was. Resolves to the base
 * as stored (`origin/<name>`); `baseBranch` is taken with or without
 * `origin/`.
 *
 * Nothing is dropped from the cache here: the app publishes the branch
 * change, which refetches the branch list, the timeline and the diff like
 * any other branch write.
 */
export function changeBranchBase(branchId: string, baseBranch: string): Promise<string> {
  return invokeCommand('change_branch_base', { branchId, baseBranch });
}

/**
 * What "Restack children" would queue for `branchId`: the branches stacked
 * on it in the order their restacks run, and the ones left out with the
 * reason. Queues nothing. Rejects, in words for the user, when nothing is
 * stacked on the branch, when it is merged, and when it has commits origin
 * lacks and no push on the way.
 */
export function planRestackChildren(branchId: string): Promise<RestackChildrenPlan> {
  return invokeCommand('plan_restack_children', { branchId });
}

/**
 * Queue a restack and a force push for every branch stacked on `branchId`.
 * Each restack waits for the push of the branch under it, and `branchId`
 * itself is neither rebased nor pushed.
 *
 * Every row is queued, never started here, so the answer is the rows and
 * not a status. The rows are session-family writes, which publish nothing:
 * the caller refreshes the timelines of the branches in `queued`
 * ({@link invalidateBranchTimeline}).
 */
export function restackChildren(
  branchId: string,
  provider?: string
): Promise<RestackChildrenResponse> {
  return invokeCommand('restack_children', { branchId, provider: provider ?? null });
}

/** Check whether a branch has local commits not yet pushed to the remote. */
export function hasUnpushedCommits(branchId: string): Promise<boolean> {
  return invokeCommand('has_unpushed_commits', { branchId });
}

/** Push a branch to its remote via an agent session.
 *  The agent runs git push and can fix pre-push hook failures; `noVerify`
 *  ("Push without verifying") skips the pre-push hook instead, on the agent's
 *  retries too.
 *  Queues behind in-flight branch sessions, so the response reports whether the
 *  returned session is pushing now or waiting on the branch queue. */
export function pushBranch(
  branchId: string,
  provider?: string,
  force?: boolean,
  noVerify?: boolean
): Promise<BranchPipelineResponse> {
  return invokeCommand('push_branch', {
    branchId,
    provider: provider ?? null,
    force: force ?? null,
    noVerify: noVerify ?? null,
  });
}

/** "Push after current work": arm a push (force / `noVerify` as `pushBranch`)
 *  to run once the branch and its project have no session running, disconnected
 *  or queued. If they are already idle the backend pushes right away and the
 *  response carries that push instead of `armed`. Arming again replaces the
 *  armed variant. */
export function deferBranchPush(
  branchId: string,
  provider?: string,
  force?: boolean,
  noVerify?: boolean
): Promise<DeferredPushResponse> {
  return invokeCommand('defer_branch_push', {
    branchId,
    provider: provider ?? null,
    force: force ?? null,
    noVerify: noVerify ?? null,
  });
}

/** Clear a branch's deferred push. */
export function cancelDeferredPush(branchId: string): Promise<void> {
  return invokeCommand('cancel_deferred_push', { branchId });
}

/** Post a single review comment to a GitHub PR. */
export function postCommentToGithub(
  branchId: string,
  prNumber: number,
  comment: Comment
): Promise<GitHubCommentResult> {
  return invokeCommand('post_comment_to_github', { branchId, prNumber, comment });
}

export interface GitHubCommentResult {
  commentUrl: string;
  commentId: number;
  commentType: string;
  /** The comment joined an existing pending review, so it isn't published yet. */
  pending: boolean;
}

/** Rebase a branch via a pipeline.
 *  When target is 'base' (default), rebases onto origin/{base_branch}.
 *  When target is 'origin', rebases onto origin/{branch_name}.
 *  Queues behind in-flight branch sessions, so the response reports whether the
 *  returned session is running or waiting on the branch queue.
 *  With `thenForcePush`, the backend also queues a force push that only runs
 *  if the rebase finishes, returned as `followUpSessionId`. */
export function rebaseBranch(
  branchId: string,
  provider?: string,
  target?: 'base' | 'origin',
  thenForcePush?: boolean
): Promise<BranchPipelineResponse> {
  return invokeCommand('rebase_branch', {
    branchId,
    provider: provider ?? null,
    target: target ?? null,
    thenForcePush: thenForcePush ?? null,
  });
}

/** Squash all commits on a branch into a single commit via a pipeline.
 *  Uses git reset --soft then hands off to AI to write the commit message.
 *  Queues behind in-flight branch sessions, so the response reports whether the
 *  returned session is running or waiting on the branch queue. */
export function squashCommits(
  branchId: string,
  provider?: string
): Promise<BranchPipelineResponse> {
  return invokeCommand('squash_commits', {
    branchId,
    provider: provider ?? null,
  });
}

// =============================================================================
// Doctor (Health Check)
// =============================================================================

export type DoctorFixType = 'command' | 'bridge' | 'auth' | 'updateMain' | 'updateBridge';

export type DoctorInstallSource =
  'brew' | 'npm' | 'cargo' | 'mise' | 'asdf' | 'curlPipe' | 'system' | 'bundled' | 'unknown';

/**
 * Version + install-source readout for one binary behind an agent check.
 *
 * An AI-agent check may front two distinct binaries — the agent's own CLI
 * (`main`) and its ACP bridge (`bridge`) — each versioned independently. Only
 * `installSource` is populated on the cheap path; the freshness pass fills in
 * the rest. Note `updateAvailable` is suppressed (null) for self-updating
 * tools, so treat null as "no actionable update", never as "up to date".
 */
export interface AgentVersionInfo {
  installSource: DoctorInstallSource | null;
  installedVersion: string | null;
  latestVersion: string | null;
  updateAvailable: boolean | null;
  selfUpdating: boolean | null;
  /** Source-aware update command. Non-null only when an update is actionable. */
  updateCommand: string | null;
  /** 'updateMain' or 'updateBridge', matching this readout's slot. */
  updateFixType: 'updateMain' | 'updateBridge' | null;
  /** True when this binary is managed by Staged (resolved from the managed
   *  bridge shim dir rather than a user install). Stamped by the doctor
   *  crate alongside installSource === 'bundled'. */
  bundled: boolean | null;
}

export interface DoctorCheck {
  id: string;
  label: string;
  status: 'pass' | 'warn' | 'fail';
  message: string;
  fixUrl: string | null;
  fixCommand: string | null;
  fixType: DoctorFixType | null;
  path: string | null;
  bridgePath: string | null;
  rawOutput: string | null;
  authStatus: 'authenticated' | 'notAuthenticated' | 'notApplicable' | 'unknown' | null;
  /**
   * The provider's interactive login command whenever its binary resolved,
   * regardless of `authStatus` — a static capability, not doctor's verdict.
   * Unlike `fixCommand`, which is set only when the probe positively reported
   * a signed-out agent, this says a login *exists*: the probe can't see an
   * expired Claude token, so a live authentication failure has to be able to
   * offer one on a check the probe calls `authenticated`. `null` for providers
   * without a login command (Pi, Goose) and for non-agent checks.
   */
  loginCommand: string | null;
  /** Flat version fields mirror the bridge readout (else main) for compat. */
  installedVersion: string | null;
  latestVersion: string | null;
  updateAvailable: boolean | null;
  installSource: DoctorInstallSource | null;
  selfUpdating: boolean | null;
  /** Independent readout for the agent's own CLI (e.g. `claude`, `codex`). */
  main: AgentVersionInfo | null;
  /** Independent readout for the agent's ACP bridge (e.g. `claude-agent-acp`). */
  bridge: AgentVersionInfo | null;
}

export interface DoctorReport {
  checks: DoctorCheck[];
}

/** Run all system health checks (cheap path — no version freshness). */
export function runDoctor(): Promise<DoctorReport> {
  return invokeCommand('run_doctor');
}

/**
 * Re-run all checks with version freshness enabled. Slower (hits npm/brew/
 * crates.io/GitHub) — call this as a second pass after `runDoctor` so the base
 * report paints instantly while version/update info fills in.
 */
export function runDoctorFreshness(): Promise<DoctorReport> {
  return invokeCommand('run_doctor_freshness');
}

/**
 * Run a fix for a doctor check, identified by check ID and fix type.
 *
 * Resolves when the fix finishes. An `auth` fix is interactive, so the backend
 * runs it on a piped stdin and streams it exactly as `startDoctorLogin` does —
 * a caller that wants to show the sign-in URL or feed the code back should
 * prefer `startDoctorLogin`, which resolves as soon as the fix is running
 * rather than blocking until it ends.
 */
export function runDoctorFix(
  checkId: string,
  fixType: 'command' | 'bridge' | 'auth'
): Promise<void> {
  return invokeCommand('run_doctor_fix', { checkId, fixType });
}

/**
 * What `startDoctorLogin` did — began a login, or found one already running for
 * the check — and the run id of that login. The latter is not a failure: it is
 * the same subprocess the caller wanted, reachable under that run id through
 * `doctorLoginStatus`, the `doctor-login-output` stream and
 * `sendDoctorLoginCode`.
 *
 * The run id is the login's identity, not the check id. The backend allows one
 * login per check and releases the check's slot before the run's final event
 * goes out, so a fresh start can land between the two and then see the earlier
 * run's `done` under its own check id. Follow the run id instead.
 */
export interface DoctorLoginStart {
  outcome: 'started' | 'alreadyRunning';
  runId: string;
}

/**
 * Start an interactive login fix, resolving once it is running with the run id
 * its events carry. Its output and its completion are delivered through
 * `doctor-login-output` events.
 */
export function startDoctorLogin(checkId: string): Promise<DoctorLoginStart> {
  return invokeCommand('start_doctor_login', { checkId });
}

/**
 * Ask run `runId` of `checkId`'s login to stop, resolving with whether it was
 * found. Idempotent, and harmless when nothing is running; `false` also when a
 * newer run now holds the check's slot, which is left alone. The end arrives as
 * a `doctor-login-output` event with `done` and `cancelled` set — this only asks.
 */
export function cancelDoctorLogin(checkId: string, runId: string): Promise<boolean> {
  return invokeCommand('cancel_doctor_login', { checkId, runId });
}

export interface DoctorLoginStatus {
  running: boolean;
  /** The running login's run id, which its events carry. Null when not running. */
  runId: string | null;
  /** The last lines the login printed, oldest first. Empty when not running. */
  output: string[];
  /**
   * The `seq` the login's next line will carry; `output` covers the `seq`s from
   * `nextSeq - output.length` up to but excluding `nextSeq`. Counted per run.
   */
  nextSeq: number;
}

/**
 * Whether a login is running for `checkId`, under which run id, and what it has
 * printed so far — for a client that lost its record of the login (a web
 * refresh, a second client, a reloaded webview). Register the
 * `doctor-login-output` listener before calling this, then follow the run id it
 * names and merge that run's lines by `seq`: a line below `nextSeq` is in the
 * snapshot, one at or above it arrived after the snapshot.
 */
export function doctorLoginStatus(checkId: string): Promise<DoctorLoginStatus> {
  return invokeCommand('doctor_login_status', { checkId });
}

/**
 * Submit a line — in practice the authentication code the agent CLI asked for —
 * to run `runId` of a login started by `startDoctorLogin` or by `runDoctorFix`
 * with an `auth` fix type. Rejects, saying so, when that run has ended — even
 * if a newer login is running for the check, which does not get the code.
 */
export function sendDoctorLoginCode(checkId: string, runId: string, code: string): Promise<void> {
  return invokeCommand('send_doctor_login_code', { checkId, runId, code });
}

export interface DoctorLoginOutput {
  checkId: string;
  /** The run this event belongs to. Drop events from any run but the one followed. */
  runId: string;
  line: string | null;
  /**
   * Position of `line` in the login's output, from zero; on the final event,
   * the number of lines it printed. See `DoctorLoginStatus.nextSeq`.
   */
  seq: number;
  done: boolean;
  /** The login's failure. Null on a cancelled login, which is not a failure. */
  error: string | null;
  /** The login ended because `cancelDoctorLogin` was called on it. */
  cancelled: boolean;
}

/**
 * Run a source-aware update for a single readout (main CLI or ACP bridge).
 *
 * The backend re-derives the expected command for `(checkId, fixType)` and only
 * runs it if `command` matches, so this is not a raw-shell-exec path.
 */
export function runDoctorUpdate(
  checkId: string,
  fixType: 'updateMain' | 'updateBridge',
  command: string
): Promise<void> {
  return invokeCommand('run_doctor_update', { checkId, fixType, command });
}

// =============================================================================
// PR Status
// =============================================================================

/** Clear stale PR status fields for a branch (e.g. after a push invalidates them).
 *  Emits 'pr-status-cleared' event so the UI drops stale indicators immediately. */
export function clearBranchPrStatus(branchId: string): Promise<void> {
  return invokeCommand('clear_branch_pr_status', { branchId });
}

/** Refresh PR status for a specific branch. Emits 'pr-status-changed' event. */
export function refreshPrStatus(branchId: string): Promise<void> {
  return invokeCommand('refresh_pr_status', { branchId });
}

/** Refresh PR status for all branches with PRs. */
export function refreshAllPrStatuses(projectId: string): Promise<void> {
  return invokeCommand('refresh_all_pr_statuses', { projectId });
}

// ---------------------------------------------------------------------------
// PR poll scheduler — interest/hint commands
//
// The backend owns PR-polling cadence and concurrency. These commands feed it
// interest hints; the cadence, dedup, and failure backoff all live in the
// backend scheduler (see src-tauri/src/pr_poll_scheduler.rs).
//
// Interest is tracked per connected client, so every hint carries a `clientId`
// (see prPollingService.ts). The same id must also be sent on the WS connect
// query so the backend can correlate interest with disconnect.
// ---------------------------------------------------------------------------

/** Tell the backend which project this client has foregrounded/selected (→ selected tier). */
export function setForegroundProject(clientId: string, projectId: string | null): Promise<void> {
  return invokeCommand('set_foreground_project', { clientId, projectId });
}

/** Report this client's window focus to the backend. No focused client ⇒ polling pauses. */
export function setPrPollFocus(clientId: string, focused: boolean): Promise<void> {
  return invokeCommand('set_focus', { clientId, focused });
}

/** Mark whether a branch has pending CI checks for this client (→ pending tier for its project). */
export function setBranchPending(
  clientId: string,
  branchId: string,
  projectId: string,
  pending: boolean
): Promise<void> {
  return invokeCommand('set_branch_pending', { clientId, branchId, projectId, pending });
}

/** Nudge the backend to refresh a project's PR statuses now (folded into dedup). */
export function refreshPrStatusesNow(clientId: string, projectId: string): Promise<void> {
  return invokeCommand('refresh_now', { clientId, projectId });
}

/** Tell the backend this client has disconnected so its interest is dropped. */
export function disconnectPrPollClient(clientId: string): Promise<void> {
  return invokeCommand('disconnect_client', { clientId });
}

// =============================================================================
// Windows
// =============================================================================

/**
 * Open a new full-peer app window, optionally seeded with the opener's
 * selected project. Returns the new window's label.
 */
export function newWindow(seedProjectId: string | null): Promise<string> {
  return invokeCommand('new_window', { seedProjectId });
}

/**
 * One-shot read of the project this window was seeded with by its opener, if
 * any. Consumes the seed; only secondary (`win-*`) windows ever have one.
 */
export function takeWindowSeed(): Promise<string | null> {
  return invokeCommand('take_window_seed');
}

/**
 * Tell the backend this window's frontend has shown it. The backend records
 * the window as revealed and, if a `stagedctl project open` arrived while it
 * was still loading, brings it to the front now. Desktop only.
 */
export function noteWindowRevealed(): Promise<void> {
  return invokeCommand('note_window_revealed');
}

/** Claim process-wide ownership of the updater loop for the current window. */
export function claimUpdaterOwnership(): Promise<boolean> {
  return invokeCommand('claim_updater_ownership');
}

// =============================================================================
// Images
// =============================================================================

/** Upload a local image file and create a DB record for it. */
export function createImage(
  branchId: string | null,
  projectId: string,
  filePath: string,
  pending?: boolean
): Promise<Image> {
  if (!isTauri) {
    return Promise.reject(
      new Error('create_image is only available for desktop file paths; use createImageFromData')
    );
  }

  return invokeCommand('create_image', { branchId, projectId, filePath, pending });
}

/** Get the filesystem path for a stored image. */
export function getImagePath(imageId: string): Promise<string> {
  return invokeCommand('get_image_path', { imageId });
}

/** Delete an image record and its stored file. */
export function deleteImage(imageId: string): Promise<void> {
  return invokeCommand('delete_image', { imageId });
}

/** List all images for a branch. */
export function listBranchImages(branchId: string): Promise<Image[]> {
  return invokeCommand('list_branch_images', { branchId });
}

/**
 * Size and density of the raster images a note embeds, keyed by id. Ids that
 * are unknown, not raster images, or unreadable are absent. Rows from before
 * the dimensions were recorded are read from disk and filled in here.
 */
export function getMediaDimensions(imageIds: string[]): Promise<Record<string, ImageDimensions>> {
  return invokeCommand('get_media_dimensions', { imageIds });
}

/** Get the base64-encoded data URL for an image (or the PDF itself, for a PDF attachment). */
export function getImageData(imageId: string): Promise<string> {
  return invokeCommand('get_image_data', { imageId });
}

/**
 * Small preview of an attachment: the image itself, or for a PDF a PNG of its
 * first page (rendered once and cached by the backend).
 */
export function getAttachmentThumbnail(imageId: string): Promise<AttachmentThumbnail> {
  return invokeCommand('get_attachment_thumbnail', { imageId });
}

/** Load an image referenced by a tool result without creating an attachment. */
export function readImageFile(filePath: string): Promise<string> {
  return invokeCommand('read_image_file', { filePath });
}

/**
 * Data URL for a tool-result image the store projected to a
 * `<messageId>/<field>/<index>` ref. The web build loads
 * `/api/tool-images/…` directly instead (see `toolImageSource.ts`).
 */
export function getToolImage(
  messageId: number,
  field: 'output' | 'content',
  index: number
): Promise<string> {
  return invokeCommand('get_tool_image', { messageId, field, index });
}

/**
 * The bodies behind a tool row's `$deferred` markers. The web build fetches
 * `/api/tool-bodies/{messageId}` directly instead (see `toolBodySource.ts`).
 */
export function getToolCallBody(messageId: number): Promise<ToolCallBody> {
  return invokeCommand('get_tool_call_body', { messageId });
}

/** Create an image from base64-encoded data (browser file input / clipboard paste). */
export function createImageFromData(
  branchId: string | null,
  projectId: string,
  filename: string,
  mimeType: string,
  data: string,
  pending?: boolean
): Promise<Image> {
  return invokeCommand('create_image_from_data', {
    branchId,
    projectId,
    filename,
    mimeType,
    data,
    pending,
  });
}

// =============================================================================
// Repo Badges
// =============================================================================

/** Fetch all repo badges from the store. */
export function getAllRepoBadges(
  options: ForceRefreshOptions = {}
): Promise<SwrResult<import('./types').RepoBadge[]>> {
  return cachedCommand('get_all_repo_badges', undefined, {
    ttl: 5 * 60_000,
    bypassRead: options.force,
  });
}

/** Ensure badges exist for the given (githubRepo, subpath) pairs.
 *  Generates missing badges (fallback names + hues) and returns all requested. */
export function ensureRepoBadges(
  repos: [string, string][],
  provider?: string
): Promise<import('./types').RepoBadge[]> {
  return invokeCommand('ensure_repo_badges', { repos, provider: provider ?? null });
}

/** A repo badge's saves and its delete share one order. */
function repoBadgeWriteKey(githubRepo: string, subpath: string): string {
  return `repo-badge:${githubRepo}\u0000${subpath}`;
}

/**
 * Update the short name and hue of an existing repo badge.
 *
 * A badge's saves are sent in order (see {@link writeOrder}): the settings
 * panel saves on every keystroke without awaiting, each save carries the
 * whole name and hue, and the last one to land stays.
 */
export function updateRepoBadge(
  githubRepo: string,
  subpath: string,
  shortName: string,
  hue: number
): Promise<import('./types').RepoBadge> {
  return writeOrder.run(repoBadgeWriteKey(githubRepo, subpath), () =>
    invokeCommand('update_repo_badge', { githubRepo, subpath, shortName, hue })
  );
}

/**
 * Sent behind the badge's saves (see {@link writeOrder}), so a save still in
 * flight cannot land after the delete and fail on the missing badge.
 */
export function deleteRepoBadge(githubRepo: string, subpath: string): Promise<void> {
  return writeOrder.run(repoBadgeWriteKey(githubRepo, subpath), () =>
    invokeCommand('delete_repo_badge', { githubRepo, subpath })
  );
}

// =============================================================================
// Project Tags
// =============================================================================
//
// Every write publishes `tags-changed` (never `project-changed`), and drops
// the one argless `get_tag_state` cache key before returning, so a read
// issued after the write resolves never sees a pre-write snapshot.

/**
 * Send a tag write behind every tag write sent before it (see
 * {@link writeOrder}). `tagActions` queues catalog edits and each project's
 * assignments separately, and nothing there orders one queue against the
 * other: an assignment still in flight when its tag is moved into a group, or
 * deleted, depends on which lands first. As synchronous commands they landed
 * in the order sent, and one key for all twelve keeps that.
 */
function tagWrite<T = void>(command: string, args: Record<string, unknown>): Promise<T> {
  return writeOrder.run('tags', () => invokeCommand<T>(command, args));
}

/** The tag catalog and every project's tags. */
export function getTagState(options: ForceRefreshOptions = {}): Promise<SwrResult<TagState>> {
  return cachedCommand('get_tag_state', undefined, {
    ttl: 5 * 60_000,
    bypassRead: options.force,
  });
}

/** Append a group, with its initial tags in the order given. */
export async function createTagGroup(name: string, tags: NewTag[] = []): Promise<TagGroup> {
  const group = await tagWrite<TagGroup>('create_tag_group', { name, tags });
  await invalidateCache('get_tag_state');
  return group;
}

export async function renameTagGroup(groupId: string, name: string): Promise<void> {
  await tagWrite('rename_tag_group', { groupId, name });
  await invalidateCache('get_tag_state');
}

/** Make a group the icon group, or turn the icon group off with null. */
export async function setIconTagGroup(groupId: string | null): Promise<void> {
  await tagWrite('set_icon_tag_group', { groupId });
  await invalidateCache('get_tag_state');
}

/** Pin a group's board to the projects sidebar, or unpin it. */
export async function setTagGroupSidebar(groupId: string, shown: boolean): Promise<void> {
  await tagWrite('set_tag_group_sidebar', { groupId, shown });
  await invalidateCache('get_tag_state');
}

/** Reorder groups; `groupIds` must name every group exactly once. */
export async function reorderTagGroups(groupIds: string[]): Promise<void> {
  await tagWrite('reorder_tag_groups', { groupIds });
  await invalidateCache('get_tag_state');
}

export async function deleteTagGroup(groupId: string, mode: DeleteTagGroupMode): Promise<void> {
  await tagWrite('delete_tag_group', { groupId, mode });
  await invalidateCache('get_tag_state');
}

/**
 * Append a tag to a group, or to the ungrouped tags. With `assignProjectId`
 * the new tag is assigned in the same transaction (replacing the project's
 * tag in that group).
 */
export async function createTag(input: {
  name: string;
  groupId?: string | null;
  color?: TagColor | null;
  icon?: string | null;
  assignProjectId?: string | null;
}): Promise<Tag> {
  const tag = await tagWrite<Tag>('create_tag', {
    name: input.name,
    groupId: input.groupId ?? null,
    color: input.color ?? null,
    icon: input.icon ?? null,
    assignProjectId: input.assignProjectId ?? null,
  });
  await invalidateCache('get_tag_state');
  return tag;
}

/** Replace a tag's name, colour and icon (no patch semantics). */
export async function updateTag(
  tagId: string,
  value: { name: string; color: TagColor; icon: string | null }
): Promise<void> {
  await tagWrite('update_tag', { tagId, ...value });
  await invalidateCache('get_tag_state');
}

/** Move a tag to `index` within a group (or ungrouped, with null). */
export async function moveTag(tagId: string, groupId: string | null, index: number): Promise<void> {
  await tagWrite('move_tag', { tagId, groupId, index });
  await invalidateCache('get_tag_state');
}

export async function deleteTag(tagId: string): Promise<void> {
  await tagWrite('delete_tag', { tagId });
  await invalidateCache('get_tag_state');
}

/** Replace a project's tag in a group, or clear it with null. Idempotent. */
export async function setProjectGroupTag(
  projectId: string,
  groupId: string,
  tagId: string | null
): Promise<void> {
  await tagWrite('set_project_group_tag', { projectId, groupId, tagId });
  await invalidateCache('get_tag_state');
}

/** Add or remove one tag. Adding a grouped tag replaces its siblings. Idempotent. */
export async function setProjectTagAssigned(
  projectId: string,
  tagId: string,
  assigned: boolean
): Promise<void> {
  await tagWrite('set_project_tag_assigned', { projectId, tagId, assigned });
  await invalidateCache('get_tag_state');
}

// =============================================================================
// Pinned Repos
// =============================================================================

/** Pin a repo badge so it appears prominently in the home screen and sidebar. */
export function pinRepo(githubRepo: string, subpath: string): Promise<void> {
  return invokeCommand('pin_repo', { githubRepo, subpath });
}

/** Unpin a repo badge. */
export function unpinRepo(githubRepo: string, subpath: string): Promise<void> {
  return invokeCommand('unpin_repo', { githubRepo, subpath });
}

/**
 * Bulk-update pin sort order from an ordered list of [githubRepo, subpath] keys.
 *
 * Reorders are sent one at a time (see {@link writeOrder}): each carries the
 * whole order, so of two drops in a row the first must not land last.
 */
export function reorderPinnedRepos(orderedKeys: [string, string][]): Promise<void> {
  return writeOrder.run('pinned-repos', () =>
    invokeCommand('reorder_pinned_repos', { orderedKeys })
  );
}

/** List all repo badges ordered: pinned first by sort order, then unpinned by project count. */
export function listReposForHome(): Promise<import('./types').RepoHomeItem[]> {
  return invokeCommand('list_repos_for_home');
}

/** Store the detected default branch for a repo badge. */
export function setRepoDefaultBranch(
  githubRepo: string,
  subpath: string,
  defaultBranch: string
): Promise<void> {
  return invokeCommand('set_repo_default_branch', { githubRepo, subpath, defaultBranch });
}

/** Get the commit timeline for a repo's default branch from its local clone. */
export function getRepoDefaultBranchTimeline(
  githubRepo: string,
  subpath: string,
  limit?: number
): Promise<import('./types').RepoDefaultBranchTimeline> {
  return invokeCommand('get_repo_default_branch_timeline', { githubRepo, subpath, limit });
}

/** Clone a repo locally that has only been used remotely, then detect its default branch. */
export function cloneRepoLocally(githubRepo: string): Promise<string> {
  return invokeCommand('clone_repo_locally', { githubRepo });
}

/** Resolve the absolute filesystem path where a repo's local clone lives. */
export function getRepoClonePath(githubRepo: string): Promise<string> {
  return invokeCommand('get_repo_clone_path', { githubRepo });
}
