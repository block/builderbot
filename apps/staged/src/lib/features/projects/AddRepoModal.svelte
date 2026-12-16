<!--
  AddRepoModal.svelte - Modal for adding a repository to an existing project,
  or another branch of a repository the project already has

  Wraps RepoConfigForm in a dialog overlay with an "Add" action button.

  Picking a repo + subpath the project lacks attaches the repository. Picking
  one it has switches the form to adding a branch: the title and the button
  say so, the form names the branches the repository has here, and a branch
  or pull request is required, since the name inferred from the project's
  went to the repository's first branch. The picker lists the project's
  repos after the ones it lacks and marks them "in project", so its ⌘1–⌘9
  still pick the repos they did while attached repos were left out. A remote
  project's workspace has one checkout per repository, so there an attached
  repo is left out of the picker and refused, as before.

  A card's "New Branch on Top…" opens it on the card's repository with the
  card's branch as the base (`stackOn`). The form has no base field: the
  base is said in a line under it and sent with the branch. A pull request
  picked there keeps the base GitHub has for it, and the dialog is titled
  "Add Branch" when that is another branch.
-->
<script lang="ts">
  import { untrack } from 'svelte';
  import { slide } from 'svelte/transition';
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';
  import Spinner from '../../shared/Spinner.svelte';
  import RepoConfigForm from './RepoConfigForm.svelte';
  import type { Branch, ProjectRepo, PullRequest } from '../../types';
  import type { RepoSelection } from '../../shared/githubUrl';
  import {
    addBranchBlocker,
    attachedRepoFor,
    branchNamesOnRepo,
    branchNamesPhrase,
    inProjectRepoKeys,
    normalizeSubpath,
    stackOnBase,
    type StackOn,
  } from './repoBranches';

  interface Props {
    open: boolean;
    /** The project's repo rows. Picking one of them adds a branch to it. */
    attachedRepos?: ProjectRepo[];
    /** The project's branches: the names an attached repo already has. */
    branches?: Branch[];
    /** Whether the project can take another branch of a repository it has.
     *  False for a remote project, where an attached repo is refused. */
    canAddBranch?: boolean;
    /** A repo to open the form on, as a branch card's "Add Branch" does. */
    initialRepo?: RepoSelection | null;
    /** The project branch a branch added to its repo row goes on top of: the
     *  base it is given. It applies while the form is on that repo row. */
    stackOn?: StackOn | null;
    /** A repository the project lacks was chosen. */
    onAdded: (selection: RepoSelection) => void;
    /** A branch was chosen for `repo`, a repo row the project has. The
     *  selection's `branchName` is set. */
    onBranchAdded?: (repo: ProjectRepo, selection: RepoSelection) => void;
    onClose: () => void;
  }

  let {
    open,
    attachedRepos = [],
    branches = [],
    canAddBranch = true,
    initialRepo = null,
    stackOn = null,
    onAdded,
    onBranchAdded,
    onClose,
  }: Props = $props();

  let selectedRepo = $state<string | null>(null);
  let headRepo = $state<string | null>(null);
  let subpath = $state('');
  let branchName = $state('');
  let isNewBranch = $state(false);
  let matchedPr = $state<PullRequest | null>(null);
  let defaultBranch = $state<string | null>(null);
  let saving = $state(false);
  let error = $state<string | null>(null);
  let repoConfigApi = $state<
    | {
        waitForSubpathValidation: () => Promise<{ valid: boolean; error?: string }>;
        selectRepo: (selection: RepoSelection) => void;
        reset: () => void;
      }
    | undefined
  >(undefined);

  /** The repo row the form's repo + subpath names, when the project has it. */
  const attachedRepo = $derived(
    selectedRepo ? attachedRepoFor(attachedRepos, selectedRepo, subpath) : null
  );
  /** The form adds a branch to `attachedRepo`, not a repository. */
  const addingBranch = $derived(canAddBranch && attachedRepo !== null);
  /** The base a branch added to the parent's repo row gets, with the line
   *  that says it. Its `onTop` is false for a pull request that targets
   *  another branch: that one is added on its own base, as a plain branch. */
  const onTop = $derived(
    stackOn && addingBranch && attachedRepo?.id === stackOn.projectRepoId
      ? stackOnBase(stackOn, matchedPr)
      : null
  );
  const branchModeHint = $derived.by(() => {
    if (!addingBranch || !attachedRepo) return null;
    if (onTop) return onTop.hint;
    const has = branchNamesPhrase(branchNamesOnRepo(attachedRepo.id, branches));
    const label = attachedRepo.subpath
      ? `${attachedRepo.githubRepo}/${attachedRepo.subpath}`
      : attachedRepo.githubRepo;
    return has
      ? `This project already has ${label}, with ${has}. This adds another branch of it, in its own worktree.`
      : `This project already has ${label}. This adds a branch of it, in its own worktree.`;
  });
  /** Why the chosen branch can't be added, said before the app refuses it. */
  const branchBlocker = $derived(
    addingBranch && attachedRepo && branchName.trim()
      ? addBranchBlocker(
          { branchName, prNumber: matchedPr?.number },
          attachedRepo,
          attachedRepos,
          branches
        )
      : null
  );
  const submitDisabled = $derived(
    !selectedRepo || saving || (addingBranch && (!branchName.trim() || branchBlocker !== null))
  );
  // A project that can't take a second branch keeps its repos out of the
  // search results and the recent chips.
  const excludeRepos = $derived(
    canAddBranch
      ? undefined
      : new Set(attachedRepos.map((repo) => `${repo.githubRepo}\x00${repo.subpath ?? ''}`))
  );

  // A project that can take one lists its repos after the ones it lacks,
  // marked as in the project: picking one adds a branch.
  const inProjectRepos = $derived(canAddBranch ? inProjectRepoKeys(attachedRepos) : undefined);

  /** The repo the form opens on, until the form is there to take it. */
  let preselect = $state<RepoSelection | null>(null);

  // The modal stays mounted across open/close cycles, so its state survives.
  // Reset everything on the rising edge of `open` (false -> true) — not on
  // close — so the dialog's exit animation still plays with its final contents.
  let wasOpen = false;
  $effect(() => {
    if (!open) preselect = null;
    if (open && !wasOpen) {
      selectedRepo = null;
      headRepo = null;
      subpath = '';
      branchName = '';
      isNewBranch = false;
      matchedPr = null;
      defaultBranch = null;
      saving = false;
      error = null;
      repoConfigApi?.reset();
      preselect = untrack(() => initialRepo);
    }
    wasOpen = open;
  });

  // The form mounts with the dialog and clears its api when it goes, so the
  // api here is always the mounted form's. It can arrive before or after the
  // reset above; the preselected repo is handed over once both have happened.
  $effect(() => {
    const selection = preselect;
    const api = repoConfigApi;
    if (!open || !selection || !api) return;
    preselect = null;
    untrack(() => api.selectRepo(selection));
  });

  // Clear error when user edits the subpath or the branch
  $effect(() => {
    subpath;
    branchName;
    error = null;
  });

  async function handleAdd() {
    if (!selectedRepo || submitDisabled) return;

    saving = true;
    error = null;

    try {
      // Validate subpath if non-empty
      if (subpath.trim() && repoConfigApi) {
        const validation = await repoConfigApi.waitForSubpathValidation();
        if (!validation.valid) {
          error = validation.error ?? 'Invalid path in repo';
          saving = false;
          return;
        }
      }

      const normalizedSubpath = normalizeSubpath(subpath) || undefined;
      const normalizedBranch = branchName.trim() || undefined;
      const prNumber = matchedPr?.number ?? undefined;
      const selection: RepoSelection = {
        nameWithOwner: selectedRepo,
        branchName: normalizedBranch,
        subpath: normalizedSubpath,
        prNumber,
        defaultBranch: matchedPr?.baseRef ?? defaultBranch ?? undefined,
        headRepo: headRepo ?? undefined,
        prTitle: matchedPr?.title,
        prBody: matchedPr?.body,
      };

      // Read again after the wait on the subpath check above.
      const repo = attachedRepoFor(attachedRepos, selectedRepo, normalizedSubpath);
      if (repo && canAddBranch && stackOn && repo.id === stackOn.projectRepoId) {
        selection.defaultBranch = stackOnBase(stackOn, matchedPr).base;
      }
      if (repo && !canAddBranch) {
        error =
          'This repo + subpath is already in the project. A remote project cannot have another branch of it: its workspace has one checkout per repository.';
        saving = false;
        return;
      }
      if (repo) {
        // The button is off until a branch is chosen and free; this holds a
        // Return that got here while that was still being worked out.
        const blocker = normalizedBranch
          ? addBranchBlocker(
              { branchName: normalizedBranch, prNumber },
              repo,
              attachedRepos,
              branches
            )
          : 'Choose a pull request or name a branch to add.';
        if (blocker) {
          error = blocker;
          saving = false;
          return;
        }
        // The branch goes on the row as the project has it, whatever case
        // the picker spelled the repository in.
        onBranchAdded?.(repo, {
          ...selection,
          nameWithOwner: repo.githubRepo,
          subpath: repo.subpath ?? undefined,
        });
      } else {
        onAdded(selection);
      }
      onClose();
    } catch (e) {
      if (typeof e === 'string') {
        error = e;
      } else if (e instanceof Error) {
        error = e.message;
      } else {
        error = String(e);
      }
      saving = false;
    }
  }

  function handleSubmit(e: SubmitEvent) {
    e.preventDefault();
    handleAdd();
  }
