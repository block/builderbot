import { toast } from 'svelte-sonner';
import type {
  AcpConfigSelection,
  BranchSessionLaunchContext,
  BranchSessionLaunchStatus,
  BranchSessionResponse,
  BranchSessionType,
  BranchTimeline,
  CommitMode,
} from '../../types';
import * as commands from '../../api/commands';
import { agentState, REMOTE_AGENTS } from '../agents/agent.svelte';
import { getPreferredAgent } from '../settings/preferences.svelte';
import { PREPARING_WORKTREE, WAITING_FOR_PARALLEL_SLOT } from '../timeline/independentSessionCopy';
import { shouldQueueBranchSession } from './branchSessionQueue';

export type PendingSessionItemType =
  | 'pending-commit'
  | 'generating-note'
  | 'generating-review'
  | 'queued-commit'
  | 'queued-note'
  | 'queued-review';

export type PendingSessionItem = {
  key: string;
  type: PendingSessionItemType;
  title: string;
  secondaryMeta?: string;
  sessionId?: string;
  /**
   * The start is an independent commit session: it implements in a side
   * worktree of its own, so it neither waits for the branch's worktree nor
   * holds it. It is counted against the branch's parallel slots instead.
   */
  independent?: boolean;
};

const pendingSessionItemsByBranch = $state<Map<string, PendingSessionItem[]>>(new Map());
let pendingSessionItemsVersion = $state(0);

function readPendingSessionItems(branchId: string): PendingSessionItem[] {
  return pendingSessionItemsByBranch.get(branchId) ?? [];
}

function writePendingSessionItems(branchId: string, items: PendingSessionItem[]): void {
  if (items.length > 0) {
    pendingSessionItemsByBranch.set(branchId, items);
  } else {
    pendingSessionItemsByBranch.delete(branchId);
  }
  pendingSessionItemsVersion++;
}

export function getPendingSessionItems(branchId: string): PendingSessionItem[] {
  pendingSessionItemsVersion;
  return readPendingSessionItems(branchId);
}

export function addPendingSession(branchId: string, item: PendingSessionItem): void {
  // The session ended before its start was answered: see `endPendingSession`.
  if (item.sessionId && endedSessionIds.has(item.sessionId)) return;
  writePendingSessionItems(branchId, [...readPendingSessionItems(branchId), item]);
}

/**
 * The sessions last seen to end, oldest first. A start can be answered after
 * its session's terminal event: the placeholder it would put up, or give the
 * session's id to, is for a session with nothing left to wait for.
 */
const endedSessionIds = new Set<string>();
const ENDED_SESSIONS_REMEMBERED = 200;

/**
 * Drop the placeholders of a session that ended.
 *
 * A placeholder stands in for a session's timeline row until a loaded
 * timeline has that row (`prunePendingSessionItems`). A session can end
 * with no row for any timeline to have: a rebase or a squash that is stopped
 * takes its pending commit with it, and so does a rebase that had nothing to
 * do. When that happens before a timeline with the row was loaded, nothing
 * ever prunes the placeholder and the card shows "Squashing… Generating
 * commit" until the app restarts. So the end of the session ends the
 * placeholder. What the session left, a finished or failed row or nothing,
 * is in the timeline its terminal event has the card load again.
 */
export function endPendingSession(sessionId: string): void {
  // Re-inserting moves the id to the newest end.
  endedSessionIds.delete(sessionId);
  endedSessionIds.add(sessionId);
  if (endedSessionIds.size > ENDED_SESSIONS_REMEMBERED) {
    const oldest = endedSessionIds.values().next().value;
    if (oldest !== undefined) endedSessionIds.delete(oldest);
  }
  // Collected first: writing a branch's list changes the map being walked.
  const holders = [...pendingSessionItemsByBranch].filter(([, items]) =>
    items.some((item) => item.sessionId === sessionId)
  );
  for (const [branchId, items] of holders) {
    writePendingSessionItems(
      branchId,
      items.filter((item) => item.sessionId !== sessionId)
    );
  }
}

/** A session is running, again or for the first time: it has not ended. */
export function pendingSessionStarted(sessionId: string): void {
  endedSessionIds.delete(sessionId);
}

function sessionModeForPendingType(type: PendingSessionItemType): BranchSessionType {
  switch (type) {
    case 'generating-note':
    case 'queued-note':
      return 'note';
    case 'generating-review':
    case 'queued-review':
      return 'review';
    default:
      return 'commit';
  }
}

