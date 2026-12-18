/**
 * A card's "New Branch on Top…": the check that the branch is pushed, the
 * offer to push it when it is not, and the hand-over to the add-branch form.
 *
 * A branch's base is a branch on origin, so a branch on top of this one
 * starts from what this one has pushed. A child is never added on a parent
 * with commits origin lacks: the parent is pushed first, and the form opens
 * once that push has landed. The app refuses the add itself too (the
 * `unpushed_parent` rule of `add_project_branch`), so this only decides what
 * the user is shown on the way there.
 */

import type { Branch, BranchGitState } from '../../types';
import type { PushState } from '../../stores/pushState.svelte';
import { unpushedParentBlocker, type UnpushedParentBlocker } from '../projects/addRepoBlocker';
import { pushTargetBranchName } from './branchCardHelpers';

/** Where the request stands. Anything but `idle` and `checking` is shown in
 *  PushParentFirstDialog (`NewBranchOnTop.showsDialog`). */
export type OnTopStep =
  | { step: 'idle' }
  /** Asking the app whether the branch has commits origin lacks, for the
   *  menu item. Nothing is shown. */
  | { step: 'checking' }
  /** Asking again from the dialog ("Check Again"), which stays open. */
  | { step: 'rechecking' }
  /** It has. The reason, and whether a push is on offer. */
  | { step: 'offer'; blocker: UnpushedParentBlocker }
  /** The push the user asked for is queued or running, or its result is
   *  being read. */
  | { step: 'pushing' }
  /** The push did not leave the branch on origin. */
  | { step: 'failed'; reason: string };

/** The slice of the push state store's entry the flow reads. */
export interface OnTopPushState {
  state: PushState;
  error: string | null;
}

export interface NewBranchOnTopDeps {
  branch: () => Pick<Branch, 'id' | 'branchName'>;
  /** The branch's git state as its card last loaded it. */
  gitState: () => Pick<BranchGitState, 'upstream'> | null | undefined;
  hasUnpushedCommits: (branchId: string) => Promise<boolean>;
  /** Start the card's push. Resolves once the request has been made, with
   *  the push queued, running or refused. */
  push: () => Promise<void>;
  pushState: () => OnTopPushState | null;
  /** Open the add-branch form on this branch's repository, with `base` (the
   *  branch's name on origin) as the new branch's base. */
  open: (base: string) => void;
  onError: (title: string, error: unknown) => void;
}

function pushInFlight(push: OnTopPushState | null): boolean {
  return push?.state === 'queued' || push?.state === 'pushing';
}

export class NewBranchOnTop {
  private _step = $state<OnTopStep>({ step: 'idle' });
  /** Bumped by every request and cancel, so an answer that comes back to a
   *  request that is over is dropped. */
  private generation = 0;
  private readingResult = false;

  constructor(private readonly deps: NewBranchOnTopDeps) {}

  get step(): OnTopStep {
    return this._step;
  }

  /**
   * Whether PushParentFirstDialog has something to show. The card mounts
   * the dialog only then. It is true through `pushing`, so the dialog is
   * there to watch the push, and through `rechecking`, so "Check Again"
   * does not close the dialog and open it again.
   */
  get showsDialog(): boolean {
    const step = this._step.step;
    return step !== 'idle' && step !== 'checking';
  }

  /** The menu item was chosen: open the form, or say why the branch has to
   *  be pushed first. */
  async request(): Promise<void> {
    if (this.showsDialog || this._step.step === 'checking') return;
    const generation = ++this.generation;
    this._step = { step: 'checking' };
    let unpushed: boolean;
    try {
      unpushed = await this.deps.hasUnpushedCommits(this.deps.branch().id);
    } catch (e) {
      if (generation !== this.generation) return;
      this._step = { step: 'idle' };
      this.deps.onError('Could not check whether the branch is pushed', e);
      return;
    }
    if (generation !== this.generation) return;
    this.checked(unpushed);
  }

  /**
   * "Check Again", after a push that did not leave the branch on origin.
   * The dialog stays open while the app is asked: it shows the check, and
   * then the offer, the failure or, with nothing left unpushed, the form.
   */
  async checkAgain(): Promise<void> {
    if (this._step.step !== 'failed') return;
    const generation = ++this.generation;
    this._step = { step: 'rechecking' };
    let unpushed: boolean;
    try {
      unpushed = await this.deps.hasUnpushedCommits(this.deps.branch().id);
    } catch (e) {
      if (generation !== this.generation) return;
      this._step = { step: 'failed', reason: this.checkFailedReason(e) };
      return;
    }
    if (generation !== this.generation) return;
    this.checked(unpushed);
  }

  /** The app answered: open the form, or offer the push. */
  private checked(unpushed: boolean): void {
    if (!unpushed) {
      this.continueToForm();
      return;
    }
    this._step = {
      step: 'offer',
      blocker: unpushedParentBlocker(this.deps.branch(), this.deps.gitState()),
    };
  }

  private checkFailedReason(e: unknown): string {
    return `Could not check whether '${this.deps.branch().branchName}' is pushed: ${
      e instanceof Error ? e.message : String(e)
    }`;
  }

  /** "Push and Continue": push the branch, then open the form when the push
   *  has landed. */
  async pushAndContinue(): Promise<void> {
    if (this._step.step !== 'offer' || !this._step.blocker.canPush) return;
    const generation = this.generation;
    this._step = { step: 'pushing' };
    try {
      await this.deps.push();
    } catch (e) {
      // The card's push reports its own failures; the state read below
      // carries them.
      console.error('Push before a new branch on top failed to start:', e);
    }
    if (generation !== this.generation) return;
    await this.pushProgressed();
  }

  /**
   * The push state may have changed. While the push is queued or running
   * this waits. Once it is neither, a failed push is reported, and anything
   * else is checked against the app: the form opens only when the branch
   * has nothing left that origin lacks.
   */
  async pushProgressed(): Promise<void> {
    if (this._step.step !== 'pushing' || this.readingResult) return;
    const push = this.deps.pushState();
    if (pushInFlight(push)) return;
    const name = `'${this.deps.branch().branchName}'`;
    if (push?.state === 'error') {
      const detail = push.error?.trim();
      this._step = {
        step: 'failed',
        reason: detail
          ? `The push of ${name} failed: ${detail}`
          : `The push of ${name} failed. Its session has the details.`,
      };
      return;
    }

    const generation = this.generation;
    this.readingResult = true;
    let unpushed: boolean;
    try {
      unpushed = await this.deps.hasUnpushedCommits(this.deps.branch().id);
    } catch (e) {
      if (generation === this.generation) {
        this._step = { step: 'failed', reason: this.checkFailedReason(e) };
      }
      return;
    } finally {
      this.readingResult = false;
    }
    if (generation !== this.generation) return;
    if (unpushed) {
      this._step = {
        step: 'failed',
        reason: `${name} still has commits that are not on origin. Push it from its card, then add the branch on top.`,
      };
      return;
    }
    this.continueToForm();
  }

  /** Close the dialog. A push that was started carries on. */
  cancel(): void {
    this.generation++;
    this._step = { step: 'idle' };
  }

  private continueToForm(): void {
    this._step = { step: 'idle' };
    this.deps.open(pushTargetBranchName(this.deps.branch(), this.deps.gitState()));
  }
}
