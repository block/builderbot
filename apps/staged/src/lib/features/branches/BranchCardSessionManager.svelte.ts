/**
 * BranchCardSessionManager — reactive session creation logic for BranchCard
 *
 * Manages new session modal state and branch-card session start orchestration.
 *
 * Instantiated with a reactive branch reference. Exposes state as reactive
 * properties and methods. Shared branch-scoped pending session state lives in
 * branchSessionLaunch.svelte.ts so diff-launched sessions and branch-card
 * launches render through the same timeline rows.
 */

import type {
  AcpConfigSelection,
  Branch,
  BranchSessionResponse,
  BranchTimeline as BranchTimelineData,
  BranchSessionType,
  CommitMode,
} from '../../types';
import { buildReferringPrompt } from '../../shared/buildReferringPrompt';
import { createDraftWriteScheduler, loadDraft } from '../../shared/draftCache';
import { isSessionActive } from '../../shared/sessionStatus';
import { shouldQueueBranchSession } from './branchSessionQueue';
import {
  getPendingSessionItems,
  hasPendingSessionStart,
  pendingQueueState,
  startOrQueueBranchSessionWithPending,
} from './branchSessionLaunch.svelte';

interface BranchSessionLaunchOptions {
  provider?: string | null;
  acpConfigSelection?: AcpConfigSelection | null;
  /** See `StartOrQueueBranchSessionOptions.commitMode`. */
  commitMode?: CommitMode;
}

export default class BranchCardSessionManager {
  // Private callback refs — declared first so $derived fields can reference them
  private getBranch: () => Branch = undefined!;
  private getIsRemote: () => boolean = undefined!;
  private loadTimeline: (opts?: { timelineKey?: string | null; force?: boolean }) => void =
    undefined!;
  private getTimeline: () => BranchTimelineData | null = () => null;
  private draftWriter = createDraftWriteScheduler();
  private openNewSessionRequest = 0;

  // New session modal state
  showNewSession = $state(false);
  newSessionMode = $state<BranchSessionType>('commit');
  draftPrompt = $state('');
  draftImageIds = $state<string[]>([]);
  isSessionStartPending = $derived.by(() => {
    const branch = this.getBranch?.();
    return branch ? hasPendingSessionStart(branch.id) : false;
  });
  /** The branch's pending starts, as the queue rules read them. */
  private pendingQueueState = $derived.by(() => {
    const branch = this.getBranch?.();
    return branch ? pendingQueueState(branch.id) : undefined;
  });

  // Session modal (opened after starting a branch session, or from timeline)
  openSessionId = $state<string | null>(null);

  /** True when a new session will be queued rather than started immediately. */
  willQueue = $derived.by(() => this.willQueueForMode(this.newSessionMode));

  /** True when new session actions (new commit, note, review) should be disabled. */
  isNewSessionDisabled = $derived(this.showNewSession || this.isSessionStartPending);

  /** True when a commit session is pending, queued, or actively running. */
  hasCommitSessionInProgress = $derived.by(() => {
    const branch = this.getBranch?.();
    if (
      branch &&
      getPendingSessionItems(branch.id).some(
        (item) => item.type === 'pending-commit' || item.type === 'queued-commit'
      )
    ) {
      return true;
    }
    const tl = this.getTimeline();
    return !!tl && tl.commits.some((c) => isSessionActive(c.sessionStatus));
  });

  constructor(opts: {
    getBranch: () => Branch;
    getIsRemote: () => boolean;
    loadTimeline: (opts?: { timelineKey?: string | null; force?: boolean }) => void;
    getTimeline: () => BranchTimelineData | null;
  }) {
    this.getBranch = opts.getBranch;
    this.getIsRemote = opts.getIsRemote;
    this.loadTimeline = opts.loadTimeline;
    this.getTimeline = opts.getTimeline;
  }

  /**
   * Whether a new session of `mode` would queue. A commit session in the
   * `independent` mode asks for a parallel slot instead of the branch's
   * worktree, so it can start while the branch is busy.
   */
  willQueueForMode(mode: BranchSessionType, commitMode: CommitMode = 'serial'): boolean {
    return shouldQueueBranchSession({
      mode,
      commitMode,
      timeline: this.getTimeline(),
      ...this.pendingQueueState,
    });
  }

  private draftKeyForMode(mode: BranchSessionType): string {
    return `draft:branch-session:${this.getBranch().id}:${mode}`;
  }

  /**
   * Start a session on this branch, or queue it behind the one in flight.
   * Resolves the backend's response, or `null` when the start failed (the
   * failure has been toasted and the pending timeline row removed).
   */
  async startOrQueueSession(
    mode: BranchSessionType,
    prompt: string,
    imageIds: string[] = [],
    launchOptions: BranchSessionLaunchOptions = {}
  ): Promise<BranchSessionResponse | null> {
    const branch = this.getBranch();
    const isRemote = this.getIsRemote();

    return startOrQueueBranchSessionWithPending({
      branchId: branch.id,
      isRemote,
      mode,
      prompt,
      imageIds,
      provider: launchOptions.provider,
      acpConfigSelection: launchOptions.acpConfigSelection,
      commitMode: launchOptions.commitMode,
      getTimeline: () => this.getTimeline(),
      onTimelineRefresh: () => this.loadTimeline(),
    });
  }

