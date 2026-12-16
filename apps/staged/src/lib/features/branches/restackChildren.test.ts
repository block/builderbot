import { describe, expect, it } from 'vitest';
import {
  LEFT_BEHIND_RECOVERY,
  restackChildrenCopy as copyOrNull,
  restackLeftOutHeading,
  restackNothingCopy,
  restackQueuedSummary,
  restackStepLabel,
} from './restackChildren';
import type { RestackLeftOut, RestackStep } from '../../types';

function step(branchName: string, onto: string, depth = 1): RestackStep {
  return {
    branchId: `id-${branchName}`,
    branchName,
    parentBranchId: `id-${onto}`,
    onto,
    depth,
  };
}

const chain = [step('feat-b', 'feat-a'), step('feat-c', 'feat-b', 2)];

/** The wording of a plan that has steps. */
function restackChildrenCopy(...args: Parameters<typeof copyOrNull>) {
  const copy = copyOrNull(...args);
  if (!copy) throw new Error('no confirmation for this plan');
  return copy;
}

describe('restackChildrenCopy', () => {
  it('asks before anything is queued, and says the branches are force-pushed', () => {
    const copy = restackChildrenCopy({ branchName: 'feat-a', waitsForPush: false, steps: chain });

    expect(copy.intro).toBe(
      "2 branches are stacked on 'feat-a'. Restack and force-push them, from the bottom up?"
    );
    expect(copy.submit).toBe('Restack and Force Push 2 branches');
    expect(copy.submitting).toBe('Queueing…');
    expect(copy.consequences).toEqual([
      'Each branch is rebased onto the branch under it as origin has it, which leaves behind the commits it carries from that branch. It is then force-pushed.',
      "Which commits a branch leaves behind is decided when its restack runs, so they are not listed here. The restack's output lists them, and gives the command that puts the branch back as it was: its head from before is kept in its checkout at refs/staged/pre-restack/<branch>.",
      'A branch waits for the push of the branch under it. If a restack or a push fails, the branches stacked on that branch are skipped and the others carry on.',
      "'feat-a' itself is not rebased or pushed. The work is queued on each branch's card, where it can be stopped.",
    ]);
  });

  it('says one branch in the singular, with no order and no waiting to explain', () => {
    const copy = restackChildrenCopy({
      branchName: 'feat-a',
      waitsForPush: false,
      steps: [chain[0]],
    });

    expect(copy.intro).toBe("1 branch is stacked on 'feat-a'. Restack and force-push it?");
    expect(copy.submit).toBe('Restack and Force Push 1 branch');
    expect(copy.consequences).toHaveLength(3);
    // The force push is what takes the commits a restack leaves behind off
    // origin, so every confirmation says where they can be found again.
    expect(copy.consequences[1]).toBe(LEFT_BEHIND_RECOVERY);
    expect(copy.consequences.join(' ')).not.toContain('waits for the push of the branch under it');
  });

  it("says the restacks wait when the branch's own push is on its way", () => {
    const copy = restackChildrenCopy({ branchName: 'feat-a', waitsForPush: true, steps: chain });

    expect(copy.consequences[2]).toBe(
      "Nothing starts until the push of 'feat-a' that is on its way has finished."
    );
    expect(copy.consequences).toHaveLength(5);
  });

  it('says why it is offered after "Rebase and force push", and still asks', () => {
    const several = restackChildrenCopy(
      { branchName: 'feat-a', waitsForPush: true, steps: chain },
      true
    );
    expect(several.intro).toBe(
      "2 branches are stacked on 'feat-a'. Rebasing 'feat-a' rewrites commits they carry, so they need a restack once 'feat-a' is pushed. Restack and force-push them too?"
    );

    const one = restackChildrenCopy(
      { branchName: 'feat-a', waitsForPush: true, steps: [chain[0]] },
      true
    );
    expect(one.intro).toBe(
      "1 branch is stacked on 'feat-a'. Rebasing 'feat-a' rewrites commits it carries, so it needs a restack once 'feat-a' is pushed. Restack and force-push it too?"
    );
  });
});

describe('a plan with no steps', () => {
  const left = (branchName: string, reason: string): RestackLeftOut => ({
    branchId: `id-${branchName}`,
    branchName,
    reason,
  });

  it('has no confirmation to word', () => {
    // It read "0 branches are stacked on 'feat-a'. Restack and force-push
    // them, from the bottom up?" over "Restack and Force Push 0 branches".
    expect(copyOrNull({ branchName: 'feat-a', waitsForPush: false, steps: [] })).toBeNull();
    expect(copyOrNull({ branchName: 'feat-a', waitsForPush: true, steps: [] }, true)).toBeNull();
  });

  it('says the branches stacked on the branch cannot be restacked', () => {
    expect(
      restackNothingCopy({
        branchName: 'feat-a',
        leftOut: [left('feat-b', 'Its pull request is merged.')],
      })
    ).toEqual({
      lead: "The branch stacked on 'feat-a' cannot be restacked:",
      note: 'Nothing was queued.',
    });
    expect(
      restackNothingCopy({
        branchName: 'feat-a',
        leftOut: [
          left('feat-b', 'It has no worktree to restack in.'),
          left('feat-c', "It is stacked on 'feat-b', which is left out."),
        ],
      }).lead
    ).toBe("None of the 2 branches stacked on 'feat-a' can be restacked:");
    expect(restackNothingCopy({ branchName: 'feat-a', leftOut: [] }).lead).toBe(
      "No branch stacked on 'feat-a' can be restacked."
    );
  });
});

describe('restackStepLabel', () => {
  it('names the branch and what it is rebased onto', () => {
    expect(restackStepLabel(chain[1])).toBe('feat-c onto feat-b');
  });
});

describe('restackQueuedSummary', () => {
  const queued = (count: number) => ({
    queued: Array.from({ length: count }, (_, i) => ({
      branchId: `b${i}`,
      branchName: `feat-${i}`,
      rebaseSessionId: `r${i}`,
      pushSessionId: `p${i}`,
    })),
  });

  it('says where the queued work shows', () => {
    expect(restackQueuedSummary(queued(1))).toBe(
      'Queued a restack and a force push for 1 branch. Its card shows the work as queued until the branch under it has been pushed.'
    );
    expect(restackQueuedSummary(queued(3))).toBe(
      'Queued a restack and a force push for 3 branches. Their cards show the work as queued until the branch under each has been pushed.'
    );
  });
});

describe('restackLeftOutHeading', () => {
  const left = (count: number): RestackLeftOut[] =>
    Array.from({ length: count }, (_, i) => ({
      branchId: `b${i}`,
      branchName: `feat-${i}`,
      reason: 'It has no worktree to restack in.',
    }));

  it('counts the branches left out', () => {
    expect(restackLeftOutHeading(left(1))).toBe('1 branch is left out:');
    expect(restackLeftOutHeading(left(2))).toBe('2 branches are left out:');
  });
});
