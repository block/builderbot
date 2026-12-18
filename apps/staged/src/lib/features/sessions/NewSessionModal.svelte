<!--
  NewSessionModal.svelte — Start a new branch session or project note session

  A focused modal with a prompt textarea. The mode (commit/note/review) is
  switchable via a clickable dropdown in the header for branch sessions. Project
  note sessions keep a fixed note mode and show a simple "Project note" header.
  On close, returns whatever text was typed and the mode that text belongs to
  so the caller can restore state if the user re-opens the modal.

  Props:
    branch        — the branch to create a session on, for branch sessions
    project       — the project to create a note session on, for project sessions
    mode          — 'commit', 'note', or 'review' (initial mode)
    repoLabel     — optional repo label for display (githubRepo + subpath)
    initialPrompt — pre-fill the textarea (e.g. from a previous close)
    onClose       — called with { prompt, mode, imageIds } when dismissed
    onSubmit      — called with { prompt, mode, imageIds, provider, acpConfigSelection, commitMode } when submit is pressed

  A branch commit session can be asked to run in parallel (the "Run in
  parallel" switch): it implements in a private worktree beside the branch's
  other work and lands through the branch's queue. `commitMode` is
  'independent' on such a submit and absent otherwise.
-->
<script lang="ts">
  import X from '@lucide/svelte/icons/x';
  import GitCommitVertical from '@lucide/svelte/icons/git-commit-vertical';
  import FileText from '@lucide/svelte/icons/file-text';
  import FileSearch from '@lucide/svelte/icons/file-search';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import { onDestroy, tick, untrack } from 'svelte';
  import Spinner from '../../shared/Spinner.svelte';
  import RepoLabel from '../../shared/RepoLabel.svelte';
  import type {
    AcpConfigSelection,
    Branch,
    BranchSessionType,
    CommitMode,
    HashtagItem,
    Project,
    BranchRepoLabel,
  } from '../../types';
  import AcpConfigPicker from '../agents/AcpConfigPicker.svelte';
  import type { AcpConfigPickerSelection } from '../agents/acpConfigSelection';
  import { agentState } from '../agents/agent.svelte';
  import ImageAttachment from './ImageAttachment.svelte';
  import ParallelSessionSwitch from './ParallelSessionSwitch.svelte';
  import { parallelUnavailableReason } from './parallelSession';
  import HashtagInput from './HashtagInput.svelte';
  import { buildBranchHashtagItems } from './hashtagItems';
  import {
    foldSnippetsIntoPrompt,
    insertedText,
    snippetLabel,
    type TextSnippet,
  } from './sessionModalHelpers';
  import * as Dialog from '$lib/components/ui/dialog';
  import {
    createDialogWidth,
    NEW_SESSION_DIALOG_MIN_WIDTH,
    NEW_SESSION_DIALOG_WIDTH_KEY,
  } from '$lib/components/ui/dialog/dialogWidth.svelte';
  import { Button } from '$lib/components/ui/button';
  import { subscribeDragDrop } from '../branches/dragDrop';
  import {
    isImageAttachmentFile,
    isMaybeTextFile,
    insertFilePathsAtCursor,
  } from '../branches/branchCardHelpers';
  import { createImage } from '../../commands';
  import { readClipboardText } from '../../transport';
  import { viewport } from '../../shared/viewport.svelte';
  import { autofocusOnOpen } from '../../shared/focusAfterDialogEnter';
  import { isMac } from '../keyboard/shortcuts';

  interface Props {
    open: boolean;
    branch?: Branch;
    project?: Project;
    mode?: BranchSessionType;
    repoLabel?: BranchRepoLabel | null;
    /**
     * The project has other branches of `branch`'s repo. The header then
     * names the branch beside the repo, which alone no longer says where the
     * session runs.
     */
    hasSiblingBranches?: boolean;
    hashtagItems?: HashtagItem[];
    initialPrompt?: string;
    initialImageIds?: string[];
    /** When true, the initial prompt is a suggestion — select text according to prefillSelection. */
    prefilled?: boolean;
    /** Which part of the initial prompt should be selected when prefilled is true. */
    prefillSelection?: 'all' | 'last-line';
    /** Commit-mode prefill text — used when switching to commit mode with no user draft. */
    commitPrefill?: string;
    /** Note-mode prefill text — used when switching to note mode with no user draft. */
    notePrefill?: string;
    remote?: boolean;
    submitDisabledReason?: string | null;
    /** When true, the session will be queued rather than started immediately. */
    willQueue?: boolean;
    /**
     * Mode-aware queue state for callers that allow switching session types.
     * `commitMode` is 'independent' while the "Run in parallel" switch is on:
     * such a session asks for a parallel slot, not for the branch's worktree,
     * so it can start while the branch is busy.
     */
    willQueueForMode?: (mode: BranchSessionType, commitMode: CommitMode) => boolean;
    onClose: (draft: { prompt: string; mode: BranchSessionType; imageIds: string[] }) => void;
    onSubmit: (data: {
      prompt: string;
      mode: BranchSessionType;
      imageIds: string[];
      provider?: string;
      acpConfigSelection?: AcpConfigSelection | null;
      /** 'independent' when the session was asked to run in parallel; absent otherwise. */
      commitMode?: CommitMode;
    }) => void;
    onDraftChange?: (
      draft: { prompt: string; mode: BranchSessionType; imageIds: string[] },
      opts?: { immediate?: boolean }
    ) => void | Promise<void>;
    loadDraftForMode?: (mode: BranchSessionType) => Promise<string | null>;
  }

  let {
    open,
    branch = undefined,
    project = undefined,
    mode = 'note',
    repoLabel = null,
    hasSiblingBranches = false,
    hashtagItems: providedHashtagItems,
    initialPrompt = '',
    initialImageIds = [],
    prefilled = false,
    prefillSelection = 'all',
    commitPrefill = '',
    notePrefill = '',
    remote = false,
    submitDisabledReason = null,
    willQueue = false,
    willQueueForMode,
    onClose,
    onSubmit,
    onDraftChange,
    loadDraftForMode,
  }: Props = $props();

  let prompt = $state('');
  let currentMode = $state<BranchSessionType>('commit');
  let starting = $state(false);
  let initialized = false;
  let textareaEl: HTMLElement | null = $state(null);
  let acpPickerSelection = $state<AcpConfigPickerSelection>({
    providerId: null,
    acpConfigSelection: null,
  });
  let modeSwitchGeneration = 0;
  // $state: gates the draft-save effect while a mode switch or the initial
  // draft load is replacing `prompt`, and re-triggers it when the gate opens
  // so text typed during the load window still gets scheduled.
  let switchingMode = $state(false);
  // The mode `prompt`'s text belongs to. Lags `currentMode` while a mode
  // switch's draft load is replacing `prompt`, so anything that pairs the
  // prompt with a mode (outgoing saves, close, submit) must read this —
  // `currentMode` mid-switch would file one mode's text under another mode's
  // key and clobber that mode's stored draft.
  let promptMode = $state<BranchSessionType>('commit');

  // Text-snippet attachment state (modal-local — folded into the prompt on
  // submit or on close, never persisted to the backend).
  let textSnippets = $state<TextSnippet[]>([]);
  // Monotonic id source for snippet chips (modal-local, no backend id).
  let snippetCounter = 0;

  let isCommit = $derived(currentMode === 'commit');
  let isReview = $derived(currentMode === 'review');
  let isNote = $derived(!isCommit && !isReview);
  let isProjectNote = $derived(!branch && !!project);
  let activeProjectId = $derived(branch?.projectId ?? project?.id ?? '');
  let activeBranchId = $derived(branch?.id ?? null);
  let activeWorkingDir = $derived(branch?.worktreePath ?? null);
  // "Run in parallel": only a commit session on a branch has the mode. The
  // switch keeps what the user asked for across mode and agent changes; what
  // is sent is that, where the mode is available.
  let runInParallel = $state(false);
  let parallelOffered = $derived(isCommit && !!branch);
  let parallelUnavailable = $derived(
    parallelUnavailableReason({
      remote,
      providerId: acpPickerSelection.providerId,
      providers: agentState.providers,
      providersLoaded: agentState.loaded,
    })
  );
  let commitMode = $derived<CommitMode>(
    parallelOffered && runInParallel && !parallelUnavailable ? 'independent' : 'serial'
  );
  let currentWillQueue = $derived(willQueueForMode?.(currentMode, commitMode) ?? willQueue);
  let canSubmit = $derived(
    !!activeProjectId &&
      !starting &&
      !submitDisabledReason &&
      (isReview || !!prompt.trim() || textSnippets.length > 0)
  );
  let submitLabel = $derived(currentWillQueue ? 'Queue' : 'Start');
  const footerControlClass =
    'h-9 gap-1.5 rounded-md border border-[var(--border-muted)] bg-[var(--bg-primary)] px-4 py-2 text-sm font-medium text-muted-foreground shadow-none transition-colors hover:bg-[var(--bg-hover)] hover:text-foreground mobile:h-11 mobile:justify-center';

  function selectPromptContent(el: HTMLElement, selection: 'all' | 'last-line') {
    const sel = window.getSelection();
    if (!sel) return;

    const range = document.createRange();
    if (selection === 'last-line') {
      const start = findLastLineStart(el);
      range.setStart(start.node, start.offset);
      range.setEnd(el, el.childNodes.length);
    } else {
      range.selectNodeContents(el);
    }
    sel.removeAllRanges();
    sel.addRange(range);
  }

  function findLastLineStart(el: HTMLElement): { node: Node; offset: number } {
    let start: { node: Node; offset: number } = { node: el, offset: 0 };

    function visit(node: Node) {
      if (node instanceof HTMLBRElement) {
        const parent = node.parentNode;
        if (parent) {
          start = {
            node: parent,
            offset: Array.prototype.indexOf.call(parent.childNodes, node) + 1,
          };
        }
        return;
      }

      for (const child of node.childNodes) {
        visit(child);
      }
    }

    visit(el);
    return start;
  }

  function placeCursorAtEnd(el: HTMLElement) {
    const sel = window.getSelection();
    if (!sel) return;

    const range = document.createRange();
    range.selectNodeContents(el);
    range.collapse(false);
    sel.removeAllRanges();
    sel.addRange(range);
  }

  // Animated placeholder for note mode — cycles through example prompts
  const notePlaceholders = [
    'Plan a feature that…',
    'Research how this works…',
    'Look into why this bug could occur…',
  ];
  let notePlaceholderIndex = $state(0);
  let notePlaceholderCharIndex = $state(0);
  let notePlaceholderPhase = $state<'typing' | 'holding' | 'erasing'>('typing');

  let notePlaceholder = $derived(
    notePlaceholders[notePlaceholderIndex].slice(0, notePlaceholderCharIndex)
  );

  $effect(() => {
    if (!isNote || prompt) return;
    const text = notePlaceholders[notePlaceholderIndex];
    let delay: number;
    if (notePlaceholderPhase === 'typing') {
      delay = notePlaceholderCharIndex < text.length ? 40 : -1;
      if (delay === -1) {
        // Done typing — hold before erasing
        const t = setTimeout(() => {
          notePlaceholderPhase = 'erasing';
        }, 2000);
        return () => clearTimeout(t);
      }
    } else if (notePlaceholderPhase === 'erasing') {
      delay = notePlaceholderCharIndex > 0 ? 20 : -1;
      if (delay === -1) {
        // Done erasing — move to next prompt
        const t = setTimeout(() => {
          notePlaceholderIndex = (notePlaceholderIndex + 1) % notePlaceholders.length;
          notePlaceholderPhase = 'typing';
        }, 400);
        return () => clearTimeout(t);
      }
    } else {
      return;
    }
    const step = notePlaceholderPhase === 'typing' ? 1 : -1;
    const t = setTimeout(() => {
      notePlaceholderCharIndex += step;
    }, delay);
    return () => clearTimeout(t);
  });

  // Mode switcher dropdown state
  let modeMenuOpen = $state(false);
  let modeMenuEl: HTMLDivElement | undefined = $state();

  const allModes: {
    value: BranchSessionType;
    label: string;
    icon: typeof GitCommitVertical;
    iconClass: string;
  }[] = [
    { value: 'note', label: 'New note', icon: FileText, iconClass: 'note-icon' },
    { value: 'commit', label: 'New commit', icon: GitCommitVertical, iconClass: 'commit-icon' },
    { value: 'review', label: 'New code review', icon: FileSearch, iconClass: 'review-icon' },
  ];

  let currentModeInfo = $derived(allModes.find((m) => m.value === currentMode)!);

  // Platform-aware modifier label for the ⌘1/2/3 mode-switch hints.
  let modKey = $derived(isMac() ? '⌘' : 'Ctrl ');

  // On a touch screen neither this nor the open's focus below takes focus
  // the prompt doesn't already have (see autofocusOnOpen).
  function focusPrompt(selection: 'all' | 'last-line' | null) {
    tick().then(() =>
      autofocusOnOpen(textareaEl, (el) => {
        el.focus();
        if (selection && el.textContent) {
          selectPromptContent(el, selection);
        } else {
          placeCursorAtEnd(el);
        }
      })
    );
  }

  async function switchMode(newMode: BranchSessionType) {
    if (isProjectNote) return;
    modeMenuOpen = false;
    if (newMode === currentMode) return;

    // Replicate the close-and-reopen prefill behaviour:
    // If the prompt is still a prefill (user didn't type anything custom),
    // treat it as empty so prefill can be reconsidered for the new mode.
    const isPromptPrefill =
      (commitPrefill && prompt === commitPrefill) || (notePrefill && prompt === notePrefill);
    const userDraft = isPromptPrefill ? '' : prompt;
    // With a switch or the initial draft load in flight, `prompt` still holds
    // `promptMode`'s text while `currentMode` has already moved on. Filing the
    // outgoing save under the owner keeps rapid switches (⌘1→⌘2→⌘3) and a
    // switch during the initial load from saving one mode's text under another
    // mode's key — the save is correct mid-flight, so it never needs skipping.
    const outgoingMode = promptMode;
    const generation = ++modeSwitchGeneration;

    await onDraftChange?.({ prompt: userDraft, mode: outgoingMode, imageIds }, { immediate: true });
    if (generation !== modeSwitchGeneration) return;

    switchingMode = true;
    currentMode = newMode;
    // From here until the load lands the save gate is closed and the mode on
    // screen is already `newMode`, so keystrokes belong to the incoming mode.
    // Snapshot now rather than before the outgoing save: anything typed during
    // that await was still shown under the outgoing mode and reached its key
    // through the save effect.
    const promptWhenLoadStarted = prompt;

    if (loadDraftForMode) {
      let cachedDraft: string | null = null;
      try {
        cachedDraft = await loadDraftForMode(newMode);
      } catch (err) {
        console.error('[NewSessionModal] Failed to load draft:', err);
      }
      if (generation !== modeSwitchGeneration) return;

      const modePrefill =
        newMode === 'commit' ? commitPrefill : newMode === 'note' ? notePrefill : '';
      // Text typed while the load was in flight was typed over the outgoing
      // mode's text, so only the inserted part carries over — after the
      // stored draft, or on its own (a prefill would bury it).
      const typedDuringLoad = insertedText(promptWhenLoadStarted, prompt).trimStart();
      if (typedDuringLoad) {
        prompt = cachedDraft ? `${cachedDraft.trimEnd()}\n${typedDuringLoad}` : typedDuringLoad;
        focusPrompt(null);
      } else if (cachedDraft) {
        prompt = cachedDraft;
        focusPrompt(null);
      } else if (modePrefill) {
        prompt = modePrefill;
        focusPrompt(modePrefill.includes('\n') ? 'last-line' : prefillSelection);
      } else {
        prompt = '';
        focusPrompt(null);
      }
      promptMode = newMode;
      switchingMode = false;
      onDraftChange?.({ prompt, mode: promptMode, imageIds });
      return;
    }

    // Apply prefill when switching to commit or note mode with no user draft
    const modePrefill =
      newMode === 'commit' ? commitPrefill : newMode === 'note' ? notePrefill : '';
    if (modePrefill && !userDraft) {
      prompt = modePrefill;
      focusPrompt(modePrefill.includes('\n') ? 'last-line' : prefillSelection);
    } else {
      prompt = userDraft;
    }
    promptMode = newMode;
    switchingMode = false;
    onDraftChange?.({ prompt, mode: promptMode, imageIds });
  }

  // Close mode menu on outside click
  function handleDocumentClick(e: MouseEvent) {
    if (modeMenuOpen && modeMenuEl && !modeMenuEl.contains(e.target as Node)) {
      modeMenuOpen = false;
    }
  }

  // Hashtag reference items
  let hashtagItems = $state<HashtagItem[]>([]);
  $effect(() => {
    if (providedHashtagItems) {
      hashtagItems = providedHashtagItems;
      return;
    }
    if (!branch) {
      hashtagItems = [];
      return;
    }
    let stale = false;
    buildBranchHashtagItems(branch.id, branch.projectId, {
      branchName: branch.branchName,
      repoSlug: repoLabel?.headRepo ?? repoLabel?.githubRepo,
      repoSubpath: repoLabel?.subpath,
    }).then((items) => {
      if (!stale) hashtagItems = items;
    });
    return () => {
      stale = true;
    };
  });

  // Image attachment state
  let imageIds = $state<string[]>([]);

  // Drag-and-drop state
  let dragOver = $state(false);
  let modalElement: HTMLElement | null = $state(null);

  const dialogWidth = createDialogWidth({
    key: NEW_SESSION_DIALOG_WIDTH_KEY,
    minWidth: NEW_SESSION_DIALOG_MIN_WIDTH,
  });
  void dialogWidth.ensureHydrated();

  // Seed prompt and mode from props once; caller preserves draft across open/close.
  $effect(() => {
    if (!initialized) {
      initialized = true;
      prompt = initialPrompt;
      currentMode = isProjectNote ? 'note' : mode;
      promptMode = currentMode;
      imageIds = [...initialImageIds];
      // The caller opens the modal synchronously with whatever draft it holds
      // in memory; the authoritative stored draft is fetched here so the open
      // never waits on store IPC.
      if (loadDraftForMode) {
        switchingMode = true;
        void loadInitialDraft(currentMode);
      }
    }
  });

  async function loadInitialDraft(initialMode: BranchSessionType) {
    const generation = ++modeSwitchGeneration;
    const promptWhenLoadStarted = prompt;
    let cachedDraft: string | null = null;
    try {
      cachedDraft = (await loadDraftForMode?.(initialMode)) ?? null;
    } catch (err) {
      console.error('[NewSessionModal] Failed to load draft:', err);
    }
    // A mode switch superseded this load; it owns `prompt` and the save gate now.
    if (generation !== modeSwitchGeneration) return;
    // When the seed already was the stored draft, any edits made during the
    // load sit on top of it and the prompt is left alone. Otherwise (an empty
    // or other-mode seed, or a prefill) the stored draft is authoritative, and
    // text typed during the load belongs to this mode too: it goes after the
    // stored draft, as in switchMode — the save effect then files the
    // combined value under this mode's key once the gate reopens.
    if (cachedDraft !== null && cachedDraft !== promptWhenLoadStarted) {
      // A prefilled open selects all, so the usual gesture here is typing a
      // replacement over the seed; once the seed is gone the whole prompt was
      // typed, and diffing it would drop boundary characters it shares with
      // the seed (see insertedText). Only diff while the seed is still there.
      const typedDuringLoad = (
        prompt.includes(promptWhenLoadStarted)
          ? insertedText(promptWhenLoadStarted, prompt)
          : prompt
      ).trimStart();
      prompt = typedDuringLoad ? `${cachedDraft.trimEnd()}\n${typedDuringLoad}` : cachedDraft;
      focusPrompt(null);
    }
    switchingMode = false;
  }

  function addSnippet(text: string) {
    const trimmed = text.trim();
    if (!trimmed) return;
    // Clicking attach twice on the same clipboard contents is a slip, not a
    // request for two identical snippets.
    if (textSnippets.some((s) => s.text === trimmed)) return;
    textSnippets = [
      ...textSnippets,
      { id: `snippet-${snippetCounter++}`, label: snippetLabel(trimmed), text: trimmed },
    ];
  }

  // Read the clipboard only when the user clicks "Attach clipboard". Polling it
  // on open/focus would prompt for paste permission in web mode just for
  // opening the dialog, and would attach whatever was cached at the last read
  // rather than what's on the clipboard now. Reads via the Tauri plugin (more
  // reliable in the WebView); failures are silent.
  async function attachClipboardSnippet() {
    try {
      const text = await readClipboardText();
      if (text) addSnippet(text);
    } catch (e) {
      console.error('[NewSessionModal] Failed to read clipboard:', e);
    }
  }

  function removeSnippet(id: string) {
    textSnippets = textSnippets.filter((s) => s.id !== id);
  }

  // Read the signals before the guard: an early return that read zero reactive
  // values would truncate this effect's dependency list to empty and it would
  // never run again, killing autosave for the rest of the modal's life.
  $effect(() => {
    const draft = { prompt, mode: promptMode, imageIds };
    if (!initialized || switchingMode) return;
    onDraftChange?.(draft);
  });

  // Focus textarea on mount (one-time). One-shot flag because `prefilled` is a
  // tracked dependency that flips when the first keystroke overwrites a
  // prefill — re-running would yank the caret to the end mid-edit.
  // We await tick() so the DOM reflects the prompt value set by the init effect above.
  let didInitialFocus = false;
  $effect(() => {
    if (!textareaEl || didInitialFocus) return;
    didInitialFocus = true;
    const el = textareaEl;
    const shouldSelect = prefilled;
    tick().then(() =>
      autofocusOnOpen(el, (target) => {
        target.focus();
        if (shouldSelect && target.textContent) {
          selectPromptContent(target, prefillSelection);
        } else {
          placeCursorAtEnd(target);
        }
      })
    );
  });

  // Resolving hashtag references can re-render the editor. Keep diff-launched
  // prompts focused on the editable action line as long as the prefill is untouched.
  $effect(() => {
    const _hashtagItems = hashtagItems;
    if (!textareaEl || !prefilled || prefillSelection !== 'last-line' || prompt !== initialPrompt) {
      return;
    }

    tick().then(() => {
      if (textareaEl && document.activeElement === textareaEl && prompt === initialPrompt) {
        selectPromptContent(textareaEl, 'last-line');
      }
    });
  });

  // Set by the close paths below; see onDestroy.
  let closed = false;

  function handleSubmit(e?: Event) {
    e?.preventDefault();
    // Review mode allows empty prompts; other modes require text or a snippet.
    if (!canSubmit) return;
    // Mid mode-switch the textarea still shows the outgoing mode's text while
    // the header shows the new mode — submitting would pair one mode's text
    // with the other mode's session type. Ignore the submit; the switch's load
    // lands in milliseconds and ⌘Enter can simply be pressed again.
    if (switchingMode && promptMode !== currentMode) return;

    starting = true;
    // Fold attached snippets into the prompt; the onSubmit signature is unchanged.
    const finalPrompt = foldSnippetsIntoPrompt(prompt.trim(), textSnippets);
    // Supersede any in-flight draft load so it can't touch state after close.
    modeSwitchGeneration++;
    onSubmit({
      prompt: finalPrompt,
      mode: promptMode,
      imageIds,
      provider: acpPickerSelection.providerId ?? undefined,
      acpConfigSelection: acpPickerSelection.acpConfigSelection,
      // Read off `promptMode` like the prompt: mid mode-switch the submit is
      // ignored above, so the two agree here.
      commitMode: promptMode === 'commit' && commitMode === 'independent' ? commitMode : undefined,
    });
    // Close immediately; parent handles async start + optimistic timeline row.
    closed = true;
    onClose({ prompt: '', mode: promptMode, imageIds: [] });
  }

  function handleClose() {
    // Supersede any in-flight mode switch or draft load: once the modal is
    // closed it must not replace `prompt` or fire another onDraftChange.
    modeSwitchGeneration++;
    // Snippets are modal-local state, so they'd die with the component on an
    // accidental dismiss. Fold them into the preserved draft prompt instead —
    // reopening then shows the same text the submit would have sent. The draft
    // is filed under `promptMode`: mid mode-switch the text on screen still
    // belongs to the outgoing mode, and pairing it with `currentMode` would
    // clobber the incoming mode's stored draft.
    closed = true;
    onClose({
      prompt: foldSnippetsIntoPrompt(prompt, textSnippets),
      mode: promptMode,
      imageIds,
    });
  }

  // The owner can also take the dialog down itself (a branch card closes its
  // dialogs when the workspace parks under settings). Hand the draft back then
  // too, so it is not lost with the component.
  onDestroy(() => {
    if (initialized && !closed) handleClose();
  });

  function handleAcpSelectionChange(selection: AcpConfigPickerSelection) {
    acpPickerSelection = selection;
  }

  function handleKeydown(e: KeyboardEvent) {
    // Cmd/Ctrl+Enter to submit
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey) && canSubmit) {
      e.preventDefault();
      handleSubmit();
    }
  }

  // ⌘1 / ⌘2 / ⌘3 (Ctrl on non-Mac) switch the mode while the dialog is open,
  // whether or not the dropdown is open. Registered as a capture-phase window
  // listener so it fires before ProjectsList's bubble-phase ⌘1-9 handler
  // (which would otherwise switch the project behind the dialog); we stop
  // propagation for handled combos so that handler never sees them.
  function handleModeShortcut(e: KeyboardEvent) {
    if (!open) return;
    if (isProjectNote) return;
    const mod = isMac() ? e.metaKey : e.ctrlKey;
    if (!mod || !/^[0-9]$/.test(e.key)) return;
    const idx = Number(e.key) - 1;
    if (idx < 0 || idx >= allModes.length) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    switchMode(allModes[idx].value);
  }

  $effect(() => {
    window.addEventListener('keydown', handleModeShortcut, { capture: true });
    return () => window.removeEventListener('keydown', handleModeShortcut, { capture: true });
  });

  // =========================================================================
  // Drag-and-drop files (via Tauri native drag-drop events)
  // =========================================================================

  async function handleFileDrop(paths: string[]) {
    if (!activeProjectId) return;
    const imagePaths = paths.filter((p) => isImageAttachmentFile(p));
    const textPaths = paths.filter((p) => isMaybeTextFile(p));
    const newIds: string[] = [];
    for (const path of imagePaths) {
      try {
        const image = await createImage(activeBranchId, activeProjectId, path, true);
        newIds.push(image.id);
      } catch (e) {
        console.error('Failed to create image from dropped file:', e);
      }
    }
    if (newIds.length > 0) {
      imageIds = [...imageIds, ...newIds];
      onImageIdsChange(imageIds);
    }
    if (textPaths.length > 0 && textareaEl) {
      insertFilePathsAtCursor(textareaEl, textPaths);
    }
  }

  type ImageIdsUpdate = string[] | ((current: string[]) => string[]);

  // Keep imageIds in sync with ImageAttachment changes
  function onImageIdsChange(update: ImageIdsUpdate) {
    imageIds = typeof update === 'function' ? update(imageIds) : update;
  }

  // Subscribe to the shared drag-drop service so the modal intercepts
  // drags that would otherwise land on the branch card behind it.
  $effect(() => {
    const el = modalElement;
    if (!el) return;

    const unsub = untrack(() =>
      subscribeDragDrop({
        element: el,
        blocking: true,
        onDragOver: (over) => {
          dragOver = over;
        },
        onDrop: (paths) => {
          handleFileDrop(paths);
        },
      })
    );

    return unsub;
  });
