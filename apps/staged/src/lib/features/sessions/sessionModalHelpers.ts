import { normalizeDisplayRoots, type DisplayRootInput } from './pathDisplayRoots';
import { isResumableReason, type Session, type SessionMessage } from '../../types';
import {
  RECONCILE_MAY_STILL_RUN,
  RECONCILE_NO_WORKSPACE,
  RECONCILE_PROMPT_NOT_RECEIVED,
  RECONCILE_TURN_UNDETERMINED,
  RECONCILE_WORKSTATION_GONE,
  isReconcileCancelNotice,
} from '../../shared/disconnectedSession';
import {
  NETWORK_PAUSED,
  NETWORK_PAUSED_RESUMES,
  NETWORK_WAIT_REASON,
  formatPauseTime,
  formatRateLimitResetTime,
  isNetworkPause,
} from '../timeline/sessionFailureCopy';

/** A text snippet attached to a new-session prompt (modal-local, never persisted). */
export interface TextSnippet {
  id: string;
  label: string;
  text: string;
}

/** Build a short, single-line preview label for a snippet chip. */
export function snippetLabel(text: string, maxLength = 40): string {
  const collapsed = text.replace(/\s+/g, ' ').trim();
  if (!collapsed) return 'snippet';
  if (collapsed.length <= maxLength) return collapsed;
  return collapsed.slice(0, maxLength - 1).trimEnd() + '…';
}

/**
 * Fold attached text snippets into a prompt string. Each snippet is appended
 * wrapped in an `<attached-snippet>` block so the agent can distinguish pasted
 * context from the typed prompt. Snippets ride along regardless of mode.
 */
export function foldSnippetsIntoPrompt(prompt: string, snippets: { text: string }[]): string {
  return snippets.reduce(
    (acc, snippet) => `${acc}\n\n<attached-snippet>\n${snippet.text}\n</attached-snippet>`,
    prompt
  );
}

/**
 * The text inserted into `before` to produce `after`: whatever lies between
 * their longest common prefix and suffix. Pure deletions yield ''.
 *
 * Used to recover keystrokes typed while a mode-switch draft load was in
 * flight: they were typed over the outgoing mode's text, so the prompt as a
 * whole can't be kept, but the inserted part belongs to the incoming mode.
 *
 * This is a prefix/suffix diff, not a general-purpose one: a replacement
 * whose typed text shares boundary characters with the text it replaced
 * loses those characters (select-all over 'note text' then typing 'new'
 * yields 'ew'; 'fix bug' → 'fix bag' yields 'a'). The window is a single
 * store round-trip, so dropping a character or two there is accepted.
 */
export function insertedText(before: string, after: string): string {
  const max = Math.min(before.length, after.length);
  let prefix = 0;
  while (prefix < max && before[prefix] === after[prefix]) prefix++;
  let suffix = 0;
  while (
    suffix < max - prefix &&
    before[before.length - 1 - suffix] === after[after.length - 1 - suffix]
  ) {
    suffix++;
  }
  return after.slice(prefix, after.length - suffix);
}

export interface ParsedToolCall {
  name: string;
  args: Record<string, unknown>;
}

export interface ToolDisplay {
  verb: string;
  detail: string;
}

/**
 * Tail of the error message the backend writes on a `detached` remote note
 * session while its dead-session sweep is still polling the workstation for
 * the note (`AWAITING_REMOTE_NOTE_SUFFIX` in `src-tauri/src/session_runner.rs`,
 * which has a test pinning this file to the same text). The sweep replaces
 * the message once it gives up, so the tail is what tells the two apart.
 */
export const REMOTE_NOTE_POLL_SUFFIX =
  'the workstation agent may still be running, so Staged keeps checking for its note.';

/**
 * Phrase in the detail of a `detached` row whose connection was given up on
 * after a Stop the remote agent never acknowledged
 * (`UNACKNOWLEDGED_STOP_DETAIL_MARKER` in `src-tauri/src/session_runner.rs`,
 * pinned by the same backend test). Whether that Stop reached the agent is
 * unknowable, so the copy must not promise a note.
 */
export const REMOTE_NOTE_UNACKNOWLEDGED_STOP_MARKER = 'did not acknowledge the stop';