function pendingSessionTypeForMode(mode: BranchSessionType): PendingSessionItemType {
  switch (mode) {
    case 'note':
      return 'generating-note';
    case 'review':
      return 'generating-review';
    default:
      return 'pending-commit';
  }
}

function queuedSessionTypeForMode(mode: BranchSessionType): PendingSessionItemType {
  switch (mode) {
    case 'note':
      return 'queued-note';
    case 'review':
      return 'queued-review';
    default:
      return 'queued-commit';
  }
}

function pendingSessionTypeForStatus(
  mode: BranchSessionType,
  status: BranchSessionLaunchStatus
): PendingSessionItemType {
  return status === 'queued' ? queuedSessionTypeForMode(mode) : pendingSessionTypeForMode(mode);
}

export function updatePendingSession(
  branchId: string,
  key: string,
  sessionId: string,
  sessionStatus: BranchSessionLaunchStatus,
  queueMeta?: string,
  runningMeta?: string
): void {
  // The session ended before its start was answered: see `endPendingSession`.
  if (endedSessionIds.has(sessionId)) {
    removePendingSession(branchId, key);
    return;
  }
  writePendingSessionItems(
    branchId,
    readPendingSessionItems(branchId).map((item) => {
      if (item.key !== key) return item;

      const mode = sessionModeForPendingType(item.type);
      return {
        ...item,
        type: pendingSessionTypeForStatus(mode, sessionStatus),
        sessionId,
        secondaryMeta: sessionStatus === 'queued' ? (queueMeta ?? item.secondaryMeta) : runningMeta,
      };
    })
  );
}

export function removePendingSession(branchId: string, key: string): void {
  writePendingSessionItems(
    branchId,
    readPendingSessionItems(branchId).filter((item) => item.key !== key)
  );
}

export function prunePendingSessionItems(branchId: string, timeline: BranchTimeline): Set<string> {
  const persistedSessionIds = new Set<string>();
  for (const commit of timeline.commits) {
    if (commit.sessionId) persistedSessionIds.add(commit.sessionId);
  }
  for (const note of timeline.notes) {
    if (note.sessionId) persistedSessionIds.add(note.sessionId);
  }
  for (const review of timeline.reviews) {
    if (review.sessionId) persistedSessionIds.add(review.sessionId);
  }

  const prunedSessionIds = new Set<string>();
  const nextItems = readPendingSessionItems(branchId).filter((item) => {
    if (item.sessionId && persistedSessionIds.has(item.sessionId)) {
      prunedSessionIds.add(item.sessionId);
      return false;
    }
    return true;
  });
  writePendingSessionItems(branchId, nextItems);
  return prunedSessionIds;
}

export function hasPendingSessionStart(branchId: string): boolean {
  return getPendingSessionItems(branchId).some((item) => !item.sessionId);
}

function isQueuedPendingType(type: PendingSessionItemType): boolean {
  return type === 'queued-commit' || type === 'queued-note' || type === 'queued-review';
}

/**
 * What the branch's pending starts mean to the next one: the part of
 * `BranchSessionQueueOptions` that the timeline cannot give, because these
 * rows are not on it yet.
 *
 * Serial and independent starts are kept apart. A serial start that is
 * unanswered or queued is something the next serial start lines up behind.
 * An independent one is not: it asks for a parallel slot, not for the
 * branch's worktree, so it is counted against the cap instead.
 */
export interface PendingQueueState {
  hasPendingSessionStart: boolean;
  hasPendingQueuedSession: boolean;
  pendingImplementations: number;
  hasPendingQueuedImplementation: boolean;
}

export function pendingQueueState(branchId: string): PendingQueueState {
  const items = getPendingSessionItems(branchId);
  const serial = items.filter((item) => !item.independent);
  const independent = items.filter((item) => item.independent);
  return {
    hasPendingSessionStart: serial.some((item) => !item.sessionId),
    hasPendingQueuedSession: serial.some((item) => isQueuedPendingType(item.type)),
    pendingImplementations: independent.filter((item) => !isQueuedPendingType(item.type)).length,
    hasPendingQueuedImplementation: independent.some((item) => isQueuedPendingType(item.type)),
  };
}