</script>

<svelte:window onkeydown={handleKeydown} onclick={handleDocumentClick} />

<Dialog.Root {open} onOpenChange={(v) => !v && handleClose()}>
  <!-- defaultAction is none: the prompt is multiline, so Cmd/Ctrl+Return
       submits (handleKeydown) and a plain Return never does, wherever the
       focus is. -->
  <Dialog.Content
    bind:ref={modalElement}
    defaultAction="none"
    class={`max-h-[calc(100dvh-16dvh)] p-0 gap-0 overflow-hidden flex flex-col border-2 ${dragOver ? 'border-[var(--ui-accent)] bg-[color-mix(in_srgb,var(--ui-accent)_5%,var(--bg-chrome))]' : 'border-transparent'} transition-colors`}
    style={dialogWidth.style}
    showCloseButton={false}
  >
    <Dialog.Title class="sr-only">
      {isProjectNote ? 'Project note session' : `New ${currentModeInfo.label} session`}
    </Dialog.Title>
    <header class="modal-header">
      <div class="header-left">
        {#if isProjectNote}
          <div class="project-note-heading">Project note</div>
        {:else}
          <div class="mode-switcher" bind:this={modeMenuEl}>
            <button
              class={`mode-switcher-btn ${currentModeInfo.iconClass}`}
              onclick={() => (modeMenuOpen = !modeMenuOpen)}
              type="button"
            >
              <currentModeInfo.icon size={14} />
              <span>{currentModeInfo.label}</span>
              <ChevronDown size={14} />
            </button>
            {#if modeMenuOpen}
              <div class="mode-menu">
                {#each allModes as m, i}
                  <button
                    class="mode-menu-item"
                    class:active={m.value === currentMode}
                    type="button"
                    onclick={() => switchMode(m.value)}
                  >
                    <span class="header-icon {m.iconClass}">
                      <m.icon size={14} />
                    </span>
                    <span>{m.label}</span>
                    {#if viewport.showShortcutHints}
                      <span class="mode-menu-hint">{modKey}{i + 1}</span>
                    {/if}
                  </button>
                {/each}
              </div>
            {/if}
          </div>
        {/if}
        {#if !isProjectNote && repoLabel}
          <div class="repo-info">
            <span class="repo-info-repo"
              ><RepoLabel
                githubRepo={repoLabel.headRepo ?? repoLabel.githubRepo}
                subpath={repoLabel.subpath}
              /></span
            >
            {#if hasSiblingBranches && branch}
              <span class="repo-info-branch" title={branch.branchName}>{branch.branchName}</span>
            {/if}
          </div>
        {/if}
      </div>
      <Button
        variant="ghost"
        size="icon"
        class="size-7 shrink-0 text-muted-foreground hover:bg-[var(--bg-hover)] hover:text-foreground mobile:size-10 [&_svg]:!size-[18px]"
        title={viewport.showShortcutHints ? 'Close (Esc)' : 'Close'}
        aria-label="Close"
        onclick={handleClose}
      >
        <X size={18} />
      </Button>
    </header>

    <form class="modal-body" onsubmit={handleSubmit}>
      <div class="form-group">
        <HashtagInput
          bind:textareaEl
          bind:value={prompt}
          placeholder={isReview
            ? 'Optional: focus the review on specific areas…'
            : isCommit
              ? 'Describe the change…'
              : notePlaceholder}
          rows={12}
          disabled={starting}
          items={hashtagItems}
        />
      </div>

      {#if imageIds.length > 0 || textSnippets.length > 0}
        <ImageAttachment
          branchId={activeBranchId}
          projectId={activeProjectId}
          disabled={starting}
          {imageIds}
          {onImageIdsChange}
          {textSnippets}
          onRemoveSnippet={removeSnippet}
          onAttachClipboard={attachClipboardSnippet}
        />
      {/if}

      {#if parallelOffered}
        <ParallelSessionSwitch
          bind:checked={runInParallel}
          unavailableReason={parallelUnavailable}
          disabled={starting}
        />
      {/if}

      <div class="form-actions">
        <div class="form-actions-left">
          <AcpConfigPicker
            disabled={starting}
            {remote}
            dropUp
            triggerClass={footerControlClass}
            workingDir={activeWorkingDir}
            onSelectionChange={handleAcpSelectionChange}
          />
          {#if imageIds.length === 0 && textSnippets.length === 0}
            <ImageAttachment
              branchId={activeBranchId}
              projectId={activeProjectId}
              disabled={starting}
              {imageIds}
              {onImageIdsChange}
              {textSnippets}
              onRemoveSnippet={removeSnippet}
              onAttachClipboard={attachClipboardSnippet}
            />
          {/if}
        </div>
        <div class="form-actions-right">
          <Button
            type="button"
            variant="outline"
            class="gap-1.5 px-4 py-2 text-sm font-medium text-muted-foreground hover:text-foreground mobile:h-11 mobile:flex-1 mobile:justify-center"
            onclick={handleClose}
            disabled={starting}
          >
            Cancel
          </Button>
          <Button
            type="submit"
            variant="accent"
            class="gap-1.5 px-4 py-2 text-sm mobile:h-11 mobile:flex-1 mobile:justify-center"
            title={submitDisabledReason ?? undefined}
            disabled={!canSubmit}
          >
            {#if starting}
              <Spinner size={14} />
              {currentWillQueue ? 'Queueing…' : 'Starting…'}
            {:else}
              {submitLabel}
            {/if}
          </Button>
        </div>
      </div>
    </form>
    <Dialog.ResizeHandle
      minWidth={dialogWidth.minWidth}
      onWidthChange={(next, commit) => dialogWidth.set(next, commit)}
      onResizeEnd={() => dialogWidth.clearPreview()}
      onReset={() => dialogWidth.reset()}
    />
  </Dialog.Content>
</Dialog.Root>

<style>
  /* Header */
  .modal-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 10px 18px;
    border-bottom: 1px solid var(--border-subtle);
  }

  .header-left {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    flex: 1;
  }

  .mode-switcher {
    position: relative;
    flex-shrink: 0;
  }

  .project-note-heading {
    color: var(--text-primary);
    font-size: var(--size-sm);
    font-weight: 650;
    line-height: 1.4;
  }

  .mode-switcher-btn {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: var(--size-sm);
    font-weight: 600;
    color: var(--text-primary);
    background: none;
    border: 1px solid transparent;
    border-radius: 6px;
    padding: 4px 10px;
    cursor: pointer;
    transition: all 0.1s;
  }

  /* The whole trigger reads as a single coloured pill that tracks the mode. */
  .mode-switcher-btn.note-icon {
    background: var(--note-bg);
    color: var(--note-color);
  }

  .mode-switcher-btn.commit-icon {
    background: var(--commit-bg);
    color: var(--commit-color);
  }

  .mode-switcher-btn.review-icon {
    background: var(--review-bg);
    color: var(--review-color);
  }

  @media (hover: hover) {
    .mode-switcher-btn.note-icon:hover {
      background: var(--note-bg-emphasis);
    }

    .mode-switcher-btn.commit-icon:hover {
      background: var(--commit-bg-emphasis);
    }

    .mode-switcher-btn.review-icon:hover {
      background: var(--review-bg-emphasis);
    }
  }

  /* Both glyphs (mode icon + chevron) inherit the pill's tint. */
  .mode-switcher-btn > :global(svg:last-child) {
    color: inherit;
    opacity: 0.7;
    margin-left: 2px;
  }

  .mode-menu {
    position: absolute;
    top: 100%;
    left: 0;
    margin-top: 4px;
    background: var(--bg-menu);
    border: 1px solid var(--border-muted);
    border-radius: 8px;
    box-shadow: var(--shadow-elevated);
    padding: 4px;
    z-index: 10;
    min-width: 200px;
  }

  .mode-menu-item {
    display: flex;
    align-items: center;
    gap: 6px;
    width: 100%;
    padding: 6px 10px;
    font-size: var(--size-sm);
    font-weight: 500;
    color: var(--text-primary);
    background: none;
    border: none;
    border-radius: 6px;
    cursor: pointer;
    transition: background-color 0.1s;
  }

  @media (hover: hover) {
    .mode-menu-item:hover {
      background: var(--bg-hover);
    }
  }

  .mode-menu-item.active {
    background: var(--bg-hover);
  }

  .mode-menu-hint {
    margin-left: auto;
    padding-left: 12px;
    font-size: var(--size-xs);
    font-weight: 500;
    color: var(--text-faint);
    letter-spacing: 0.04em;
  }

  .header-icon {
    display: flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    border-radius: 4px;
    flex-shrink: 0;
  }

  .header-icon.note-icon {
    background-color: var(--note-bg);
    color: var(--note-color);
  }

  .header-icon.commit-icon {
    background-color: var(--commit-bg);
    color: var(--commit-color);
  }

  .header-icon.review-icon {
    background-color: var(--review-bg);
    color: var(--review-color);
  }

  .header-icon :global(svg) {
    flex-shrink: 0;
  }

  .repo-info {
    display: flex;
    align-items: baseline;
    gap: 8px;
    min-width: 0;
    padding: 4px 10px;
    background: var(--bg-hover);
    border-radius: 6px;
    font-size: var(--size-sm);
    overflow: hidden;
    white-space: nowrap;
  }

  .repo-info-repo {
    flex: 0 1 auto;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  /* Beside a branch the repo gives way first, down to its first letters: the
     branch is what tells this session's target from its siblings. */
  .repo-info-repo:not(:last-child) {
    flex-shrink: 1000;
    min-width: 4ch;
  }

  /* Kept within the repo's line, so the chip is the height it is without a
     branch. */
  .repo-info-branch {
    flex: 0 1 auto;
    min-width: 3ch;
    padding: 0 8px;
    border: 1px solid var(--border-subtle);
    border-radius: 999px;
    color: var(--text-muted);
    font-size: var(--size-xs);
    line-height: 1.3;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  /* Body */
  .modal-body {
    padding: 18px;
    display: flex;
    flex-direction: column;
    gap: 14px;
    flex: 1;
    min-height: 0;
  }

  .form-group {
    display: flex;
    flex-direction: column;
    gap: 4px;
    flex: 1;
    min-height: 0;
    /* The editor's minimum: twelve rows (rows={12}) when the window has
       room, less in a short one. A full-screen dialog sizes the editor
       itself (it fills what the other rows leave) and only keeps three
       lines, so the model picker and the actions stay clear of it with the
       keyboard up. */
    --hashtag-input-min-height: min(18em, 40dvh);
  }

  :global([data-full-screen]) .form-group {
    /* Three lines, plus the padding and border inside the border box. */
    --hashtag-input-min-height: calc(4.5em + 22px);
  }

  /* Propagate flex constraint through HashtagInput wrapper divs */
  .form-group :global(.hashtag-input-wrapper) {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }

  /* Clip rather than paint over the rows below should the editor ever be
     squeezed past its minimum. */
  .form-group :global(.hashtag-input-container) {
    overflow: hidden;
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }

  .form-group :global(.hashtag-editor) {
    padding: 10px 12px;
    background: var(--bg-primary);
    border: 1px solid var(--border-muted);
    border-radius: 6px;
    color: var(--text-primary);
    font-size: var(--size-md);
    font-family: inherit;
    line-height: 1.5;
    flex: 1;
    overflow-y: auto;
    /* Keep scroll momentum inside the prompt editor so it doesn't chain to the
       page behind the keyboard-shrunk full-screen dialog. */
    overscroll-behavior: contain;
    transition: border-color 0.15s;
  }

  .form-group :global(.hashtag-editor):focus {
    outline: none;
    border-color: var(--border-emphasis);
  }

  /* With too little visible to share (the keyboard up on a phone held
     sideways, dialog-content's `cramped`), the editor keeps its three lines
     and the dialog scrolls instead. */
  :global([data-cramped]) .modal-body,
  :global([data-cramped]) .form-group {
    flex: none;
  }

  /* Actions */
  .form-actions {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    margin-top: 4px;
    /* The dialog's last row; clear of the home indicator in a full-screen
       dialog (`--dialog-safe-bottom`, see dialog-content). */
    padding-bottom: var(--dialog-safe-bottom, 0px);
    /* Stay pinned at the bottom of the keyboard-shrunk dialog while the prompt
       editor above is the only scroller. */
    flex-shrink: 0;
  }

  .form-actions-left {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }

  .form-actions-right {
    display: flex;
    gap: 8px;
  }

  /* The mobile layout (MOBILE_LAYOUT_QUERY, viewport.svelte.ts). */
  @media (max-width: 768px),
    (pointer: coarse) and (max-device-width: 500px),
    (pointer: coarse) and (max-device-height: 500px) {
    /* Full-width rows: clear of a full-screen dialog's side insets, Close
       included (`--dialog-safe-left` / `--dialog-safe-right`, see dialog-content). */
    .modal-header {
      padding: 12px 16px;
      padding-top: calc(12px + var(--dialog-safe-top, 0px));
      padding-left: calc(16px + var(--dialog-safe-left, 0px));
      padding-right: calc(16px + var(--dialog-safe-right, 0px));
    }

    .mode-switcher-btn {
      min-height: 40px;
    }

    .modal-body {
      padding: 16px;
      padding-left: calc(16px + var(--dialog-safe-left, 0px));
      padding-right: calc(16px + var(--dialog-safe-right, 0px));
    }

    .form-actions {
      align-items: stretch;
      flex-direction: column;
    }

    .form-actions-left {
      flex-wrap: wrap;
      width: 100%;
    }

    .form-actions :global(.selector-btn) {
      min-height: 40px;
      max-width: calc(100vw - 32px);
    }

    .form-actions :global(.selector-label) {
      overflow: hidden;
      text-overflow: ellipsis;
    }

    .form-actions-right {
      width: 100%;
    }
  }
</style>