/** Whether this detached row came from a Stop the remote agent never acknowledged. */
export function isUnacknowledgedRemoteStop(errorMessage: string | null | undefined): boolean {
  return !!errorMessage?.includes(REMOTE_NOTE_UNACKNOWLEDGED_STOP_MARKER);
}

/**
 * Phrase in the message of a `detached` row whose turn ended while Staged
 * could not read its note outbox on the workstation
 * (`UNREAD_OUTBOX_DETAIL_MARKER` in `src-tauri/src/session_runner.rs`, pinned
 * by the same backend test). No connection was lost and the agent is not
 * still running, so the polling copy must not say either.
 */
export const REMOTE_NOTE_UNREAD_OUTBOX_MARKER = 'could not read its note from the workstation';

/** Whether this detached row's turn ended with its workstation note outbox unread. */
export function isUnreadRemoteOutbox(errorMessage: string | null | undefined): boolean {
  return !!errorMessage?.includes(REMOTE_NOTE_UNREAD_OUTBOX_MARKER);
}

/** Whether the backend's dead-session sweep is still polling the workstation for this row's note. */
export function isAwaitingRemoteNote(errorMessage: string | null | undefined): boolean {
  return !!errorMessage?.trimEnd().endsWith(REMOTE_NOTE_POLL_SUFFIX);
}

/**
 * Tail of the error message a Staged instance writes on a `detached` remote
 * note session while it stores the finished note it found on the workstation
 * (`STORING_REMOTE_NOTE_SUFFIX` in `src-tauri/src/session_runner.rs`, pinned
 * by the same backend test). A claim this old that never completed belongs to
 * an instance that died mid-store; the sweep polls the row again.
 */
export const REMOTE_NOTE_STORING_SUFFIX = 'storing the note it finished on the workstation.';

/** Whether a Staged instance is storing this row's note right now (or died trying). */
export function isStoringRemoteNote(errorMessage: string | null | undefined): boolean {
  return !!errorMessage?.trimEnd().endsWith(REMOTE_NOTE_STORING_SUFFIX);
}

/**
 * Which end-of-session notice the chat pane shows under the transcript.
 *
 * - `detached`: a lost remote session. Always the resumable notice, whatever
 *   `errorMessage` holds — the backend writes one on every detached row (the
 *   polling marker, the expired window, a known-bad note), and showing it as
 *   a raw destructive error would hide the Resume action and the "still
 *   checking" copy. The message itself comes from `sessionEndMessage`.
 * - `error`: the raw backend message for any other failed or killed run.
 * - `resumable`: the generic notice for the remaining resumable reasons.
 */
export function sessionEndNoticeKind(
  current: Pick<Session, 'status' | 'completionReason'> & Partial<Pick<Session, 'errorMessage'>>
): 'detached' | 'error' | 'resumable' | null {
  if (current.status === 'running' || current.status === 'queued') return null;
  if (current.completionReason === 'detached') return 'detached';
  if (
    (current.status === 'error' || current.status === 'cancelled') &&
    current.errorMessage &&
    !isReconcileCancelNotice(current.status, current.errorMessage)
  ) {
    return 'error';
  }
  return isResumableReason(current.completionReason) ? 'resumable' : null;
}

/**
 * The resumable-session notice: why the session ended. A Blox session that
 * Staged settled after losing its connection (see `disconnectedSession.ts`)
 * says what Staged found instead of, or as well as, the generic reason.
 */
export function sessionEndMessage(
  current: Pick<Session, 'completionReason'> &
    Partial<
      Pick<
        Session,
        | 'errorMessage'
        | 'providerMetadata'
        | 'rateLimitResetsAt'
        | 'rateLimitKind'
        | 'willAutoResume'
      >
    >
): string {
  switch (current.errorMessage) {
    case RECONCILE_TURN_UNDETERMINED:
      return 'Staged couldn’t tell whether this turn finished on the workstation.';
    case RECONCILE_NO_WORKSPACE:
      return 'Staged couldn’t find this session’s workstation.';
    case RECONCILE_PROMPT_NOT_RECEIVED:
      return 'Staged lost its connection before your last message reached the workstation, so the agent never saw it.';
    case RECONCILE_MAY_STILL_RUN:
      return `${endReasonMessage(current)} The workstation didn’t confirm the stop, so the turn may still be running there.`;
    default:
      if (current.completionReason === 'detached') {
        return detachedEndMessage(current.errorMessage);
      }
      return endReasonMessage(current);
  }
}

