import { describe, expect, it } from 'vitest';
import {
  hasQueuedBranchSession,
  parallelSlotFree,
  shouldQueueBranchSession,
  waitingOnBranchMeta,
  type BranchSessionQueueTimeline,
} from './branchSessionQueue';
import type { BranchSessionType } from '../../types';

function timeline(
  sessions: Partial<Record<BranchSessionType, string | null>> = {}
): BranchSessionQueueTimeline {
  return {
    commits: sessions.commit === undefined ? [] : [{ sessionStatus: sessions.commit }],
    notes: sessions.note === undefined ? [] : [{ sessionStatus: sessions.note }],
    reviews: sessions.review === undefined ? [] : [{ sessionStatus: sessions.review }],
  };
}

describe('shouldQueueBranchSession', () => {
  it('allows a note to start while a review is running', () => {
    expect(
      shouldQueueBranchSession({
        mode: 'note',
        timeline: timeline({ review: 'running' }),
      })
    ).toBe(false);
  });

  it('allows a review to start while a note is running', () => {
    expect(
      shouldQueueBranchSession({
        mode: 'review',
        timeline: timeline({ note: 'running' }),
      })
    ).toBe(false);
  });

  it('queues a commit while a note or review is running', () => {
    expect(
      shouldQueueBranchSession({
        mode: 'commit',
        timeline: timeline({ note: 'running' }),
      })
    ).toBe(true);
    expect(
      shouldQueueBranchSession({
        mode: 'commit',
        timeline: timeline({ review: 'running' }),
      })
    ).toBe(true);
  });

  it('treats a disconnected session as busy, exactly like a running one', () => {
    for (const disconnectedMode of ['commit', 'note', 'review'] satisfies BranchSessionType[]) {
      expect(
        shouldQueueBranchSession({
          mode: 'review',
          timeline: timeline({ [disconnectedMode]: 'disconnected' }),
        })
      ).toBe(disconnectedMode !== 'note');
      expect(
        shouldQueueBranchSession({
          mode: 'commit',
          timeline: timeline({ [disconnectedMode]: 'disconnected' }),
        })
      ).toBe(true);
    }
    expect(
      shouldQueueBranchSession({
        mode: 'note',
        timeline: timeline({ commit: 'disconnected' }),
      })
    ).toBe(true);
    expect(
      shouldQueueBranchSession({
        mode: 'note',
        timeline: timeline({ note: 'disconnected' }),
      })
    ).toBe(false);
  });

  it('queues new work behind any queued user session', () => {
    for (const queuedMode of ['commit', 'note', 'review'] satisfies BranchSessionType[]) {
      for (const mode of ['commit', 'note', 'review'] satisfies BranchSessionType[]) {
        expect(
          shouldQueueBranchSession({
            mode,
            timeline: timeline({ [queuedMode]: 'queued' }),
          })
        ).toBe(true);
      }
    }
  });

  it('allows same-type notes but queues same-type reviews', () => {
    expect(
      shouldQueueBranchSession({
        mode: 'note',
        timeline: timeline({ note: 'running' }),
      })
    ).toBe(false);
    expect(
      shouldQueueBranchSession({
        mode: 'review',
        timeline: timeline({ review: 'running' }),
      })
    ).toBe(true);
  });

  it('queues while the timeline or an optimistic session start is pending', () => {
    expect(shouldQueueBranchSession({ mode: 'note', timeline: null })).toBe(true);
    expect(
      shouldQueueBranchSession({
        mode: 'review',
        timeline: timeline(),
        hasPendingSessionStart: true,
      })
    ).toBe(true);
    expect(
      shouldQueueBranchSession({
        mode: 'review',
        timeline: timeline(),
        hasPendingQueuedSession: true,
      })
    ).toBe(true);
  });
});

