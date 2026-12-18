// Re-export helper from shared package
export { fileSummaryPath } from '@builderbot/diff-viewer/state';
export type { DiffViewerState as SharedDiffViewerState } from '@builderbot/diff-viewer/state';

import * as commands from '../../api/commands';
import { invalidateCacheByArgs, type SwrResult } from '../../cache';
import type { DiffScope } from '../../commands';
import type { Branch, FileDiff, FileDiffSummary } from '../../types';
import { fileSummaryPath as sharedFileSummaryPath } from '@builderbot/diff-viewer/state';
import { watchBranchBase } from './branchBaseWatch';

export interface DiffViewerState {
  branchId: string;
  /**
   * The branch as last read: when the viewer opened, and after each change
   * to it. `null` until the first read lands. Its base is the one the
   * branch-scope diff is taken against.
   */
  branch: Branch | null;
  commitSha: string | null;
  scope: DiffScope;
  files: FileDiffSummary[];
  diffCache: Map<string, FileDiff>;
  selectedFile: string | null;
  loading: boolean;
  loadingFile: string | null;
  error: string | null;
}

export interface DiffViewerOptions {
  /**
   * Runs before a branch-scope diff is read again because the branch's base
   * changed, and is awaited. For saving what the reload could drop: an open
   * comment editor on a file the new diff no longer has.
   */
  beforeBaseReload?: () => Promise<unknown>;
  /** The branch's base changed. Runs whatever the scope, before any reload. */
  onBaseChanged?: (branch: Branch, previousBase: string) => void;
}

/**
 * Create a reactive diff viewer state instance, pre-bound to Staged's Tauri commands.
 *
 * The instance watches its branch (`branchBaseWatch.ts`) and reads a
 * branch-scope diff again when the branch's base changes. Call `dispose`
 * when the viewer closes.
 */