/**
 * The notice for a lost remote session. While the backend's sweep is still
 * polling the workstation the copy says so; the other detached messages (the
 * poll window ran out, a note with a broken diagram, a note that could not be
 * stored) are written for the user and already say what Resume will do.
 */
function detachedEndMessage(errorMessage: string | null | undefined): string {
  if (isAwaitingRemoteNote(errorMessage)) {
    if (isUnacknowledgedRemoteStop(errorMessage)) {
      return (
        'You stopped this remote session, but the workstation did not confirm it in time. ' +
        'The stop may still have reached the agent, so a note may or may not appear; ' +
        'Staged is checking the workstation and will complete the session if one does.'
      );
    }
    if (isUnreadRemoteOutbox(errorMessage)) {
      return (
        'The turn of this remote session ended, but Staged could not read its note from the ' +
        'workstation. Staged keeps checking and will complete the session when it finds the ' +
        'note.'
      );
    }
    return (
      'Staged lost the connection to this remote session. The workstation agent may still ' +
      'be running; Staged is checking for its note and will complete the session when it ' +
      'appears.'
    );
  }
  if (isStoringRemoteNote(errorMessage)) {
    return (
      'Staged lost the connection to this remote session, but the workstation agent ' +
      'finished its note. Staged is storing it and will complete the session.'
    );
  }
  const message = errorMessage?.trim();
  if (message) return message;
  return 'Staged lost this remote session before it delivered its result.';
}

function endReasonMessage(
  current: Pick<Session, 'completionReason'> & Partial<RateLimitPauseFields>
): string {
  switch (current.completionReason) {
    case 'crashed':
      return 'This session ended unexpectedly.';
    case 'remote_agent_lost':
      return 'This session’s agent stopped running on its workspace.';
    case 'rate_limited':
      return rateLimitEndMessage(current);
    case 'detached':
      return 'Staged lost this remote session before it delivered its result.';
    case 'app_quit':
      return 'This session was interrupted when Staged closed.';
    case 'project_session_interrupted':
      return 'This session was stopped by its project session.';
    case 'interrupted':
      return 'You stopped this session.';
    case 'held_until_cap':
      return 'Staged stopped waiting for this session’s background work.';
    case 'hold_stopped':
      return 'The wait for this session’s background work was stopped.';
    default:
      return 'This session can be resumed.';
  }
}

/** The session fields the notice for a `rate_limited` pause reads. */
type RateLimitPauseFields = Pick<
  Session,
  'providerMetadata' | 'rateLimitResetsAt' | 'rateLimitKind' | 'willAutoResume'
>;

const API_LIMIT_PAUSED = 'This session paused because the provider reported an API limit.';

/**
 * Why a rate-limited session paused and what happens next. A network pause
 * is the same pause under another kind, and has its own copy.
 *
 * Whether the session will resume by itself is `willAutoResume`, the
 * backend's answer, and nothing here decides it again. The scheduler's
 * bookkeeping in `providerMetadata.staged.rateLimitAutoRecovery` only fills
 * in the detail: when the retry is, or that the retries ran out. A pause
 * with no bookkeeping yet has nothing to add, and falls back to the
 * provider's reset time.
 */
function rateLimitEndMessage(current: Partial<RateLimitPauseFields>): string {
  const recovery = rateLimitAutoRecovery(current.providerMetadata);
  const willAutoResume = current.willAutoResume === true;
  if (isNetworkPause(current.rateLimitKind)) {
    return networkPauseEndMessage(willAutoResume, recovery);
  }
  if (willAutoResume) {
    if (recovery?.nextRetryAt && recovery.attempt && recovery.maxAttempts) {
      return `${API_LIMIT_PAUSED} It will retry around ${formatPauseTime(recovery.nextRetryAt)} (attempt ${recovery.attempt}/${recovery.maxAttempts}).`;
    }
  } else if (recovery?.gaveUpAt) {
    return `${API_LIMIT_PAUSED} Auto-retry gave up after ${recovery.attempt ?? 'several'} attempts.`;
  } else if (recovery) {
    return `${API_LIMIT_PAUSED} Resume manually when ready.`;
  }
  const resetTime = formatRateLimitResetTime(current.rateLimitResetsAt);
  if (resetTime) {
    return `${API_LIMIT_PAUSED} It resets around ${resetTime}.`;
  }
  return API_LIMIT_PAUSED;
}