// An independent commit session implements in a side worktree of its own, so
// the rules above (which are about the branch's one worktree) do not see it
// while it is implementing. These mirror `schedule.rs`: the kind is outside
// the serial rule in both directions and is held to a cap instead.
describe('independent commit sessions', () => {
  const CAP = 3;

  type Commit = BranchSessionQueueTimeline['commits'][number];
  const implementing = (sessionStatus: string): Commit => ({
    sessionStatus,
    independentPhase: 'implementing',
  });

  function branch(
    commits: Commit[],
    other: Partial<Pick<BranchSessionQueueTimeline, 'notes' | 'reviews'>> = {}
  ): BranchSessionQueueTimeline {
    return { commits, notes: [], reviews: [], independentImplementCap: CAP, ...other };
  }

  const startsNow = (timeline: BranchSessionQueueTimeline | null, extra = {}) =>
    !shouldQueueBranchSession({ mode: 'commit', commitMode: 'independent', timeline, ...extra });

  it('starts beside whatever is at work in the branch worktree', () => {
    expect(startsNow(branch([{ sessionStatus: 'running' }]))).toBe(true);
    expect(startsNow(branch([{ sessionStatus: 'disconnected' }]))).toBe(true);
    expect(startsNow(branch([], { notes: [{ sessionStatus: 'running' }] }))).toBe(true);
    expect(startsNow(branch([], { reviews: [{ sessionStatus: 'running' }] }))).toBe(true);
    expect(startsNow(branch([{ sessionStatus: 'running', independentPhase: 'integrating' }]))).toBe(
      true
    );
  });

  it('does not line up behind rows queued for the branch worktree', () => {
    expect(startsNow(branch([{ sessionStatus: 'queued' }]))).toBe(true);
    expect(startsNow(branch([], { notes: [{ sessionStatus: 'queued' }] }))).toBe(true);
    expect(
      startsNow(branch([{ sessionStatus: 'queued', independentPhase: 'awaiting_integration' }]))
    ).toBe(true);
    // Nor behind a serial start this client has sent or queued.
    expect(startsNow(branch([]), { hasPendingSessionStart: true })).toBe(true);
    expect(startsNow(branch([]), { hasPendingQueuedSession: true })).toBe(true);
  });

  it('queues once the parallel slots are taken', () => {
    const running = (count: number) => Array.from({ length: count }, () => implementing('running'));
    expect(startsNow(branch(running(CAP - 1)))).toBe(true);
    expect(startsNow(branch(running(CAP)))).toBe(false);
    // A disconnected session still holds its slot; a stopped one gave it up.
    expect(startsNow(branch([...running(CAP - 1), implementing('disconnected')]))).toBe(false);
    expect(startsNow(branch([...running(CAP - 1), implementing('cancelled')]))).toBe(true);
    // A session that is landing is in the branch worktree, not in a slot.
    expect(
      startsNow(
        branch([...running(CAP - 1), { sessionStatus: 'running', independentPhase: 'integrating' }])
      )
    ).toBe(true);
  });

  it('counts starts of its own that the timeline does not show yet', () => {
    const timeline = branch([implementing('running')]);
    expect(startsNow(timeline, { pendingImplementations: CAP - 2 })).toBe(true);
    expect(startsNow(timeline, { pendingImplementations: CAP - 1 })).toBe(false);
  });

  it('queues behind an implementation that is itself still queued', () => {
    expect(startsNow(branch([implementing('queued')]))).toBe(false);
    expect(startsNow(branch([]), { hasPendingQueuedImplementation: true })).toBe(false);
  });

  it('has a slot for a session the user resumes while an implementation is queued', () => {
    // A new start lines up behind the queued row. A Resume does not: the
    // slot is all the backend asks of a stopped implementation or a landed
    // session the user picks back up (Rust `claim_direct_resume`,
    // `direct_restart_waits`), so the slot is what the row's offer reads.
    const queuedAhead = branch([implementing('queued'), implementing('running')]);
    expect(startsNow(queuedAhead)).toBe(false);
    expect(parallelSlotFree(queuedAhead)).toBe(true);

    const full = branch([
      implementing('queued'),
      ...Array.from({ length: CAP }, () => implementing('running')),
    ]);
    expect(parallelSlotFree(full)).toBe(false);
  });

  it('waits for a branch with no timeline yet, like every other start', () => {
    expect(startsNow(null)).toBe(false);
  });

  it('reads a timeline that carries no cap as having a free slot', () => {
    const uncapped: BranchSessionQueueTimeline = {
      commits: Array.from({ length: 10 }, () => implementing('running')),
      notes: [],
      reviews: [],
    };
    expect(startsNow(uncapped)).toBe(true);
  });

  it('is only a mode of commit sessions', () => {
    // A note or review never has the mode: the serial rule decides.
    const busy = branch([{ sessionStatus: 'running' }]);
    for (const mode of ['note', 'review'] satisfies BranchSessionType[]) {
      expect(shouldQueueBranchSession({ mode, commitMode: 'independent', timeline: busy })).toBe(
        true
      );
    }
  });

  it('holds nothing back while it implements', () => {
    // Serial work starts as if the implementing sessions were not there…
    const beside = branch([implementing('running'), implementing('queued')]);
    for (const mode of ['commit', 'note', 'review'] satisfies BranchSessionType[]) {
      expect(shouldQueueBranchSession({ mode, timeline: beside })).toBe(false);
    }
    // …and counts them again once they are waiting to land or landing.
    for (const commit of [
      { sessionStatus: 'queued', independentPhase: 'awaiting_integration' },
      { sessionStatus: 'running', independentPhase: 'integrating' },
    ] satisfies Commit[]) {
      for (const mode of ['commit', 'note', 'review'] satisfies BranchSessionType[]) {
        expect(shouldQueueBranchSession({ mode, timeline: branch([commit]) })).toBe(true);
      }
    }
  });

  it('leaves the serial rule as it was for a commit session with the mode off', () => {
    const busy = branch([{ sessionStatus: 'running' }]);
    expect(shouldQueueBranchSession({ mode: 'commit', timeline: busy })).toBe(true);
    expect(shouldQueueBranchSession({ mode: 'commit', commitMode: 'serial', timeline: busy })).toBe(
      true
    );
  });
});