</script>

<Dialog.Root {open} onOpenChange={(v) => !v && onClose()}>
  <!-- Full screen on a phone, the form is the dialog's scrolling row (see
       the `[data-full-screen]` rule below). -->
  <Dialog.Content class="sm:max-w-[460px] gap-3.5 mobile:grid-rows-[auto_minmax(0,1fr)]">
    <Dialog.Header>
      <Dialog.Title>
        {onTop?.onTop ? 'New Branch on Top' : addingBranch ? 'Add Branch' : 'Add Repository'}
      </Dialog.Title>
    </Dialog.Header>

    <form class="add-repo-form flex flex-col gap-3.5" onsubmit={handleSubmit}>
      <RepoConfigForm
        bind:selectedRepo
        bind:headRepo
        bind:subpath
        bind:branchName
        bind:isNewBranch
        bind:matchedPr
        bind:defaultBranch
        bind:api={repoConfigApi}
        {excludeRepos}
        {inProjectRepos}
        branchRequired={addingBranch}
        autofocus
      />

      {#if branchModeHint}
        <div class="branch-mode-hint" transition:slide={{ duration: 150 }}>{branchModeHint}</div>
      {/if}

      {#if error ?? branchBlocker}
        <div class="error-message" transition:slide={{ duration: 150 }}>
          {error ?? branchBlocker}
        </div>
      {/if}

      <!-- Last row: clear of the home indicator when full screen (see dialog-content). -->
      <div class="flex justify-end gap-2 pb-[var(--dialog-safe-bottom,0px)]">
        <Button
          type="submit"
          variant="outline"
          class="w-full mobile:h-[44px]"
          disabled={submitDisabled}
        >
          {#if saving}
            <span class="inline-flex items-center gap-1.5">
              <Spinner size={14} />
              <span>Adding...</span>
            </span>
          {:else}
            {addingBranch ? 'Add Branch' : 'Add'}
          {/if}
        </Button>
      </div>
    </form>
  </Dialog.Content>
</Dialog.Root>

<style>
  /* With the on-screen keyboard up the dialog shrinks to what is visible
     above it; the form scrolls so Add and the repo chips stay reachable
     (as in NewProjectForm). */
  :global([data-full-screen]) .add-repo-form {
    min-height: 0;
    overflow-y: auto;
    overscroll-behavior: contain;
  }

  .branch-mode-hint {
    color: var(--text-muted);
    font-size: var(--size-xs);
    line-height: 1.45;
    overflow-wrap: anywhere;
  }

  .error-message {
    color: var(--ui-danger);
    font-size: var(--size-xs);
  }
</style>