/**
 * The notice for a network pause. A row the scheduler gave up on, or will not
 * resume by itself, no longer resumes when the connection returns, so it says
 * what to do instead of repeating that promise. A pause with no bookkeeping
 * yet is neither: it says only that the session is paused.
 *
 * A row waiting behind the scheduler's network gate gets no retry time: its
 * `nextRetryAt` is the time it paused, and the gate's next probe time is not
 * exposed. Only a pause on the session's own backoff has a time to show.
 */
function networkPauseEndMessage(
  willAutoResume: boolean,
  recovery: RateLimitAutoRecovery | null
): string {
  if (!willAutoResume) {
    return recovery ? `${NETWORK_PAUSED} Resume manually when ready.` : NETWORK_PAUSED;
  }
  if (recovery?.nextRetryAt && recovery.reason !== NETWORK_WAIT_REASON) {
    return `${NETWORK_PAUSED_RESUMES} Trying again around ${formatPauseTime(recovery.nextRetryAt)}.`;
  }
  return NETWORK_PAUSED_RESUMES;
}

/**
 * A failed session's error, as the chat pane shows it. Reconcile's terse
 * "workstation no longer exists" is reframed around what it means for the
 * turn; any other message renders as written.
 */
export function sessionErrorMessage(errorMessage: string): string {
  if (errorMessage === RECONCILE_WORKSTATION_GONE) {
    return 'This session’s workstation no longer exists, so Staged couldn’t catch up with its last turn.';
  }
  return errorMessage;
}

/**
 * What a pane that watched its session go `disconnected` says once reconcile
 * settled it: a completed turn otherwise ends silently, and the transcript
 * catching up all at once would go unexplained. Other outcomes explain
 * themselves (an error's message, `sessionEndMessage`).
 */
export function reconnectedOutcomeMessage(current: Pick<Session, 'status'>): string | null {
  if (current.status === 'completed') {
    return 'Staged reconnected to the workstation and caught up. The agent finished this turn.';
  }
  return null;
}

/**
 * The id of the newest user message loaded, or null when none is: the prompt
 * of the turn in flight, or of the last turn. A pane that watched its session
 * disconnect remembers it, so the reconnected note speaks for that turn only.
 */
export function newestUserMessageId(
  messages: Pick<SessionMessage, 'id' | 'role'>[]
): number | null {
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i].role === 'user') return messages[i].id;
  }
  return null;
}

/**
 * The scheduler's retry bookkeeping, as far as the pause notice words it.
 * Whether the session will resume is not read from here (`willAutoResume`).
 */
interface RateLimitAutoRecovery {
  attempt?: number;
  maxAttempts?: number;
  nextRetryAt?: number | null;
  gaveUpAt?: number | null;
  reason?: string | null;
}

function rateLimitAutoRecovery(
  providerMetadata: Record<string, unknown> | null | undefined
): RateLimitAutoRecovery | null {
  const staged = providerMetadata?.staged;
  if (!isRecord(staged)) return null;
  const recovery = staged.rateLimitAutoRecovery;
  if (!isRecord(recovery)) return null;
  return recovery as RateLimitAutoRecovery;
}

/**
 * Tags wrapping injected context blocks in prompts/messages (rendered as
 * collapsed cards). `wake-up` is the whole of the message Staged sends a
 * project session it wakes when the repo sessions it waited on have ended
 * (`WAKE_UP_TAG` in `src-tauri/src/session_wakeups/message.rs`).
 */
export const XML_BLOCK_TAGS = [
  'action',
  'branch-history',
  'launch-context',
  'pikchr-grammar',
  'wake-up',
] as const;

export type XmlBlockTag = (typeof XML_BLOCK_TAGS)[number];

/** The title of each tag's context card. */
const XML_BLOCK_LABELS: Record<XmlBlockTag, string> = {
  action: 'Action instructions',
  'branch-history': 'Branch history',
  'launch-context': 'Launch context',
  'pikchr-grammar': 'Pikchr grammar',
  'wake-up': 'Woken by Staged',
};

const TAG_ALTERNATION = XML_BLOCK_TAGS.join('|');

/** Pattern matching XML-tagged context blocks embedded in prompts/messages. */
const XML_BLOCK_PATTERN = new RegExp(`<(${TAG_ALTERNATION})>[\\s\\S]*?</\\1>`, 'g');