  openNewSession(mode: BranchSessionType, e?: MouseEvent) {
    if (mode === 'review' && e?.altKey) {
      void this.startReviewSessionWithoutDialog();
      return;
    }
    // Supersede any in-flight referring open so it can't clobber this one.
    ++this.openNewSessionRequest;
    // Open synchronously — the modal fetches the stored draft itself (via
    // loadDraftForMode) so the click isn't gated on store IPC. Seed it with
    // the draft held in memory only when that draft belongs to the mode being
    // opened, or another mode's text or images would leak in.
    if (mode !== this.newSessionMode) {
      this.draftPrompt = '';
      this.draftImageIds = [];
    }
    this.newSessionMode = mode;
    this.showNewSession = true;
  }

  async openNewSessionReferring(hashtagRef: string) {
    const request = ++this.openNewSessionRequest;
    const wasOpen = this.showNewSession;
    const hadContent = wasOpen && this.draftPrompt.trim();
    if (!wasOpen) {
      const heldMode = this.newSessionMode;
      const heldPrompt = this.draftPrompt;
      // newSessionMode is only assigned after the generation guard below:
      // setting it to 'commit' before the awaited read would let a concurrent
      // openNewSession('commit') see mode === newSessionMode and keep a
      // draftPrompt that actually belongs to heldMode, seeding commit mode
      // with another mode's text.
      const draft = await this.loadNewSessionDraftForMode('commit');
      if (request !== this.openNewSessionRequest) return;
      this.draftPrompt = this.resolveOpenPrompt('commit', draft, heldMode, heldPrompt);
      // Images aren't persisted to the store, so the held ones survive only
      // when they already belong to commit mode — same rule as the prompt.
      if (heldMode !== 'commit') {
        this.draftImageIds = [];
      }
    }
    this.draftPrompt = buildReferringPrompt(this.draftPrompt, hashtagRef);
    if (!wasOpen || !hadContent) {
      this.newSessionMode = 'commit';
      this.showNewSession = true;
    }
    // Keep this save in the same tick as opening the modal so its
    // loadInitialDraft hits the equality fast path (stored draft === seed)
    // and the ref is preserved exactly. An await here wouldn't lose the ref,
    // but the open would then depend on the insertedText prefix/suffix
    // heuristic instead.
    this.handleNewSessionDraftChange(
      { prompt: this.draftPrompt, mode: this.newSessionMode, imageIds: this.draftImageIds },
      { immediate: true }
    );
  }

  async startReviewSessionWithoutDialog() {
    this.newSessionMode = 'review';
    this.showNewSession = false;
    this.draftPrompt = '';
    this.draftImageIds = [];
    void this.draftWriter.clearNow(this.draftKeyForMode('review'));

    const reviewPrompt = 'Review the code changes on this branch.';
    await this.startOrQueueSession('review', reviewPrompt);
  }

  async loadNewSessionDraftForMode(mode: BranchSessionType): Promise<string | null> {
    // Never reject: the modal calls this fire-and-forget on mount and on mode
    // switch, so a failed store read should degrade to keeping the seeded
    // draft instead of blocking the modal.
    try {
      // Settle queued writes first. Closing the modal and switching modes both
      // save immediately, so reading the store straight away can return the
      // value from before that write landed.
      await this.draftWriter.flush();
      return await loadDraft(this.draftKeyForMode(mode));
    } catch (e) {
      console.error('[BranchCard] Failed to load session draft:', e);
      return null;
    }
  }

  /**
   * Prompt to show when opening the modal for `mode`.
   *
   * `loadNewSessionDraftForMode` returns null both when nothing is stored and
   * when the store read fails, so fall back to the draft this manager still
   * holds in memory rather than blanking it — but only when that draft belongs
   * to the mode being opened, or another mode's text would leak in.
   */
  private resolveOpenPrompt(
    mode: BranchSessionType,
    loaded: string | null,
    heldMode: BranchSessionType,
    heldPrompt: string
  ): string {
    if (loaded !== null) return loaded;
    return mode === heldMode ? heldPrompt : '';
  }

  handleNewSessionDraftChange(
    draft: { prompt: string; mode: BranchSessionType; imageIds: string[] },
    opts: { immediate?: boolean } = {}
  ) {
    this.draftPrompt = draft.prompt;
    this.newSessionMode = draft.mode;
    this.draftImageIds = draft.imageIds;
    const key = this.draftKeyForMode(draft.mode);
    if (opts.immediate) {
      void this.draftWriter.saveNow(key, draft.prompt);
    } else {
      this.draftWriter.scheduleSave(key, draft.prompt);
    }
  }

  handleNewSessionClose(draft: { prompt: string; mode: BranchSessionType; imageIds: string[] }) {
    this.handleNewSessionDraftChange(draft, { immediate: true });
    this.showNewSession = false;
  }

  async handleNewSessionSubmit(data: {
    prompt: string;
    mode: BranchSessionType;
    imageIds: string[];
    provider?: string;
    acpConfigSelection?: AcpConfigSelection | null;
    commitMode?: CommitMode;
  }) {
    this.newSessionMode = data.mode;
    this.showNewSession = false;
    this.draftPrompt = '';
    this.draftImageIds = [];
    void this.draftWriter.clearNow(this.draftKeyForMode(data.mode));

    const prompt =
      data.prompt.trim() === '' && data.mode === 'review'
        ? 'Review the code changes on this branch.'
        : data.prompt;
    void this.startOrQueueSession(data.mode, prompt, data.imageIds, {
      provider: data.provider,
      acpConfigSelection: data.acpConfigSelection,
      commitMode: data.commitMode,
    });
  }

  handleTimelineSessionClick(sessionId: string) {
    this.openSessionId = sessionId;
  }
}
