import { flushSync, mount, tick, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// "Restack children", from the plan to the app's answer, with the real
// dialog chrome. The dialog is only an offer: opening it reads the plan,
// which queues nothing, and the restacks are queued by its button alone.

import RestackChildrenDialog from './RestackChildrenDialog.svelte';
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';
import type { RestackChildrenPlan, RestackChildrenResponse } from '../../types';

/** The dialog's props as a plain object type, which `reactiveProps` wants. */
type Props = {
  [K in keyof ComponentProps<typeof RestackChildrenDialog>]: ComponentProps<
    typeof RestackChildrenDialog
  >[K];
};

let component: ReturnType<typeof mount> | null = null;
let target: HTMLElement;

/** bits-ui focuses the dialog on a 0 ms timer after it opens; let it, then render. */
async function settle() {
  await new Promise((resolve) => setTimeout(resolve, 30));
  await tick();
  flushSync();
}

const plan: RestackChildrenPlan = {
  branchId: 'a',
  branchName: 'feat-a',
  waitsForPush: false,
  steps: [
    { branchId: 'b', branchName: 'feat-b', parentBranchId: 'a', onto: 'feat-a', depth: 1 },
    { branchId: 'c', branchName: 'feat-c', parentBranchId: 'b', onto: 'feat-b', depth: 2 },
  ],
  leftOut: [],
};

const response: RestackChildrenResponse = {
  queued: [
    { branchId: 'b', branchName: 'feat-b', rebaseSessionId: 'rb', pushSessionId: 'pb' },
    { branchId: 'c', branchName: 'feat-c', rebaseSessionId: 'rc', pushSessionId: 'pc' },
  ],
  leftOut: [],
};

async function open(extra: Partial<Props> = {}): Promise<Props> {
  const props = reactiveProps<Props>({
    open: true,
    branchName: 'feat-a',
    onPlan: vi.fn(async () => plan),
    onRestack: vi.fn(async () => response),
    ...extra,
  });
  component = mount(RestackChildrenDialog, { target, props });
  flushSync();
  await settle();
  return props;
}

function dialog(): HTMLElement | null {
  return document.querySelector<HTMLElement>('[role="dialog"]');
}

function dialogText(): string {
  return (dialog()?.textContent ?? '').replace(/\s+/g, ' ').trim();
}

function step(): string | undefined {
  return dialog()?.querySelector<HTMLElement>('[data-restack-children-step]')?.dataset
    .restackChildrenStep;
}

function listed(selector: string): string[] {
  return [...(dialog()?.querySelectorAll<HTMLElement>(selector) ?? [])].map((item) =>
    (item.textContent ?? '').replace(/\s+/g, ' ').trim()
  );
}

function buttonNamed(name: string): HTMLButtonElement {
  const found = [...document.querySelectorAll('button')].find(
    (b) => b.textContent?.trim() === name
  );
  if (!found) throw new Error(`no "${name}" button`);
  return found;
}

async function click(name: string) {
  buttonNamed(name).click();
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
  target = document.createElement('div');
  document.body.appendChild(target);
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  target.remove();
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

describe('RestackChildrenDialog', () => {
  it('reads the plan when it opens and queues nothing', async () => {
    const props = await open();

    expect(props.onPlan).toHaveBeenCalledTimes(1);
    expect(props.onRestack).not.toHaveBeenCalled();
    expect(step()).toBe('plan');
    expect(dialogText()).toContain('Restack Children');
    expect(dialogText()).toContain(
      "2 branches are stacked on 'feat-a'. Restack and force-push them, from the bottom up?"
    );
    // In the order the restacks run, a branch after the one it is on.
    expect(listed('ol.restack-list li')).toEqual(['feat-b onto feat-a', 'feat-c onto feat-b']);
    expect(dialogText()).toContain('It is then force-pushed.');
    expect(dialogText()).toContain("'feat-a' itself is not rebased or pushed.");
  });

  it('does not read a plan while it is closed', async () => {
    const props = await open({ open: false });

    expect(dialog()).toBeNull();
    expect(props.onPlan).not.toHaveBeenCalled();
    expect(props.onRestack).not.toHaveBeenCalled();
  });

  it('queues nothing when it is dismissed', async () => {
    const props = await open();

    await click('Not Now');

    expect(props.open).toBe(false);
    expect(props.onRestack).not.toHaveBeenCalled();
  });

  it('queues the restacks on confirm and says where they show', async () => {
    const props = await open();

    await click('Restack and Force Push 2 branches');

    expect(props.onRestack).toHaveBeenCalledTimes(1);
    expect(step()).toBe('queued');
    expect(dialogText()).toContain('Restacks Queued');
    expect(dialogText()).toContain('Queued a restack and a force push for 2 branches.');
    expect(listed('ul.restack-list li')).toEqual(['feat-b', 'feat-c']);

    await click('Done');
    expect(props.open).toBe(false);
    expect(props.onRestack).toHaveBeenCalledTimes(1);
  });

  it("shows the app's refusal with nothing to confirm", async () => {
    const refusal =
      "Push 'feat-a' first: it has commits that are not on origin, and the branches stacked on it are restacked onto it as origin has it. Nothing was queued.";
    const props = await open({
      onPlan: vi.fn(async () => {
        throw new Error(refusal);
      }),
    });

    expect(step()).toBe('refused');
    expect(dialog()!.querySelector('[role="alert"]')!.textContent).toBe(refusal);
    expect([...dialog()!.querySelectorAll('button')].map((b) => b.textContent?.trim())).toContain(
      'Close'
    );
    expect(dialogText()).not.toContain('Restack and Force Push');

    await click('Close');
    expect(props.open).toBe(false);
    expect(props.onRestack).not.toHaveBeenCalled();
  });

  it('lists the branches that are left out, with the reason, before and after', async () => {
    const leftOut = [
      {
        branchId: 'm',
        branchName: 'feat-merged',
        reason: 'Its pull request is merged, so it is not rebased or pushed again.',
      },
      {
        branchId: 'n',
        branchName: 'feat-on-merged',
        reason: "It is stacked on 'feat-merged', which is left out.",
      },
    ];
    await open({
      onPlan: vi.fn(async () => ({ ...plan, steps: [plan.steps[0]], leftOut })),
      onRestack: vi.fn(async () => ({ queued: [response.queued[0]], leftOut })),
    });

    expect(dialogText()).toContain("1 branch is stacked on 'feat-a'. Restack and force-push it?");
    expect(dialogText()).toContain('2 branches are left out:');
    expect(listed('ul.left-out li')).toEqual([
      'feat-merged Its pull request is merged, so it is not rebased or pushed again.',
      "feat-on-merged It is stacked on 'feat-merged', which is left out.",
    ]);

    await click('Restack and Force Push 1 branch');

    expect(step()).toBe('queued');
    expect(dialogText()).toContain('Queued a restack and a force push for 1 branch.');
    expect(listed('ul.left-out li')).toHaveLength(2);
  });

  // The app answers a plan that leaves every stacked branch out, and refuses
  // only the request to queue it. Drawn as a plan, that read "0 branches are
  // stacked on 'feat-a'" over an enabled "Restack and Force Push 0 branches".
  it('shows a plan that leaves every branch out as one with nothing to confirm', async () => {
    const leftOut = [
      {
        branchId: 'b',
        branchName: 'feat-b',
        reason: 'Its pull request is merged, so it is not rebased or pushed again.',
      },
      {
        branchId: 'c',
        branchName: 'feat-c',
        reason: "It is stacked on 'feat-b', which is left out.",
      },
    ];
    const props = await open({ onPlan: vi.fn(async () => ({ ...plan, steps: [], leftOut })) });

    expect(step()).toBe('nothing');
    expect(dialogText()).toContain('Restack Children');
    expect(dialogText()).toContain("None of the 2 branches stacked on 'feat-a' can be restacked:");
    expect(listed('ul.left-out li')).toEqual([
      'feat-b Its pull request is merged, so it is not rebased or pushed again.',
      "feat-c It is stacked on 'feat-b', which is left out.",
    ]);
    expect(dialogText()).toContain('Nothing was queued.');
    expect(dialogText()).not.toContain('0 branches');
    expect(dialogText()).not.toContain('Restack and Force Push');
    expect(dialogText()).not.toContain('Restack and force-push');
    expect([...dialog()!.querySelectorAll('button')].map((b) => b.textContent?.trim())).toEqual(
      expect.arrayContaining(['Close'])
    );
    expect(
      [...dialog()!.querySelectorAll('button')].some((b) => b.textContent?.trim() === 'Not Now')
    ).toBe(false);

    await click('Close');
    expect(props.open).toBe(false);
    expect(props.onRestack).not.toHaveBeenCalled();
  });

  it('says the one branch that is left out cannot be restacked', async () => {
    await open({
      afterRewrite: true,
      onPlan: vi.fn(async () => ({
        ...plan,
        steps: [],
        leftOut: [{ branchId: 'b', branchName: 'feat-b', reason: 'It has no worktree.' }],
      })),
    });

    expect(step()).toBe('nothing');
    expect(dialogText()).toContain("The branch stacked on 'feat-a' cannot be restacked:");
    expect(listed('ul.left-out li')).toEqual(['feat-b It has no worktree.']);
  });

  it('says the restacks wait for a push of the branch that is on its way', async () => {
    await open({ onPlan: vi.fn(async () => ({ ...plan, waitsForPush: true })) });

    expect(dialogText()).toContain(
      "Nothing starts until the push of 'feat-a' that is on its way has finished."
    );
  });

  it('says why it opened after "Rebase and force push", and still waits to be confirmed', async () => {
    const props = await open({
      afterRewrite: true,
      onPlan: vi.fn(async () => ({ ...plan, waitsForPush: true })),
    });

    expect(dialogText()).toContain(
      "Rebasing 'feat-a' rewrites commits they carry, so they need a restack once 'feat-a' is pushed. Restack and force-push them too?"
    );
    expect(props.onRestack).not.toHaveBeenCalled();
  });

  it('shows a failure to queue, stays open and can be tried again', async () => {
    const onRestack = vi
      .fn<() => Promise<RestackChildrenResponse>>()
      .mockRejectedValueOnce(new Error('This project is being transferred.'))
      .mockResolvedValueOnce(response);
    const props = await open({ onRestack });

    await click('Restack and Force Push 2 branches');

    expect(step()).toBe('plan');
    expect(dialog()!.querySelector('[role="alert"]')!.textContent).toBe(
      'This project is being transferred.'
    );
    expect(props.open).toBe(true);

    await click('Restack and Force Push 2 branches');
    expect(step()).toBe('queued');
    expect(onRestack).toHaveBeenCalledTimes(2);
  });

  it('cannot be dismissed or confirmed twice while the rows are being queued', async () => {
    let finish!: (value: RestackChildrenResponse) => void;
    const onRestack = vi.fn(
      () => new Promise<RestackChildrenResponse>((resolve) => (finish = resolve))
    );
    const props = await open({ onRestack });

    buttonNamed('Restack and Force Push 2 branches').click();
    await settle();

    expect(dialogText()).toContain('Queueing…');
    expect(buttonNamed('Not Now').disabled).toBe(true);
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await settle();
    expect(props.open).toBe(true);
    expect(onRestack).toHaveBeenCalledTimes(1);

    finish(response);
    await settle();
    expect(step()).toBe('queued');
  });

  it('reads the plan again each time it opens, and forgets the last answer', async () => {
    const onPlan = vi
      .fn<() => Promise<RestackChildrenPlan>>()
      .mockResolvedValueOnce(plan)
      .mockResolvedValueOnce({ ...plan, steps: [plan.steps[0]] });
    const props = await open({ onPlan });
    await click('Restack and Force Push 2 branches');
    expect(step()).toBe('queued');
    await click('Done');

    props.open = true;
    flushSync();
    await settle();

    expect(onPlan).toHaveBeenCalledTimes(2);
    expect(step()).toBe('plan');
    expect(listed('ol.restack-list li')).toEqual(['feat-b onto feat-a']);
    expect(props.onRestack).toHaveBeenCalledTimes(1);
  });

  it('shows that it is reading while the plan is on its way', async () => {
    let answer!: (value: RestackChildrenPlan) => void;
    await open({
      onPlan: vi.fn(() => new Promise<RestackChildrenPlan>((resolve) => (answer = resolve))),
    });

    expect(step()).toBe('loading');
    expect(dialogText()).toContain('Reading the branches stacked on feat-a…');

    answer(plan);
    await settle();
    expect(step()).toBe('plan');
  });
});