/** The same, capturing each block's body. */
const XML_BLOCK_BODY_PATTERN = `<(${TAG_ALTERNATION})>([\\s\\S]*?)</\\1>`;

/** One piece of a message: text somebody typed, or a tagged context block. */
export type XmlContentSegment =
  | { type: 'text'; text: string }
  | { type: 'xml-block'; tag: XmlBlockTag; label: string; content: string };

/**
 * Split a message into its typed text and its tagged context blocks, in
 * order. Text is trimmed and empty text is dropped, so a message that is
 * nothing but blocks (the `wake-up` message, a Pikchr correction) yields no
 * text segment and the chat renders its cards with no bubble under them.
 */
export function parseXmlBlockSegments(content: string): XmlContentSegment[] {
  const segments: XmlContentSegment[] = [];
  const tagPattern = new RegExp(XML_BLOCK_BODY_PATTERN, 'g');
  let lastIndex = 0;
  let match: RegExpExecArray | null;

  while ((match = tagPattern.exec(content)) !== null) {
    if (match.index > lastIndex) {
      const text = content.slice(lastIndex, match.index).trim();
      if (text) segments.push({ type: 'text', text });
    }
    const tag = match[1] as XmlBlockTag;
    segments.push({
      type: 'xml-block',
      tag,
      label: XML_BLOCK_LABELS[tag],
      content: match[2].trim(),
    });
    lastIndex = match.index + match[0].length;
  }

  if (lastIndex < content.length) {
    const text = content.slice(lastIndex).trim();
    if (text) segments.push({ type: 'text', text });
  }
  return segments;
}

const XML_OPEN_TAG_PATTERN = new RegExp(`<(${TAG_ALTERNATION})>`);

export function hasXmlBlocks(content: string): boolean {
  return XML_OPEN_TAG_PATTERN.test(content);
}

/** Strip XML-tagged context blocks (XML_BLOCK_TAGS) from display text. */
export function stripXmlTags(text: string): string {
  return text.replace(XML_BLOCK_PATTERN, '').trim();
}

export function parseToolCall(content: string): ParsedToolCall | null {
  try {
    const parsed = JSON.parse(content);
    if (parsed.name) {
      return {
        name: parsed.name,
        args: parsed.arguments || parsed.args || parsed.input || {},
      };
    }
  } catch {
    // not JSON
  }
  return null;
}

/**
 * Replace absolute paths that fall within any display root with relative paths.
 * If roots are empty/null, returns the text unchanged.
 *
 * Ancestor directories are also tried (up to 3 levels). This handles the
 * common case where the session's working directory includes a repo subpath
 * (e.g. `worktree_root/apps/staged`) but tool call paths reference the
 * worktree root directly.
 */
export function makePathsRelative(text: string, rootsInput: DisplayRootInput): string {
  const roots = normalizeDisplayRoots(rootsInput);
  if (roots.length === 0) return text;

  const direct = replaceRootPrefixes(text, roots);
  const fallback = replaceRootPrefixes(direct.text, ancestorRoots(roots));
  if (direct.matched || fallback.matched) return fallback.text;

  return text;
}

function pathSeparatorFor(root: string): '/' | '\\' {
  return root.includes('\\') && !root.includes('/') ? '\\' : '/';
}

function rootPrefix(root: string): string {
  if (root.endsWith('/') || root.endsWith('\\')) return root;
  return `${root}${pathSeparatorFor(root)}`;
}

function parentRoot(root: string): string | null {
  const trimmed = root.replace(/[/\\]+$/, '');
  const parentEnd = Math.max(trimmed.lastIndexOf('/'), trimmed.lastIndexOf('\\'));
  if (parentEnd <= 0) return null;

  const parent = trimmed.slice(0, parentEnd);
  if (/^[A-Za-z]:$/.test(parent)) return null;
  return parent;
}

function ancestorRoots(roots: string[]): string[] {
  const ancestors: string[] = [];
  const seen = new Set<string>();
  for (const root of roots) {
    let dir = root;
    for (let i = 0; i < 3; i++) {
      const parent = parentRoot(dir);
      if (!parent) break;
      if (!seen.has(parent)) {
        ancestors.push(parent);
        seen.add(parent);
      }
      dir = parent;
    }
  }
  return ancestors;
}

