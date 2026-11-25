/**
 * The composer's "Run in parallel" switch: whether a commit session may be
 * started in the independent mode, and what the switch says about it.
 *
 * An independent commit session implements its change in a private worktree
 * beside the branch's other work, then lands its commits through the
 * branch's queue. The backend refuses the mode on a remote branch and for an
 * agent that cannot work in a second directory (`independent_mode_availability`
 * in `src-tauri/src/session_commands/independent.rs`), so the switch is
 * disabled, with the reason, wherever the start would be refused.
 */

/** What the switch needs to know about an installed agent. */
export interface ParallelSessionProvider {
  id: string;
  label: string;
  /** From the backend's own list (`AcpProviderInfo.supportsIndependentSessions`). */
  supportsIndependentSessions?: boolean;
}

/** What the switch says while the mode is on offer. */
export const PARALLEL_SESSION_HINT =
  'Implements in its own worktree beside the branch’s other work, then lands in start order.';

/**
 * Why a commit session cannot run in parallel here, or null when it can.
 *
 * `providerId` is the agent the session would run on. Whether it supports
 * the mode is read from `providers`, the installed agents as the backend
 * reported them, so the list of supported agents is kept in one place.
 */
export function parallelUnavailableReason({
  remote,
  providerId,
  providers,
  providersLoaded,
}: {
  /** The branch is on a remote workstation. */
  remote: boolean;
  providerId: string | null | undefined;
  providers: readonly ParallelSessionProvider[];
  /** Whether agent discovery has answered yet. */
  providersLoaded: boolean;
}): string | null {
  // A remote branch has one clone per repository and no worktrees, whatever
  // the agent, so it is decided before the agent is looked at.
  if (remote) return 'Not available on a remote branch.';
  if (!providersLoaded) return 'Looking for installed agents…';
  if (!providerId) return 'Not available: no installed agent was found.';
  const provider = providers.find((candidate) => candidate.id === providerId);
  if (provider?.supportsIndependentSessions) return null;
  return `Not available with ${provider?.label ?? providerId}.`;
}
