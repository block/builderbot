/**
 * ⌘1–⌘9 in the repo picker, where two handlers see one key.
 *
 * The search field's open dropdown numbers its items and picks one. The
 * form numbers its recent-repo chips and listens on the window, so the same
 * keydown reaches it afterwards. The dropdown marks a keydown it picked an
 * item for, and the form leaves that one alone.
 *
 * `defaultPrevented` would say the same of any handler that prevented the
 * key, for any reason. The mark is the dropdown's alone.
 */

const taken = new WeakSet<Event>();

/** The dropdown picked an item for this keydown. */
export function takeRepoShortcut(event: Event): void {
  taken.add(event);
}

/** Whether the dropdown picked an item for this keydown. */
export function repoShortcutTaken(event: Event): boolean {
  return taken.has(event);
}