// "Restack children" queues a restack on every branch stacked on a branch.
// Each waits for the push of the branch under it, which is another branch's
// session, so nothing on the child's own card would say why it is queued.
describe('a restack queued behind the push of the branch under it', () => {
  // The timelines of `feat-b` (on `feat-a`), `feat-c` (on `feat-b`) and
  // `feat-x` (on `feat-a`) after one "Restack children" on `feat-a`: each
  // has the restack's pending commit row, queued, naming what it waits on.
  const children = [
    { branch: 'feat-b', waitsOnBranch: 'feat-a' },
    { branch: 'feat-c', waitsOnBranch: 'feat-b' },
    { branch: 'feat-x', waitsOnBranch: 'feat-a' },
  ].map(({ branch, waitsOnBranch }) => ({
    branch,
    waitsOnBranch,
    row: { sessionStatus: 'queued', pipelineKind: 'rebase', waitsOnBranch },
  }));

  it('is shown as queued on each child, with the branch it waits for', () => {
    expect(children.map(({ row }) => waitingOnBranchMeta(row))).toEqual([
      "Queued until 'feat-a' is pushed",
      "Queued until 'feat-b' is pushed",
      "Queued until 'feat-a' is pushed",
    ]);
  });

  it('holds the queue of each child, so new work there lines up behind it', () => {
    for (const { branch, row } of children) {
      const childTimeline: BranchSessionQueueTimeline = { commits: [row], notes: [], reviews: [] };
      expect(hasQueuedBranchSession(childTimeline), branch).toBe(true);
      for (const mode of ['commit', 'note', 'review'] satisfies BranchSessionType[]) {
        expect(shouldQueueBranchSession({ mode, timeline: childTimeline }), branch).toBe(true);
      }
    }
  });

  it('says nothing of another branch for a row that waits on none', () => {
    // A queued rebase the user asked for, and the queued push behind a
    // restack, which waits on a row of its own branch.
    expect(waitingOnBranchMeta({ sessionStatus: 'queued' })).toBeNull();
    expect(waitingOnBranchMeta({ sessionStatus: 'queued', waitsOnBranch: null })).toBeNull();
  });

  it('says nothing once the row has started or ended', () => {
    for (const sessionStatus of ['running', 'completed', 'cancelled', 'error', null]) {
      expect(waitingOnBranchMeta({ sessionStatus, waitsOnBranch: 'feat-a' })).toBeNull();
    }
  });
});