function replaceRootPrefixes(text: string, roots: string[]): { text: string; matched: boolean } {
  const prefixes = [...new Set(roots.map(rootPrefix))].sort((a, b) => b.length - a.length);
  let result = text;
  let matched = false;

  for (const prefix of prefixes) {
    if (!result.includes(prefix)) continue;
    matched = true;
    result = result.split(prefix).join('');
  }

  return { text: result, matched };
}

const TOOL_VERBS: Record<string, [past: string, present: string]> = {
  Run: ['Ran', 'Running'],
  Shell: ['Ran', 'Running'],
  Bash: ['Ran', 'Running'],
  Read: ['Read', 'Reading'],
  ReadFile: ['Read', 'Reading'],
  Write: ['Wrote', 'Writing'],
  WriteFile: ['Wrote', 'Writing'],
  Grep: ['Searched', 'Searching'],
  Search: ['Searched', 'Searching'],
  Glob: ['Listed', 'Listing'],
  Edit: ['Edited', 'Editing'],
  StrReplace: ['Edited', 'Editing'],
  Delete: ['Deleted', 'Deleting'],
  EditNotebook: ['Edited', 'Editing'],
  SemanticSearch: ['Searched', 'Searching'],
};

/** Pick the single most useful display value from structured tool args. */
function primaryArg(toolName: string, args: Record<string, unknown>): string {
  const str = (key: string) => {
    const v = args[key];
    return typeof v === 'string' ? v : undefined;
  };
  switch (toolName) {
    case 'Read':
    case 'ReadFile':
      return (
        str('file_path') ||
        str('path') ||
        parsedCommandString(args, ['read'], ['path', 'name']) ||
        ''
      );
    case 'Write':
    case 'WriteFile':
    case 'Edit':
    case 'Delete':
    case 'EditNotebook':
    case 'StrReplace':
      return (
        str('file_path') ||
        str('path') ||
        parsedCommandString(args, ['write', 'edit', 'delete'], ['path', 'name']) ||
        ''
      );
    case 'Run':
    case 'Shell':
    case 'Bash':
      return str('command') || str('cmd') || parsedCommandString(args, ['unknown'], ['cmd']) || '';
    case 'Grep':
    case 'Search':
    case 'SemanticSearch':
      return (
        str('pattern') || str('query') || parsedCommandString(args, ['search'], ['query']) || ''
      );
    case 'Glob':
      return (
        str('pattern') ||
        str('glob') ||
        parsedCommandString(args, ['glob'], ['query', 'path']) ||
        ''
      );
    default: {
      const formatted = formatArgs(args);
      return formatted.length > 200 ? formatted.slice(0, 200) + '…' : formatted;
    }
  }
}

function parsedCommandString(
  args: Record<string, unknown>,
  preferredTypes: string[],
  keys: string[]
): string | undefined {
  const commands = parsedCommands(args);
  const preferred = commands.filter((command) => {
    const type = command.type;
    return typeof type === 'string' && preferredTypes.includes(type);
  });
  for (const command of [...preferred, ...commands]) {
    for (const key of keys) {
      const value = command[key];
      if (typeof value === 'string' && value.trim()) return value;
    }
  }
}

function parsedCommands(args: Record<string, unknown>): Array<Record<string, unknown>> {
  const value = args.parsed_cmd ?? args.parsedCmd;
  if (!Array.isArray(value)) return [];
  return value.filter(isRecord);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

const TITLE_VERBS = new Set([
  'Add',
  'Analyze',
  'Apply',
  'Browse',
  'Build',
  'Check',
  'Close',
  'Commit',
  'Configure',
  'Connect',
  'Copy',
  'Create',
  'Debug',
  'Delete',
  'Deploy',
  'Download',
  'Edit',
  'Execute',
  'Explore',
  'Fetch',
  'Find',
  'Format',
  'Generate',
  'Get',
  'Initialize',
  'Install',
  'Launch',
  'List',
  'Load',
  'Merge',
  'Monitor',
  'Move',
  'Navigate',
  'Open',
  'Parse',
  'Pull',
  'Push',
  'Ran',
  'Read',
  'Remove',
  'Rename',
  'Reset',
  'Resolve',
  'Restart',
  'Run',
  'Save',
  'Search',
  'Send',
  'Set',
  'Start',
  'Stop',
  'Test',
  'Update',
  'Upload',
  'Validate',
  'Verify',
  'Write',
]);

function formatArgs(args: Record<string, unknown>): string {
  const entries = Object.entries(args);
  if (entries.length === 0) return '';
  return entries
    .map(([key, value]) => {
      const v = typeof value === 'string' ? value : JSON.stringify(value);
      return `${key}: ${v}`;
    })
    .join(', ');
}

/** Strip outer markdown code fences (handles truncated content missing the closing fence). */
export function stripCodeFences(content: string): string {
  const trimmed = content.trim();
  const m = trimmed.match(/^```\w*\n([\s\S]*?)(?:\n```\s*$|$)/);
  return m ? m[1].trimEnd() : content;
}

