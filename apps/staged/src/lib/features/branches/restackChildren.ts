/**
 * "Restack children": what the dialog says before and after it asks the app
 * to queue a restack and a force push for every branch stacked on a branch
 * (see `prs/restack_children.rs` for what the app does).
 *
 * The action is only ever offered. It is the card menu's "Restack
 * Children…", and the same dialog opens after "Rebase and force push" on a
 * branch that has branches stacked on it, since that rewrites the commits
 * they carry. Nothing is queued until the dialog is confirmed.
 */

import type {
  RestackChildrenPlan,
  RestackChildrenResponse,
  RestackLeftOut,
  RestackStep,
} from '../../types';

function branches(count: number): string {
  return count === 1 ? '1 branch' : `${count} branches`;
}

/**
 * Where the commits a restack leaves behind can be found again. Which ones
 * they are is decided in the checkout when the restack runs, after the push
 * of the branch under it, so the dialog cannot name them. The restack's
 * output does, and the app keeps the branch as it was at a ref (see
 * `git/restack.rs`).
 */
export const LEFT_BEHIND_RECOVERY =
  "Which commits a branch leaves behind is decided when its restack runs, so they are not listed here. The restack's output lists them, and gives the command that puts the branch back as it was: its head from before is kept in its checkout at refs/staged/pre-restack/<branch>.";

export interface RestackChildrenCopy {
  /** What is about to be queued, over the list of branches. */
  intro: string;
  /** What the action does, one sentence per line. */
  consequences: string[];
  /** The confirm button, and what it reads while the rows are queued. */
  submit: string;
  submitting: string;
}

/**
 * The dialog's wording for a plan, or null for a plan with no steps, which
 * has nothing to confirm (see `restackNothingCopy`). `afterRewrite` is set
 * when the dialog was opened by "Rebase and force push" on the branch and
 * not from the menu: the intro then says why it is offered.
 */
export function restackChildrenCopy(
  plan: Pick<RestackChildrenPlan, 'branchName' | 'waitsForPush' | 'steps'>,
  afterRewrite = false
): RestackChildrenCopy | null {
  const count = plan.steps.length;
  if (count === 0) return null;
  const one = count === 1;
  const name = plan.branchName;
  const stacked = one
    ? `1 branch is stacked on '${name}'`
    : `${count} branches are stacked on '${name}'`;
  const them = one ? 'it' : 'them';
  const intro = afterRewrite
    ? `${stacked}. Rebasing '${name}' rewrites commits ${one ? 'it carries' : 'they carry'}, so ${
        one ? 'it needs' : 'they need'
      } a restack once '${name}' is pushed. Restack and force-push ${them} too?`
    : `${stacked}. Restack and force-push ${them}${one ? '' : ', from the bottom up'}?`;
  const consequences = [
    'Each branch is rebased onto the branch under it as origin has it, which leaves behind the commits it carries from that branch. It is then force-pushed.',
    LEFT_BEHIND_RECOVERY,
  ];
  if (plan.waitsForPush) {
    consequences.push(
      `Nothing starts until the push of '${plan.branchName}' that is on its way has finished.`
    );
  }
  if (count > 1) {
    consequences.push(
      'A branch waits for the push of the branch under it. If a restack or a push fails, the branches stacked on that branch are skipped and the others carry on.'
    );
  }
  consequences.push(
    `'${plan.branchName}' itself is not rebased or pushed. The work is queued on each branch's card, where it can be stopped.`
  );
  return {
    intro,
    consequences,
    submit: `Restack and Force Push ${branches(count)}`,
    submitting: 'Queueing…',
  };
}

export interface RestackNothingCopy {
  /** Over the list of the branches that are left out, with their reasons. */
  lead: string;
  /** Under it. */
  note: string;
}

/**
 * The dialog's wording for a plan with no steps: every branch stacked on
 * the branch is left out, so there is nothing to queue and nothing to
 * confirm. The app answers such a plan and refuses only the request to
 * queue it.
 */
export function restackNothingCopy(
  plan: Pick<RestackChildrenPlan, 'branchName' | 'leftOut'>
): RestackNothingCopy {
  const count = plan.leftOut.length;
  const name = plan.branchName;
  let lead = `No branch stacked on '${name}' can be restacked.`;
  if (count === 1) lead = `The branch stacked on '${name}' cannot be restacked:`;
  else if (count > 1) lead = `None of the ${count} branches stacked on '${name}' can be restacked:`;
  return { lead, note: 'Nothing was queued.' };
}

/** A step's line in the list: the branch and what it is rebased onto. */
export function restackStepLabel(step: Pick<RestackStep, 'branchName' | 'onto'>): string {
  return `${step.branchName} onto ${step.onto}`;
}

/** What the dialog says once the rows are queued. */
export function restackQueuedSummary(response: Pick<RestackChildrenResponse, 'queued'>): string {
  const count = response.queued.length;
  return `Queued a restack and a force push for ${branches(count)}. ${
    count === 1 ? 'Its card shows' : 'Their cards show'
  } the work as queued until the branch under ${count === 1 ? 'it' : 'each'} has been pushed.`;
}

/** The heading over the branches the plan or the answer leaves out. */
export function restackLeftOutHeading(leftOut: readonly RestackLeftOut[]): string {
  return leftOut.length === 1
    ? '1 branch is left out:'
    : `${leftOut.length} branches are left out:`;
}
