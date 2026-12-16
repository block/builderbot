import { flushSync, mount, tick, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// "New Branch on Top…" on a branch card, from the menu item to the add-branch
// form, with the real dialog chrome and the real flow. A branch's base is a
// branch on origin, so a branch that has commits origin lacks is pushed
// first: the dialog offers the push, waits for it in the push state the card
// reads, and opens the form only when the app says nothing is left unpushed.
// The form is never opened on an unpushed parent.

import type { BranchGitState } from '../../types';
import type { PushState } from '../../stores/pushState.svelte';
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';
import { NewBranchOnTop } from './newBranchOnTop.svelte';
import PushParentFirstDialog from './PushParentFirstDialog.svelte';

type Upstream = BranchGitState['upstream'];

function upstream(extra: Partial<NonNullable<Upstream>>): Pick<BranchGitState, 'upstream'> {
  return {
    upstream: {
      ref: 'origin/feat-a',
      exists: true,
      sha: 'abc',
      relation: 'localAhead',
      ahead: 2,
      behind: 0,
      ...extra,
    } as NonNullable<Upstream>,
  };
}

let component: ReturnType<typeof mount> | null = null;
let target: HTMLElement;

/** bits-ui focuses the dialog on a 0 ms timer after it opens; let it, then render. */
async function settle() {
  await new Promise((resolve) => setTimeout(resolve, 30));
  await tick();
  flushSync();
}

interface Harness {
  flow: NewBranchOnTop;
  /** What the app answers to "has this branch commits origin lacks?". */
  hasUnpushedCommits: ReturnType<typeof vi.fn<(branchId: string) => Promise<boolean>>>;
  push: ReturnType<typeof vi.fn<() => Promise<void>>>;
  open: ReturnType<typeof vi.fn<(base: string) => void>>;
  onError: ReturnType<typeof vi.fn<(title: string, error: unknown) => void>>;
  /** Move the card's push, as the session listener does. */
  setPush(state: PushState, error?: string | null): Promise<void>;
}

function mountFlow(
  options: {
    branchName?: string;
    gitState?: Pick<BranchGitState, 'upstream'> | null;
    /** The push state the card's push leaves when it is started. */
    pushStarts?: PushState;
  } = {}
): Harness {
  const branch = { id: 'b1', branchName: options.branchName ?? 'feat-a' };
  const props = reactiveProps({
    branchName: branch.branchName,
    pushState: null as { state: PushState; error: string | null } | null,
  });
  const hasUnpushedCommits = vi.fn<(branchId: string) => Promise<boolean>>();
  const push = vi.fn<() => Promise<void>>(async () => {
    props.pushState = { state: options.pushStarts ?? 'pushing', error: null };
  });
  const open = vi.fn<(base: string) => void>();
  const onError = vi.fn<(title: string, error: unknown) => void>();
  const flow = new NewBranchOnTop({
    branch: () => branch,
    gitState: () => (options.gitState === undefined ? upstream({}) : options.gitState),
    hasUnpushedCommits,
    push,
    pushState: () => props.pushState,
    open,
    onError,
  });
  component = mount(PushParentFirstDialog, {
    target,
    props: {
      flow,
      get branchName() {
        return props.branchName;
      },
      get pushState() {
        return props.pushState;
      },
    },
  });
  flushSync();
  return {
    flow,
    hasUnpushedCommits,
    push,
    open,
    onError,
    async setPush(state, error = null) {
      props.pushState = { state, error };
      flushSync();
      await settle();
    },
  };
}

async function request(harness: Harness) {
  await harness.flow.request();
  flushSync();
  await settle();
}

function dialog(): HTMLElement | null {
  return document.querySelector<HTMLElement>('[role="dialog"]');
}

function shownStep(): string | null {
  return (
    dialog()
      ?.querySelector<HTMLElement>('[data-push-first-step]')
      ?.getAttribute('data-push-first-step') ?? null
  );
}

function dialogText(): string {
  return (dialog()?.textContent ?? '').replace(/\s+/g, ' ').trim();
}

function button(name: string): HTMLButtonElement | undefined {
  return [...(dialog()?.querySelectorAll('button') ?? [])].find(
    (b) => b.textContent?.trim() === name
  );
}

async function press(name: string) {
  const found = button(name);
  if (!found) throw new Error(`no "${name}" button`);
  found.click();
  flushSync();
  await settle();
}

beforeEach(() => {
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      disconnect() {}
      unobserve() {}
    }
  );
  vi.spyOn(console, 'error').mockImplementation(() => {});
  target = document.createElement('div');
  document.body.appendChild(target);
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  target.remove();
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('New Branch on Top for a branch that is pushed', () => {
  it('opens the form on the branch with no dialog', async () => {
    const harness = mountFlow({ gitState: upstream({ relation: 'inSync', ahead: 0 }) });
    harness.hasUnpushedCommits.mockResolvedValue(false);

    await request(harness);

    expect(harness.hasUnpushedCommits).toHaveBeenCalledExactlyOnceWith('b1');
    expect(harness.open).toHaveBeenCalledExactlyOnceWith('feat-a');
    expect(dialog()).toBeNull();
    expect(harness.push).not.toHaveBeenCalled();
  });

  it("gives the form the branch's name on origin, not a de-duplicated local name", async () => {
    const harness = mountFlow({
      branchName: 'feat-a-2',
      gitState: upstream({ relation: 'inSync', ahead: 0 }),
    });
    harness.hasUnpushedCommits.mockResolvedValue(false);

    await request(harness);

    expect(harness.open).toHaveBeenCalledExactlyOnceWith('feat-a');
  });

  it('asks the app each time, not the git state the card last loaded', async () => {
    // The card's state says two commits are unpushed; the app says none.
    const harness = mountFlow({ gitState: upstream({ ahead: 2 }) });
    harness.hasUnpushedCommits.mockResolvedValue(false);

    await request(harness);

    expect(harness.open).toHaveBeenCalledTimes(1);
    expect(dialog()).toBeNull();
  });

  it('reports a check that failed and opens nothing', async () => {
    const harness = mountFlow();
    const failure = new Error('git timed out');
    harness.hasUnpushedCommits.mockRejectedValue(failure);

    await request(harness);

    expect(harness.onError).toHaveBeenCalledExactlyOnceWith(
      'Could not check whether the branch is pushed',
      failure
    );
    expect(harness.open).not.toHaveBeenCalled();
    expect(dialog()).toBeNull();
  });
});

describe('New Branch on Top for a branch with commits origin lacks', () => {
  it('says why and offers the push, without opening the form', async () => {
    const harness = mountFlow();
    harness.hasUnpushedCommits.mockResolvedValue(true);

    await request(harness);

    expect(shownStep()).toBe('offer');
    expect(dialogText()).toContain('Push Before Adding on Top');
    expect(dialogText()).toContain(
      "'feat-a' has 2 commits that are not on origin. A branch on top of it starts from origin/feat-a, without them, so push it first."
    );
    expect(dialogText()).toContain('The new branch form opens once the push has landed.');
    expect(button('Push and Continue')).toBeDefined();
    expect(harness.open).not.toHaveBeenCalled();
    expect(harness.push).not.toHaveBeenCalled();
  });

  it('adds nothing and pushes nothing on Cancel', async () => {
    const harness = mountFlow();
    harness.hasUnpushedCommits.mockResolvedValue(true);
    await request(harness);

    await press('Cancel');

    await vi.waitFor(() => expect(dialog()).toBeNull());
    expect(harness.push).not.toHaveBeenCalled();
    expect(harness.open).not.toHaveBeenCalled();
  });

  it('pushes, waits for the push, and then opens the form', async () => {
    const harness = mountFlow();
    harness.hasUnpushedCommits.mockResolvedValue(true);
    await request(harness);

    await press('Push and Continue');

    expect(harness.push).toHaveBeenCalledTimes(1);
    expect(shownStep()).toBe('pushing');
    expect(dialogText()).toContain("Pushing 'feat-a'…");
    // Asked once, for the offer; not again while the push runs.
    expect(harness.hasUnpushedCommits).toHaveBeenCalledTimes(1);
    expect(harness.open).not.toHaveBeenCalled();

    harness.hasUnpushedCommits.mockResolvedValue(false);
    await harness.setPush('done');

    await vi.waitFor(() => expect(harness.open).toHaveBeenCalledExactlyOnceWith('feat-a'));
    expect(harness.hasUnpushedCommits).toHaveBeenCalledTimes(2);
    await vi.waitFor(() => expect(dialog()).toBeNull());
  });

  it("waits through a push that is queued behind the branch's current work", async () => {
    const harness = mountFlow({ pushStarts: 'queued' });
    harness.hasUnpushedCommits.mockResolvedValue(true);
    await request(harness);
    await press('Push and Continue');

    expect(dialogText()).toContain(
      "The push of 'feat-a' is waiting for the branch's current work to finish."
    );

    await harness.setPush('pushing');
    expect(dialogText()).toContain("Pushing 'feat-a'…");
    expect(harness.open).not.toHaveBeenCalled();
    expect(harness.hasUnpushedCommits).toHaveBeenCalledTimes(1);

    harness.hasUnpushedCommits.mockResolvedValue(false);
    await harness.setPush('done');

    await vi.waitFor(() => expect(harness.open).toHaveBeenCalledTimes(1));
  });

  it('reports a push that failed and opens nothing', async () => {
    const harness = mountFlow();
    harness.hasUnpushedCommits.mockResolvedValue(true);
    await request(harness);
    await press('Push and Continue');

    await harness.setPush('error', 'remote rejected (protected branch)');

    expect(shownStep()).toBe('failed');
    expect(dialog()!.querySelector('[role="alert"]')!.textContent).toBe(
      "The push of 'feat-a' failed: remote rejected (protected branch)"
    );
    expect(dialogText()).toContain('No branch was added.');
    expect(harness.open).not.toHaveBeenCalled();
    // The failed push is not read as "pushed": the app is not asked again.
    expect(harness.hasUnpushedCommits).toHaveBeenCalledTimes(1);
  });

  it('opens nothing when the push ends and the branch still has unpushed commits', async () => {
    const harness = mountFlow();
    harness.hasUnpushedCommits.mockResolvedValue(true);
    await request(harness);
    await press('Push and Continue');

    await harness.setPush('done');

    await vi.waitFor(() => expect(shownStep()).toBe('failed'));
    expect(dialog()!.querySelector('[role="alert"]')!.textContent).toBe(
      "'feat-a' still has commits that are not on origin. Push it from its card, then add the branch on top."
    );
    expect(harness.open).not.toHaveBeenCalled();
  });

  it('checks again from the failure, and opens the form once the branch is pushed', async () => {
    const harness = mountFlow();
    harness.hasUnpushedCommits.mockResolvedValue(true);
    await request(harness);
    await press('Push and Continue');
    await harness.setPush('error', 'no network');
    expect(shownStep()).toBe('failed');

    // Pushed from the card in the meantime.
    harness.hasUnpushedCommits.mockResolvedValue(false);
    await press('Check Again');

    await vi.waitFor(() => expect(harness.open).toHaveBeenCalledExactlyOnceWith('feat-a'));
    await vi.waitFor(() => expect(dialog()).toBeNull());
  });

  // "Check Again" went through the menu's check, which shows nothing: the
  // dialog closed for it and a second one opened on the offer, or the form
  // took its place.
  describe('Check Again', () => {
    /** A dialog on a failed push, with the app's next answer held back. */
    async function failedWithCheckHeld() {
      const harness = mountFlow();
      harness.hasUnpushedCommits.mockResolvedValue(true);
      await request(harness);
      await press('Push and Continue');
      await harness.setPush('error', 'no network');
      expect(shownStep()).toBe('failed');

      let answer!: (unpushed: boolean) => void;
      let fail!: (error: Error) => void;
      harness.hasUnpushedCommits.mockReturnValue(
        new Promise<boolean>((resolve, reject) => {
          answer = resolve;
          fail = reject;
        })
      );
      const shown = dialog();
      await press('Check Again');
      return { harness, shown, answer, fail };
    }

    it('keeps the dialog open with a spinner while the app is asked', async () => {
      const { harness, shown } = await failedWithCheckHeld();

      expect(harness.flow.step.step).toBe('rechecking');
      expect(dialog()).toBe(shown);
      expect(shownStep()).toBe('rechecking');
      expect(dialog()!.querySelector('[role="status"]')!.textContent?.trim()).toBe(
        "Checking whether 'feat-a' is pushed…"
      );
      expect(
        dialog()!.querySelector('[role="status"] svg, [role="status"] .spinner')
      ).not.toBeNull();
      expect(button('Check Again')).toBeUndefined();
      expect(harness.hasUnpushedCommits).toHaveBeenCalledTimes(2);
      expect(harness.open).not.toHaveBeenCalled();
    });

    it('goes to the offer in the same dialog when commits are still unpushed', async () => {
      const { harness, shown, answer } = await failedWithCheckHeld();

      answer(true);
      await settle();

      expect(dialog()).toBe(shown);
      expect(shownStep()).toBe('offer');
      expect(button('Push and Continue')).toBeDefined();
      expect(harness.open).not.toHaveBeenCalled();
    });

    it('hands over to the form once nothing is left unpushed', async () => {
      const { harness, answer } = await failedWithCheckHeld();

      answer(false);
      await settle();

      expect(harness.open).toHaveBeenCalledExactlyOnceWith('feat-a');
      await vi.waitFor(() => expect(dialog()).toBeNull());
    });

    it('shows a check that failed in the dialog, and can be tried again', async () => {
      const { harness, shown, fail } = await failedWithCheckHeld();

      fail(new Error('git timed out'));
      await settle();

      expect(dialog()).toBe(shown);
      expect(shownStep()).toBe('failed');
      expect(dialog()!.querySelector('[role="alert"]')!.textContent).toBe(
        "Could not check whether 'feat-a' is pushed: git timed out"
      );
      // In the dialog, not in a toast over it.
      expect(harness.onError).not.toHaveBeenCalled();
      expect(button('Check Again')).toBeDefined();
    });

    it('opens nothing when the dialog is closed while the app is asked', async () => {
      const { harness, answer } = await failedWithCheckHeld();

      await press('Close');
      answer(false);
      await settle();

      expect(dialog()).toBeNull();
      expect(harness.open).not.toHaveBeenCalled();
    });
  });

  it('opens nothing when the dialog is closed while the push runs', async () => {
    const harness = mountFlow();
    harness.hasUnpushedCommits.mockResolvedValue(true);
    await request(harness);
    await press('Push and Continue');

    await press('Close');
    harness.hasUnpushedCommits.mockResolvedValue(false);
    await harness.setPush('done');

    expect(dialog()).toBeNull();
    expect(harness.open).not.toHaveBeenCalled();
    expect(harness.hasUnpushedCommits).toHaveBeenCalledTimes(1);
  });

  it('reads a push that did not start as the branch it left', async () => {
    // The card's push returned without queueing anything.
    const harness = mountFlow({ pushStarts: 'idle' });
    harness.hasUnpushedCommits.mockResolvedValue(true);
    await request(harness);

    await press('Push and Continue');

    await vi.waitFor(() => expect(shownStep()).toBe('failed'));
    expect(harness.open).not.toHaveBeenCalled();
  });
});

describe('New Branch on Top for a branch a push cannot fix', () => {
  it('says a branch that was never pushed is not on origin yet', async () => {
    const harness = mountFlow({
      gitState: upstream({ exists: false, sha: null, relation: 'missing', ahead: 0 }),
    });
    harness.hasUnpushedCommits.mockResolvedValue(true);

    await request(harness);

    expect(dialogText()).toContain(
      "'feat-a' is not on origin yet. A branch on top of it starts from origin/feat-a, so push it first."
    );
    expect(button('Push and Continue')).toBeDefined();
  });

  it('offers no push for a branch that has diverged from origin', async () => {
    const harness = mountFlow({
      gitState: upstream({ relation: 'diverged', ahead: 1, behind: 3 }),
    });
    harness.hasUnpushedCommits.mockResolvedValue(true);

    await request(harness);

    expect(shownStep()).toBe('offer');
    expect(dialogText()).toContain("'feat-a' has diverged from origin/feat-a");
    expect(dialogText()).toContain('Force-push or reset it from its card');
    expect(button('Push and Continue')).toBeUndefined();
    expect(button('Cancel')).toBeDefined();
    expect(dialogText()).not.toContain('The new branch form opens once the push has landed.');
    expect(harness.open).not.toHaveBeenCalled();
  });
});