export interface ToolPairDisplay {
  pair: { call: { id: number; content: string }; result: { content: string } | null };
  verb: string;
  detail: string;
}

export interface VerbGroup {
  verb: string;
  items: ToolPairDisplay[];
}

const VERB_NOUNS: Record<string, string> = {
  Read: 'files',
  Reading: 'files',
  Ran: 'commands',
  Running: 'commands',
  Interrupted: 'calls',
  Searched: 'searches',
  Searching: 'searches',
  Edited: 'files',
  Editing: 'files',
  Wrote: 'files',
  Writing: 'files',
  Listed: 'listings',
  Listing: 'listings',
  Deleted: 'files',
  Deleting: 'files',
  Explored: 'files',
  Exploring: 'files',
};

export function groupByVerb(
  pairs: { call: { id: number; content: string }; result: { content: string } | null }[],
  repoDir?: DisplayRootInput,
  forcePastTense?: boolean
): VerbGroup[] {
  const groups: VerbGroup[] = [];
  for (const pair of pairs) {
    const pending = !pair.result && !forcePastTense;
    const { verb, detail } = formatToolDisplay(pair.call.content, repoDir, pending);
    const item: ToolPairDisplay = { pair, verb, detail };
    const last = groups[groups.length - 1];
    if (last && last.verb === verb) {
      last.items.push(item);
    } else {
      groups.push({ verb, items: [item] });
    }
  }
  return groups;
}

export function verbGroupSummary(group: { verb: string; items: readonly unknown[] }): string {
  const noun = VERB_NOUNS[group.verb] || 'items';
  return `${group.items.length} ${noun}`;
}

export function formatToolDisplay(
  content: string,
  repoDir?: DisplayRootInput,
  pending?: boolean
): ToolDisplay {
  const tenseIdx = pending ? 1 : 0;
  const parsed = parseToolCall(content);
  if (parsed) {
    // parsed.name may be a bare tool name ("Read") or a full ACP title
    // ("Read /path/to/file"). Try exact match first, then first-word match.
    let toolName = parsed.name;
    let entry = TOOL_VERBS[toolName];
    if (!entry) {
      const spaceIdx = parsed.name.indexOf(' ');
      if (spaceIdx > 0) {
        const firstWord = parsed.name.slice(0, spaceIdx);
        if (TOOL_VERBS[firstWord]) {
          toolName = firstWord;
          entry = TOOL_VERBS[firstWord];
        }
      }
    }
    if (entry) {
      const verb = entry[tenseIdx];
      const detail = makePathsRelative(primaryArg(toolName, parsed.args), repoDir);
      return { verb, detail };
    }
    // Unrecognized tool name — fall through to treat parsed.name as plain text
    content = parsed.name;
  }

  // Plain-text content: check TOOL_VERBS first (handles "Shell", "Bash ls", etc.)
  const spaceIdx = content.indexOf(' ');
  if (spaceIdx > 0) {
    const firstWord = content.slice(0, spaceIdx);
    const tvEntry = TOOL_VERBS[firstWord];
    if (tvEntry) {
      return {
        verb: tvEntry[tenseIdx],
        detail: makePathsRelative(content.slice(spaceIdx + 1), repoDir),
      };
    }
    if (TITLE_VERBS.has(firstWord)) {
      return { verb: firstWord, detail: makePathsRelative(content.slice(spaceIdx + 1), repoDir) };
    }
  } else {
    const tvEntry = TOOL_VERBS[content];
    if (tvEntry) {
      return { verb: tvEntry[tenseIdx], detail: '' };
    }
    if (TITLE_VERBS.has(content)) {
      return { verb: content, detail: '' };
    }
  }

  return { verb: pending ? 'Running' : 'Ran', detail: makePathsRelative(content, repoDir) };
}
