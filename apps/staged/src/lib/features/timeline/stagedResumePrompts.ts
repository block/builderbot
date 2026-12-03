import { RESUME_PROMPT } from '../../shared/resumePrompt';

/**
 * The prompts Staged sends to pick a session back up without the user typing
 * anything, keyed by the name of the Rust constant that holds each one. The
 * backend persists them as plain `user` rows with no tagged block around
 * them, so their text is the only thing that tells them from a reply.
 *
 * - `AUTO_RETRY_RESUME_PROMPT`, `NETWORK_RESUME_PROMPT`
 *   (`rate_limit_scheduler.rs`): the automatic resume after a rate-limit or
 *   network pause. The first is also what every Resume button sends
 *   (`RESUME_PROMPT`).
 * - `AUTH_RESUME_PROMPT` (`session_runner/auth_resume.rs`): the one resume of
 *   a turn the agent ended with `auth_required` while its other sessions
 *   worked on. Sent inside the run, so the session never left `running`.
 * - `REPO_SESSION_RESUME_PROMPT`, `PROJECT_SESSION_RESUME_PROMPT`,
 *   `PROJECT_SESSION_WAITING_RESUME_PROMPT` (`launch_resume/plan.rs`): the
 *   resume of a session that was running when Staged was closed. A project
 *   session gets the second or the third by whether it has a wake-up armed.
 *
 * Nothing at runtime connects these strings to the backend's;
 * `stagedResumePrompts.test.ts` reads the Rust sources and fails when a
 * prompt is reworded or a new one is added on one side only. The same goes
 * for {@link STAGED_RESUME_PROMPT_PREFIXES}.
 */
export const STAGED_RESUME_PROMPTS: Readonly<Record<string, string>> = {
  AUTO_RETRY_RESUME_PROMPT: RESUME_PROMPT,
  NETWORK_RESUME_PROMPT:
    'Your previous turn was cut off by a network error before it finished. Check the state of your work, then continue where you left off.',
  AUTH_RESUME_PROMPT:
    'Your previous turn was cut off by an authentication error before it finished. Check the state of your work, then continue where you left off.',
  REPO_SESSION_RESUME_PROMPT:
    'Staged was closed and relaunched while you were working, so your previous turn was interrupted. Check the working tree (for example `git status` and `git log -1`) before continuing, then continue where you left off.',
  PROJECT_SESSION_RESUME_PROMPT:
    'Staged was closed and relaunched while you were working. The repo sessions you started were restarted where possible; check any handle you were waiting on with `wait_for_repo_session`. For sessions that will take more than a few minutes, call `wake_when_repo_sessions_end` with their handles and end your turn instead of waiting in a loop. No wake-up is in place for this session now, even if you asked for one earlier, so ask again before you end your turn if sessions are still running. A handle that reports `cancelled` or `failed` with reason `app_quit` could not be restarted and may be continued with `continue_repo_session` to finish its own goal, or started again. Then continue where you left off.',
  PROJECT_SESSION_WAITING_RESUME_PROMPT:
    'Staged was closed and relaunched while you were working. The repo sessions you started were restarted where possible; check any handle you were waiting on with `wait_for_repo_session`. For sessions that will take more than a few minutes, call `wake_when_repo_sessions_end` with their handles and end your turn instead of waiting in a loop. The wake-up you asked for before Staged was closed is still in place; calling the tool again replaces it. A handle that reports `cancelled` or `failed` with reason `app_quit` could not be restarted and may be continued with `continue_repo_session` to finish its own goal, or started again. Then continue where you left off.',
};

/**
 * The prompts Staged sends on its own whose text is built for the session
 * they go to, so only how they start is fixed. Keyed like
 * {@link STAGED_RESUME_PROMPTS}; each value is the prompt's first sentence.
 *
 * - `INTEGRATION_RESUME_PROMPT` (`session_runner/integration/prompt.rs`): the
 *   request to an independent commit session to land its commits on the
 *   branch. The rest names the session's worktrees and commits, and may end
 *   with a message the user queued while the session waited.
 * - `RESTART_RESUME_PROMPT` (`session_commands/restart.rs`): what an
 *   independent commit session is told when it is continued after its
 *   commits landed. The rest names its new worktree and base, and ends with
 *   the message it was continued with, when the user wrote one.
 */
export const STAGED_RESUME_PROMPT_PREFIXES: Readonly<Record<string, string>> = {
  INTEGRATION_RESUME_PROMPT: 'Your implementation is ready to land on the branch.',
  RESTART_RESUME_PROMPT:
    'Your commits have landed on the branch, and this session is being continued.',
};

const RESUME_PROMPT_TEXTS = new Set(Object.values(STAGED_RESUME_PROMPTS));
const RESUME_PROMPT_PREFIXES = Object.values(STAGED_RESUME_PROMPT_PREFIXES);

/**
 * Whether `text`, with its whitespace collapsed, is one of Staged's resume
 * prompts, or starts with the fixed sentence of one that is built per
 * session. The sentence has to end there: a reply that only begins with the
 * same words is the user's.
 */
export function isStagedResumePrompt(text: string): boolean {
  const collapsed = text.replace(/\s+/g, ' ').trim();
  if (RESUME_PROMPT_TEXTS.has(collapsed)) return true;
  return RESUME_PROMPT_PREFIXES.some(
    (prefix) => collapsed === prefix || collapsed.startsWith(`${prefix} `)
  );
}
