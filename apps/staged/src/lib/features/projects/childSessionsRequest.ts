/**
 * The request ProjectSection reads its project sessions' in-flight repo
 * sessions with: one for all of the sessions asked about, where it used to
 * be one per session.
 *
 * Home shows a section per project, and some changes have all of them ask
 * again at once (a `timeline-invalidated` that names no branch). So the
 * sections that ask in the same tick share the request as well, and each is
 * handed the entries for the sessions it named.
 */

import { listChildSessionsByParent } from '../../commands';
import { createTickBatch } from '../../shared/tickBatch';
import type { ChildSessionInfo } from '../../types';

const requests = createTickBatch<ChildSessionInfo[]>(listChildSessionsByParent);

/**
 * The in-flight repo sessions of each of `parentSessionIds`, keyed by parent.
 * A session with none in flight has no entry. Asking about no session sends
 * nothing.
 */
export function loadChildSessions(
  parentSessionIds: readonly string[]
): Promise<Record<string, ChildSessionInfo[]>> {
  return requests.ask(parentSessionIds);
}
