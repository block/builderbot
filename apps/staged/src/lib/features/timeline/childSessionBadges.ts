/**
 * Badge assembly for the repo sessions a project session spawned.
 *
 * A running project session normally shows its newest message as a
 * subtitle. When it has repo sessions in flight, those badges say more than
 * the hint does, so they take the subtitle's place until the children finish.
 *
 * A project session that ended its turn to be woken when its repo sessions
 * end (it armed a wake-up) reads as running, so its row is a running row:
 * the badges alone. The row does not say it is waiting.
 *
 * A project session that finished its turn without a wake-up keeps the
 * badges of children still in flight, behind a line saying how many it left
 * running.
 */

import type { ChildSessionInfo } from '../../types';
import { stillRunningLabel } from '../sessions/sessionWakeup';
import { sessionRowTitle, truncateTitle, type SessionRowKind } from './sessionRowTitle';

/**
 * Longest label a badge shows before clipping. The project column is narrow,
 * and the full title stays reachable through the badge's tooltip.
 */
export const CHILD_BADGE_TITLE_MAX_CHARS = 36;

export interface ChildSessionBadgeProps {
  /** Child session id — unique per badge, so two children in one repo keep two badges. */
  key: string;
  /** Drives the badge's colour, the same per-kind colour the branch timeline uses. */
  sessionType: SessionRowKind;
  /**
   * Queued children wait on the branch queue; running ones get a spinner,
   * disconnected ones (which may still be running remotely) a cloud-off icon,
   * and paused ones (parked by a rate limit or a lost network) a pause icon.
   */
  status: ChildSessionInfo['status'];
  /** The clipped label. */
  label: string;
  /** The whole title, for the tooltip. */
  title: string;
}

function asRowKind(sessionType: string): SessionRowKind {
  return sessionType === 'commit' || sessionType === 'review' ? sessionType : 'note';
}

/**
 * Project in-flight children onto badge props.
 *
 * Each badge is titled the way the branch timeline would title the same
 * session (`sessionRowTitle`), with `liveTitle` — a session's live ACP title
 * from the session stream — layered on top exactly as BranchTimeline layers
 * it on its rows. It is asked only for the children `runningChildSessionIds`
 * names, which are the ones the stream was asked for.
 */
export function buildChildSessionBadges(
  children: ChildSessionInfo[],
  liveTitle: (sessionId: string) => string | undefined = () => undefined
): ChildSessionBadgeProps[] {
  return children.map((child) => {
    const kind = asRowKind(child.sessionType);
    const title = sessionRowTitle(
      kind,
      child.title,
      hasLiveTitle(child) ? liveTitle(child.sessionId) : undefined
    );
    return {
      key: child.sessionId,
      sessionType: kind,
      status: child.status,
      label: truncateTitle(title, CHILD_BADGE_TITLE_MAX_CHARS),
      title,
    };
  });
}

/** A child whose title can still change. A queued one has no agent yet. */
function hasLiveTitle(child: ChildSessionInfo): boolean {
  return child.status === 'running';
}

/**
 * The children whose titles can still change: these are asked of the session
 * stream at its title level (status and title, no transcript rows) alongside
 * their parents, so a badge picks up an ACP title the way the branch card's
 * row does.
 */
export function runningChildSessionIds(childrenBySession: Record<string, ChildSessionInfo[]>) {
  const ids: string[] = [];
  for (const children of Object.values(childrenBySession)) {
    for (const child of children) {
      if (hasLiveTitle(child)) ids.push(child.sessionId);
    }
  }
  return ids;
}

/**
 * The subtitle a running project-session row should show: the live hint,
 * unless child badges have taken the row's meta line over.
 */
export function runningSecondaryMeta(
  badges: ChildSessionBadgeProps[],
  liveHint: string | undefined
): string | undefined {
  if (badges.length > 0) return undefined;
  return liveHint ?? 'Generating note';
}

/**
 * What a finished project-session row says about its repo sessions, ahead of
 * their badges; `undefined` when there is nothing to say and the row keeps
 * its own subtitle.
 *
 * It says how many are still in flight. The agent ended its turn without
 * asking to be woken, so nothing will bring it back to them.
 *
 * A session that did ask is not a finished row: it reads as running
 * (`noteRowPhase`) and shows its badges with no line ahead of them
 * (`runningSecondaryMeta`).
 */
export function finishedSecondaryMeta(badges: ChildSessionBadgeProps[]): string | undefined {
  return badges.length > 0 ? stillRunningLabel(badges.length) : undefined;
}
