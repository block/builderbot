import { awaitsLanding, isImplementingPhase } from '../../shared/independentPhase';
import type { IndependentPhase, PipelineKind } from '../../types';
import {
  RECONCILE_NO_WORKSPACE,
  RECONCILE_PROMPT_NOT_RECEIVED,
  RECONCILE_TURN_UNDETERMINED,
  RECONCILE_WORKSTATION_GONE,
} from '../../shared/disconnectedSession';

export type ArtifactKind = 'commit' | 'note' | 'review';

const artifactNoun: Record<ArtifactKind, string> = {
  commit: 'commit',
  note: 'note',
  review: 'comments',
};

/**
 * Reconcile messages on a Blox session Staged ended because it couldn't
 * follow the turn, not because anyone stopped it: the row's `interrupted`
 * reason would otherwise read as a user Stop.
 */
const RECONCILE_INTERRUPTIONS: ReadonlySet<string> = new Set([
  RECONCILE_TURN_UNDETERMINED,
  RECONCILE_NO_WORKSPACE,
  RECONCILE_PROMPT_NOT_RECEIVED,
]);

/**
 * The `rateLimitKind` of a `rate_limited` pause whose turn failed because the
 * agent could not reach its model provider, not because of an API limit
 * (`NETWORK_PAUSE_KIND` in `src-tauri/src/rate_limit_scheduler.rs`).
 */
export const NETWORK_PAUSE_KIND = 'network';

/**
 * The `reason` in a network pause's retry bookkeeping while it waits behind
 * the scheduler's network gate (`NETWORK_WAIT_REASON` in
 * `src-tauri/src/rate_limit_scheduler.rs`). Such a row's `nextRetryAt` is the
 * time it paused, not the time of its next attempt.
 */
export const NETWORK_WAIT_REASON = 'network_wait';

/** What a network pause says wherever it is named: the row subtitle and the chat alert. */
export const NETWORK_PAUSED = 'Paused: network unavailable.';
/**
 * The same, with the promise of an automatic resume. Only for a session the
 * backend says will resume by itself (`Session.willAutoResume`).
 */
export const NETWORK_PAUSED_RESUMES = `${NETWORK_PAUSED} Resumes when the connection returns.`;

/** Whether a `rate_limited` pause with this `rateLimitKind` is a network pause. */
export function isNetworkPause(rateLimitKind: string | null | undefined): boolean {
  return rateLimitKind === NETWORK_PAUSE_KIND;
}

/** The session fields `failedArtifactSubtitle` reads beyond the completion reason. */
export interface FailedArtifactDetails {
  /** The session's error: reconcile's messages say more than its completion reason does. */
  errorMessage?: string | null;
  /** Dates an API-limit pause's subtitle. */
  rateLimitResetsAt?: string | null;
  /** Tells a network pause from an API-limit pause. */
  rateLimitKind?: string | null;
  /** The note row's `NoteTimelineItem.isPollingForNote`. */
  isPollingForNote?: boolean;
  /**
   * The phase an independent commit session ended in. A session that stops
   * or fails keeps its phase, so this says which part did not finish.
   */
  independentPhase?: IndependentPhase | null;
  /** The session's status, which with `pipelineKind` tells a pipeline that stopped itself. */
  sessionStatus?: string | null;
  /** The git pipeline the session ran, for a rebase or squash row. */
  pipelineKind?: PipelineKind | null;
}

/**
 * How the reason on a queued session that was skipped begins: the session it
 * waited on failed, was cancelled or was itself skipped (`SKIPPED_BECAUSE`
 * in the backend's `pipeline_dependency`). The reason is a sentence for the
 * user, as in "Skipped because the push of 'feat-a' failed.", which is what
 * "Restack children" leaves on the restack of a branch stacked on one whose
 * push did not happen.
 */
export const DEPENDENCY_SKIPPED_PREFIX = 'Skipped because';

/**
 * How the error of a pipeline that stopped itself goes from the step's name
 * to what the step said: "<step> failed:\n\n<output>"
 * (`aborted_pipeline_error` in the backend's `session_runner`).
 */
const STEP_FAILED_WITH_OUTPUT = ' failed:\n\n';

/**
 * What a git pipeline said when it stopped itself, on one line, or null for
 * a session that did not end that way.
 *
 * A pipeline step can refuse to go on, with no agent involved: a squash's
 * guard refuses a branch that carries its parent's commits ("Restack first:
 * …"). The session then ends in `error` with its turn complete, where one
 * whose agent failed ends as `crashed`, and its row stays on the timeline.
 * "Session finished — no commit created" would say that nothing was squashed
 * and not why; the step's own words do. The row's `title` has them in full
 * when the line is cut short.
 */
export function stoppedPipelineReason(
  completionReason: string | null | undefined,
  { sessionStatus, pipelineKind, errorMessage }: FailedArtifactDetails
): string | null {
  if (!pipelineKind || sessionStatus !== 'error' || completionReason !== 'turn_complete') {
    return null;
  }
  if (!errorMessage) return null;
  const at = errorMessage.indexOf(STEP_FAILED_WITH_OUTPUT);
  const said = at === -1 ? errorMessage : errorMessage.slice(at + STEP_FAILED_WITH_OUTPUT.length);
  return said.replace(/\s+/g, ' ').trim() || null;
}

