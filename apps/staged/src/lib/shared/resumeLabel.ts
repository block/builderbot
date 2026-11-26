/**
 * The label of a session's Resume button, wherever one is shown: the session
 * chat, a branch timeline row, a project notes row.
 *
 * "Resume now" is a promise: the session will resume by itself, and the
 * button only brings that forward. A paused session Staged will not resume
 * (it stopped with a tool call that may have been running, or Staged gave up
 * retrying) stays paused until someone presses the button, so there it reads
 * "Resume", as it does for a session that ended.
 *
 * `willAutoResume` is the backend's answer, sent with the session and with
 * each row built from one (`Session.willAutoResume` in `types.ts`).
 */
export function resumeButtonLabel(willAutoResume: boolean | null | undefined): string {
  return willAutoResume ? 'Resume now' : 'Resume';
}