export function createDiffViewerState(
  branchId: string,
  scope: DiffScope,
  commitSha?: string,
  options: DiffViewerOptions = {}
) {
  const state: DiffViewerState = $state({
    branchId,
    branch: null,
    commitSha: commitSha ?? null,
    scope,
    files: [],
    diffCache: new Map(),
    selectedFile: null,
    loading: true,
    loadingFile: null,
    error: null,
  });

  let selectionGeneration = 0;
  let contextGeneration = 0;

  async function loadFiles(generation: number): Promise<void> {
    state.loading = true;
    state.error = null;

    try {
      const { data: response, revalidating } = await commands.getDiffFiles(
        state.branchId,
        state.commitSha ?? undefined,
        state.scope
      );
      if (generation !== contextGeneration) return;

      applyDiffFilesResponse(response);
      if (state.files.length > 0) {
        await selectFile(sharedFileSummaryPath(state.files[0]));
      }
      if (generation === contextGeneration) {
        state.loading = false;
      }

      if (revalidating) {
        const fresh = await revalidating;
        if (generation !== contextGeneration) return;
        applyDiffFilesResponse(fresh);
      }
    } catch (e) {
      if (generation !== contextGeneration) return;
      state.error = e instanceof Error ? e.message : String(e);
      state.files = [];
    } finally {
      if (generation === contextGeneration) {
        state.loading = false;
      }
    }
  }

  function applyDiffFilesResponse(response: { commitSha: string; files: FileDiffSummary[] }) {
    state.commitSha = response.commitSha;
    state.files = response.files;
  }

  async function selectFile(path: string | null): Promise<void> {
    const thisGeneration = ++selectionGeneration;
    state.selectedFile = path;

    if (path && !state.diffCache.has(path)) {
      await loadFileDiff(path);
      if (selectionGeneration !== thisGeneration) return;
    }
  }

  async function loadFileDiff(path: string): Promise<FileDiff | null> {
    if (!state.commitSha) return null;

    const cached = state.diffCache.get(path);
    if (cached) return cached;

    state.loadingFile = path;
    const commitSha = state.commitSha;
    const generation = contextGeneration;

    try {
      const { data: diff, revalidating } = await commands.getFileDiff(
        state.branchId,
        commitSha,
        state.scope,
        path
      );
      if (generation !== contextGeneration) return null;
      const newCache = new Map(state.diffCache);
      newCache.set(path, diff);
      state.diffCache = newCache;

      if (revalidating) {
        revalidating
          .then((fresh) => {
            if (generation !== contextGeneration) return;
            const next = new Map(state.diffCache);
            next.set(path, fresh);
            state.diffCache = next;
          })
          .catch(() => {});
      }
      return diff;
    } catch (e) {
      if (generation !== contextGeneration) return null;
      console.error(`Failed to load diff for ${path}:`, e);
      return null;
    } finally {
      if (generation === contextGeneration) {
        state.loadingFile = null;
      }
    }
  }

  function getCurrentDiff(): FileDiff | null {
    if (!state.selectedFile) return null;
    return state.diffCache.get(state.selectedFile) ?? null;
  }

  async function switchContext(
    newScope: 'branch' | 'commit',
    newCommitSha?: string
  ): Promise<void> {
    const generation = ++contextGeneration;
    state.scope = newScope;
    state.commitSha = newCommitSha ?? null;
    state.diffCache = new Map();
    state.selectedFile = null;
    state.loadingFile = null;
    state.files = [];
    state.error = null;
    await loadFiles(generation);
  }

  /**
   * Read the current context again in place: its file list, and the diff of
   * the file on screen. For a context whose answer changed under the viewer
   * without the viewer asking for another one, which is a branch-scope diff
   * after the branch's base changed.
   *
   * Unlike `switchContext`, nothing is emptied first. The list and the
   * diffs on screen stay until the new list and the selected file's new
   * diff are both in hand, and are then replaced together. So the viewer
   * goes from one whole diff to the other, never through a list from one
   * base with files from another. The file selected at that point stays
   * selected when the new list has it; otherwise the first file is.
   *
   * Loads still in flight for the old answer are dropped (they carry the
   * generation they started under). The transport's cached copies for the
   * branch are dropped before anything is read, and a cached copy that is
   * served all the same is passed over for the read that revalidates it,
   * so nothing shown is from before the change.
   */
  async function reloadContext(): Promise<void> {
    const generation = ++contextGeneration;
    // A file load of the old generation never clears this itself.
    state.loadingFile = null;
    state.error = null;

    try {
      await Promise.all([
        invalidateCacheByArgs('get_diff_files', { branchId: state.branchId }),
        invalidateCacheByArgs('get_file_diff', { branchId: state.branchId }),
      ]);
      if (generation !== contextGeneration) return;
      const response = await fresh(
        commands.getDiffFiles(state.branchId, state.commitSha ?? undefined, state.scope)
      );
      if (generation !== contextGeneration) return;

      const inNewList = (path: string | null): path is string =>
        path !== null && response.files.some((file) => sharedFileSummaryPath(file) === path);

      const reloaded = new Map<string, FileDiff>();
      const onScreen = state.selectedFile;
      if (inNewList(onScreen)) {
        try {
          const diff = await fresh(
            commands.getFileDiff(state.branchId, response.commitSha, state.scope, onScreen)
          );
          if (generation !== contextGeneration) return;
          reloaded.set(onScreen, diff);
        } catch (e) {
          if (generation !== contextGeneration) return;
          // Left out of the new cache: selecting the file below asks again.
          console.error(`Failed to reload diff for ${onScreen}:`, e);
        }
      }

      applyDiffFilesResponse(response);
      state.diffCache = reloaded;
      // The selection may have moved while the two reads were out.
      const selected = inNewList(state.selectedFile)
        ? state.selectedFile
        : response.files.length > 0
          ? sharedFileSummaryPath(response.files[0])
          : null;
      state.loading = false;
      await selectFile(selected);
    } catch (e) {
      if (generation !== contextGeneration) return;
      state.error = e instanceof Error ? e.message : String(e);
      state.files = [];
      state.diffCache = new Map();
    } finally {
      // The first load may still have been out, and was dropped above.
      if (generation === contextGeneration) {
        state.loading = false;
      }
    }
  }

  /** What the backend says now: the revalidating read when there is one. */
  async function fresh<T>(read: Promise<SwrResult<T>>): Promise<T> {
    const { data, revalidating } = await read;
    return revalidating ? await revalidating : data;
  }

  // Follows only the newest base: a second change while the first reload is
  // being prepared supersedes it.
  let baseChangeGeneration = 0;

  async function handleBaseChanged(branch: Branch, previousBase: string): Promise<void> {
    const thisChange = ++baseChangeGeneration;
    options.onBaseChanged?.(branch, previousBase);
    // A commit is diffed against its parent and the worktree against HEAD:
    // neither reads the base. Switching to the branch scope later reads the
    // list fresh.
    if (state.scope !== 'branch') return;
    try {
      await options.beforeBaseReload?.();
    } catch (e) {
      console.warn('Failed to prepare the diff for its new base:', e);
    }
    if (thisChange !== baseChangeGeneration || state.scope !== 'branch') return;
    await reloadContext();
  }

  const stopWatchingBranch = watchBranchBase(branchId, {
    onBranch: (branch) => {
      state.branch = branch;
    },
    onBaseChanged: (branch, previousBase) => {
      void handleBaseChanged(branch, previousBase);
    },
  });

  loadFiles(contextGeneration);

  return {
    state,
    selectFile,
    loadFileDiff,
    getCurrentDiff,
    switchContext,
    reloadContext,
    /** Stop watching the branch. The state is not read again after this. */
    dispose: stopWatchingBranch,
  };
}