/**
 * What a failed row calls the thing that ended, and what it left undone.
 *
 * An independent commit session names the part that did not finish. One
 * that ended while implementing left nothing to land. One that ended while
 * landing (or while waiting to) has its commits, in its own worktree: what
 * is missing is those commits on the branch, and saying "no commit created"
 * would be wrong.
 */
function failureWording(
  noun: string,
  independentPhase: IndependentPhase | null | undefined
): { subject: string; nothing: string; nothingYet: string } {
  if (awaitsLanding(independentPhase)) {
    return {
      subject: 'Integration',
      nothing: 'commit not on the branch',
      nothingYet: 'commit not on the branch yet',
    };
  }
  return {
    subject: isImplementingPhase(independentPhase) ? 'Implementation' : 'Session',
    nothing: `no ${noun} created`,
    nothingYet: `no ${noun} yet`,
  };
}

/**
 * The subtitle of a timeline row whose session ended without producing its
 * artifact.
 */
export function failedArtifactSubtitle(
  completionReason: string | null | undefined,
  kind: ArtifactKind,
  {
    errorMessage,
    rateLimitResetsAt,
    rateLimitKind,
    isPollingForNote = false,
    independentPhase,
    sessionStatus,
    pipelineKind,
  }: FailedArtifactDetails = {}
): string {
  const noun = artifactNoun[kind];
  if (errorMessage === RECONCILE_WORKSTATION_GONE) {
    return `Workstation deleted — no ${noun} created`;
  }
  if (errorMessage && RECONCILE_INTERRUPTIONS.has(errorMessage)) {
    return `Session interrupted — no ${noun} created`;
  }
  // The session never started, so it neither finished nor stopped: the row
  // says what it was waiting on.
  if (errorMessage?.startsWith(DEPENDENCY_SKIPPED_PREFIX)) return errorMessage;
  // A pipeline that stopped itself says why in its own words.
  const stopped = stoppedPipelineReason(completionReason, {
    sessionStatus,
    pipelineKind,
    errorMessage,
  });
  if (stopped) return stopped;
  // Only a commit session has a phase, and only a local one: the remote
  // cases above and below never meet it.
  const { subject, nothing, nothingYet } = failureWording(noun, independentPhase);
  switch (completionReason) {
    case 'crashed':
      return `${subject} crashed — ${nothing}`;
    case 'remote_agent_lost':
      return `Workspace agent lost — no ${noun} created`;
    case 'rate_limited':
      // The subtitle says why the session paused and makes no promise
      // either way. Whether it will resume by itself shows on the row's
      // button ("Resume now" or "Resume", `resumeButtonLabel`) and, in
      // words, in the chat alert.
      if (isNetworkPause(rateLimitKind)) return NETWORK_PAUSED;
      return rateLimitPausedSubtitle(rateLimitResetsAt) ?? `Paused by API limit — ${nothingYet}`;
    case 'app_quit':
      return `${subject} interrupted — ${nothing}`;
    // A detached remote session may still complete on its own while the
    // sweep is polling the workstation or an instance is storing the note it
    // found (`NoteTimelineItem.isPollingForNote`, see docs/note-delivery.md).
    // Past the poll window, or for a note that cannot be stored, nothing
    // arrives without a Resume, so "yet" would be a false promise.
    case 'detached':
      return isPollingForNote
        ? `Lost the remote session — no ${noun} created yet`
        : `Lost the remote session — no ${noun} created`;
    case 'project_session_interrupted':
      return `${subject} stopped by project session — ${nothing}`;
    case 'interrupted':
      return `${subject} stopped — ${nothing}`;
    case 'held_until_cap':
    case 'hold_stopped':
      return `${subject} stopped waiting on background work — ${nothing}`;
    default:
      // A landing that got this far without a commit on the branch did not
      // finish: it was refused before its turn, or its result did not pass
      // the checks and the branch was put back. An implementation that ends
      // with nothing committed simply finished, like a serial session.
      return awaitsLanding(independentPhase)
        ? `Integration failed — ${nothing}`
        : `${subject} finished — ${nothing}`;
  }
}

export function rateLimitPausedSubtitle(rateLimitResetsAt?: string | null): string | null {
  const resetTime = formatRateLimitResetTime(rateLimitResetsAt);
  if (resetTime) return `Paused by API limit — resets around ${resetTime}`;
  return null;
}

/**
 * When an API limit resets, for the pause copy; null without a usable time.
 * `now` is the moment the copy is read, which decides whether the date shows
 * (see `formatPauseTime`).
 */
export function formatRateLimitResetTime(
  rateLimitResetsAt?: string | null,
  now: Date = new Date()
): string | null {
  if (!rateLimitResetsAt) return null;
  const date = new Date(rateLimitResetsAt);
  if (Number.isNaN(date.getTime())) return null;
  return formatPauseTime(date, now);
}

/**
 * A time a paused session is waiting for, as its pause copy shows it: the
 * time alone when it falls on the day the copy is read, and the date ahead of
 * it otherwise. A weekly limit resets days later, and "resets around 9:00 AM"
 * would read as the next 9:00 AM.
 */
export function formatPauseTime(time: Date | number, now: Date = new Date()): string {
  const date = new Date(time);
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  if (sameDay) {
    return date.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });
  }
  return date.toLocaleString([], {
    month: 'short',
    day: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
  });
}