function pendingSessionTitleForMode(mode: BranchSessionType, prompt: string): string {
  const trimmed = prompt.trim();
  if (mode === 'review') return 'Code Review';
  if (trimmed) return trimmed;
  return mode === 'note' ? 'Untitled note' : 'Pending commit';
}

function pendingSessionMetaForMode(mode: BranchSessionType): string {
  switch (mode) {
    case 'note':
      return 'Starting note session...';
    case 'review':
      return 'Starting review session...';
    default:
      return 'Starting commit session...';
  }
}

/**
 * What a queued start's placeholder row says it is waiting for. An
 * independent commit session waits for a parallel slot, not for the session
 * in the branch's worktree.
 */
export function queuedSessionMeta(
  timeline: BranchTimeline | null | undefined,
  commitMode: CommitMode = 'serial'
): string {
  if (!timeline) return 'Queued \u2014 waiting for workspace\u2026';
  return commitMode === 'independent'
    ? WAITING_FOR_PARALLEL_SLOT
    : 'Queued \u2014 waiting for current session\u2026';
}

interface StartOrQueueBranchSessionOptions {
  branchId: string;
  isRemote: boolean;
  mode: BranchSessionType;
  prompt: string;
  provider?: string | null;
  imageIds?: string[];
  launchContext?: BranchSessionLaunchContext;
  acpConfigSelection?: AcpConfigSelection | null;
  /**
   * `independent` asks for a commit session that implements in a side
   * worktree of its own, in parallel with the branch's other work. Only
   * read for a commit session; the backend refuses it where it is not
   * available and the refusal is shown as the start's error.
   */
  commitMode?: CommitMode;
  getTimeline?: () => BranchTimeline | null;
  onTimelineRefresh?: () => void | Promise<void>;
  willQueueHint?: boolean;
  queueMeta?: string;
  errorTitle?: string;
}

export async function startOrQueueBranchSessionWithPending({
  branchId,
  isRemote,
  mode,
  prompt,
  provider,
  imageIds = [],
  launchContext,
  acpConfigSelection = null,
  commitMode,
  getTimeline,
  onTimelineRefresh,
  willQueueHint,
  queueMeta,
  errorTitle = 'Unable to start session',
}: StartOrQueueBranchSessionOptions): Promise<BranchSessionResponse | null> {
  const timeline = getTimeline?.() ?? null;
  const pendingKey = `session-start-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  const independent = mode === 'commit' && commitMode === 'independent';
  const pendingQueueMeta =
    queueMeta ?? queuedSessionMeta(timeline, independent ? 'independent' : 'serial');
  const willQueue =
    willQueueHint ??
    shouldQueueBranchSession({
      mode,
      commitMode: independent ? 'independent' : 'serial',
      timeline,
      ...pendingQueueState(branchId),
    });

  addPendingSession(branchId, {
    key: pendingKey,
    type: willQueue ? queuedSessionTypeForMode(mode) : pendingSessionTypeForMode(mode),
    title: pendingSessionTitleForMode(mode, prompt),
    secondaryMeta: willQueue ? pendingQueueMeta : pendingSessionMetaForMode(mode),
    independent: independent || undefined,
  });

  try {
    const agents = isRemote ? REMOTE_AGENTS : agentState.providers;
    const result = await commands.startOrQueueBranchSession(
      branchId,
      prompt,
      mode,
      provider ?? getPreferredAgent(agents) ?? undefined,
      imageIds.length > 0 ? imageIds : undefined,
      launchContext,
      acpConfigSelection ?? undefined,
      independent ? 'independent' : undefined
    );

    if (!result || !result.sessionId) {
      throw new Error('Failed to start session: no session ID returned');
    }

    updatePendingSession(
      branchId,
      pendingKey,
      result.sessionId,
      result.sessionStatus,
      pendingQueueMeta,
      // A running independent session has no worktree yet: the backend makes
      // it after answering the start.
      independent ? PREPARING_WORKTREE : undefined
    );

    try {
      await onTimelineRefresh?.();
    } catch (e) {
      console.warn('Failed to refresh branch timeline after session start:', e);
    }

    return result;
  } catch (e) {
    removePendingSession(branchId, pendingKey);
    toast.error(errorTitle, {
      description: e instanceof Error ? e.message : String(e),
      duration: Infinity,
    });
    return null;
  }
}
