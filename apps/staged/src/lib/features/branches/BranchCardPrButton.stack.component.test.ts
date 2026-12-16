// The PR button of a stacked branch, mounted for real: what it reads beside
// its status while the parent's pull request is open, what a conflict is
// called and what a click does while the branch carries its parent's
// commits, and what "Create PR" does on a branch whose parent is merged.
// The texts and their rules are tested as pure functions (prButtonStatus,
// prButtonTooltip, prButtonMenu); this pins that the button uses them. The
// menu is flattened so its entries can be read and picked under jsdom, and
// the app and the polling and event services are stubbed.
import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch } from '../../types';

const cmd = vi.hoisted(() => ({
  createPr: vi.fn(async (_branchId: string, _provider?: string, _draft?: boolean) => 'session-pr'),
  openUrl: vi.fn(async (_url: string) => {}),
  getPrUrl: vi.fn(async (_branchId: string, _prNumber: number) => 'https://example.test/pr/102'),
  getSession: vi.fn(async (_sessionId: string) => null),
  recoverBranchPr: vi.fn(async (_branchId: string) => null),
}));

vi.mock('$lib/components/ui/dropdown-menu', async () => {
  const { default: Passthrough } = await import('../sessions/testStubs/PassthroughStub.svelte');
  const { default: MenuItem } = await import('../sessions/testStubs/MenuItemStub.svelte');
  const { default: Empty } = await import('../sessions/testStubs/EmptyStub.svelte');
  return {
    Root: Passthrough,
    Trigger: Empty,
    Content: Passthrough,
    Item: MenuItem,
    Separator: Empty,
  };
});
vi.mock('../../api/commands', () => cmd);
vi.mock('../../transport', () => ({ writeClipboardText: vi.fn(async () => {}) }));
vi.mock('svelte-sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }));
vi.mock('../../services/prPollingService', () => ({
  onStale: () => () => {},
  onRefreshing: () => () => {},
  isRefreshing: () => false,
  shouldAttemptRecovery: () => false,
  clearRecoveryAttempt: () => {},
  updateChecksStatus: () => {},
  refreshNow: () => {},
}));
vi.mock('../../services/branchEventService', () => ({
  onBranchPrStatusChanged: () => () => {},
  onBranchPrStatusCleared: () => () => {},
}));
vi.mock('../layout/navigation.svelte', () => ({ onViewHidden: () => {} }));
vi.mock('../settings/preferences.svelte', () => ({ getPreferredAgent: () => undefined }));
vi.mock('../agents/agent.svelte', () => ({ agentState: { providers: [] }, REMOTE_AGENTS: [] }));
vi.mock('./BranchPushErrorDialog.svelte', () => import('../sessions/testStubs/EmptyStub.svelte'));

import BranchCardPrButton from './BranchCardPrButton.svelte';
import { prStateStore } from '../../stores/prState.svelte';
import type { RestackAction, StackParent } from './stackFlags';

type Props = ComponentProps<typeof BranchCardPrButton>;

/** `feat-b`, stacked on the project branch `parent` (`feat-a`). */
function branch(overrides: Partial<Branch> = {}): Branch {
  return {
    id: 'child',
    projectId: 'p1',
    projectRepoId: 'r1',
    branchName: 'feat-b',
    baseBranch: 'origin/feat-a',
    branchType: 'local',
    prNumber: null,
    prState: null,
    prChecksStatus: null,
    prReviewDecision: null,
    prMergeable: null,
    prDraft: null,
    prHeadSha: null,
    prFetchedAt: null,
    prUrl: null,
    deferredPush: null,
    stack: { parentBranchId: 'parent', externalBase: null, depth: 1, position: 1, cycle: false },
    ...overrides,
  } as Branch;
}

/** The same branch with pull request #102 open. */
function withPr(overrides: Partial<Branch> = {}): Branch {
  return branch({
    prNumber: 102,
    prState: 'OPEN',
    prHeadSha: 'abcdef1234',
    prUrl: 'https://example.test/pr/102',
    ...overrides,
  });
}

const openParent: StackParent = { prNumber: 101, prState: 'OPEN', baseBranch: 'origin/main' };

const restack: RestackAction = {
  title:
    "Restack onto main: rebase this branch's own commits and leave behind the 2 commits it has from feat-a (merged as #101).",
  squashBlockedReason: 'Restack first.',
};

let component: ReturnType<typeof mount> | null = null;

function mountButton(extra: Partial<Props> & { branch: Branch }) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(BranchCardPrButton, {
    target,
    props: { isLocal: true, isRemote: false, hasCodeChanges: true, timeline: null, ...extra },
  });
  flushSync();
}

/** The button itself: the first one, ahead of the menu's entries. */
function button(): HTMLButtonElement {
  return document.querySelector<HTMLButtonElement>('button:not([role="menuitem"])')!;
}

function label(): string {
  return button().textContent!.replace(/\s+/g, ' ').trim();
}

/** The button's tooltip, a line per entry. */
function tooltip(): string[] {
  return (button().closest('[title]')?.getAttribute('title') ?? '').split('\n');
}

function menuLabels(): string[] {
  return [...document.querySelectorAll('[role="menuitem"]')].map((item) =>
    item.textContent!.trim()
  );
}

function menuItem(text: string): HTMLButtonElement {
  return [...document.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')].find(
    (item) => item.textContent!.trim() === text
  )!;
}

async function settle() {
  await Promise.resolve();
  await Promise.resolve();
  flushSync();
}

beforeEach(() => {
  for (const mock of Object.values(cmd)) mock.mockClear();
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
  prStateStore.clearPrState('child');
});

describe('"Blocked by #N" beside the status', () => {
  it('follows the status of a pull request whose parent is open', () => {
    mountButton({
      branch: withPr({ prReviewDecision: 'APPROVED', prMergeable: true }),
      stackParent: openParent,
    });

    expect(label()).toBe('Approved · Blocked by #101');
    expect(tooltip().slice(0, 2)).toEqual([
      'View PR #102',
      'Blocked by #101: this pull request targets feat-a, so its changes reach main only after PR #101 is merged.',
    ]);
  });

  it('follows "View PR #N" when the pull request has no status to show', () => {
    mountButton({ branch: withPr(), stackParent: openParent });

    expect(label()).toBe('View PR #102 · Blocked by #101');
  });

  it('is gone once the parent is merged, and absent for a branch stacked on nothing', () => {
    mountButton({
      branch: withPr({ prReviewDecision: 'APPROVED' }),
      stackParent: { ...openParent, prState: 'MERGED' },
    });
    expect(label()).toBe('Approved');
    expect(tooltip().join('\n')).not.toContain('Blocked by');

    unmount(component!);
    document.body.innerHTML = '';
    mountButton({
      branch: withPr({ prReviewDecision: 'APPROVED', baseBranch: 'origin/main', stack: undefined }),
    });
    expect(label()).toBe('Approved');
  });

  it('still opens the pull request on a click', async () => {
    mountButton({
      branch: withPr({ prReviewDecision: 'APPROVED' }),
      stackParent: openParent,
    });

    button().click();
    await settle();

    expect(cmd.openUrl).toHaveBeenCalledWith('https://example.test/pr/102');
  });
});

describe('"Needs restack"', () => {
  // The parent was squash-merged and GitHub retargeted this pull request
  // onto main, where the parent's commits conflict with their own squash.
  const retargeted = () => withPr({ baseBranch: 'origin/main', prMergeable: false });

  it('names the conflict and restacks on a click, with the pull request in the menu', async () => {
    const onRestack = vi.fn();
    mountButton({ branch: retargeted(), restack, onRestack });

    expect(label()).toBe('Needs restack');
    expect(tooltip()[0]).toBe(restack.title);
    expect(menuLabels()).toEqual(['View PR #102', 'Copy PR URL']);

    button().click();
    await settle();

    expect(onRestack).toHaveBeenCalledOnce();
    expect(cmd.openUrl).not.toHaveBeenCalled();

    menuItem('View PR #102').click();
    await settle();
    expect(cmd.openUrl).toHaveBeenCalledWith('https://example.test/pr/102');
  });

  // An approved pull request read "Approved" over a tooltip that began
  // "Needs restack", and the click opened the pull request.
  it('says so on an approved pull request too: label, tooltip and click agree', async () => {
    const onRestack = vi.fn();
    mountButton({
      branch: withPr({
        baseBranch: 'origin/main',
        prMergeable: false,
        prReviewDecision: 'APPROVED',
      }),
      restack,
      onRestack,
    });

    expect(label()).toBe('Needs restack');
    expect(tooltip()[0]).toBe(restack.title);
    expect(menuLabels()).toEqual(['View PR #102', 'Copy PR URL']);

    button().click();
    await settle();

    expect(onRestack).toHaveBeenCalledOnce();
    expect(cmd.openUrl).not.toHaveBeenCalled();
  });

  it('leaves an approved pull request that conflicts as "Approved" with nothing to restack', async () => {
    const onRestack = vi.fn();
    mountButton({
      branch: withPr({
        baseBranch: 'origin/main',
        prMergeable: false,
        prReviewDecision: 'APPROVED',
      }),
      onRestack,
    });

    expect(label()).toBe('Approved');

    button().click();
    await settle();

    expect(onRestack).not.toHaveBeenCalled();
    expect(cmd.openUrl).toHaveBeenCalledOnce();
  });

  it('opens the pull request while the card cannot start a rebase', async () => {
    mountButton({ branch: retargeted(), restack });

    expect(label()).toBe('Needs restack');
    expect(tooltip()[0]).toBe('Needs restack');
    expect(menuLabels()).toEqual(['Copy PR URL']);

    button().click();
    await settle();

    expect(cmd.openUrl).toHaveBeenCalledWith('https://example.test/pr/102');
  });

  it('is "Has conflicts", opening the pull request, on a branch with nothing to restack', async () => {
    const onRestack = vi.fn();
    mountButton({ branch: retargeted(), onRestack });

    expect(label()).toBe('Has conflicts');
    expect(tooltip()[0]).toBe('Has conflicts');

    button().click();
    await settle();

    expect(onRestack).not.toHaveBeenCalled();
    expect(cmd.openUrl).toHaveBeenCalledOnce();
  });

  it('leaves a pull request that merges cleanly as it was', () => {
    const onRestack = vi.fn();
    mountButton({
      branch: withPr({ prMergeable: true, prChecksStatus: 'SUCCESS' }),
      restack,
      onRestack,
    });

    expect(label()).toBe('Open');
    expect(menuLabels()).toEqual(['Copy PR URL']);
  });
});

describe('"Create PR" on a branch whose parent is merged', () => {
  it('opens the retarget and creates nothing', async () => {
    const onRetargetBeforeCreate = vi.fn();
    mountButton({ branch: branch(), onRetargetBeforeCreate });
    expect(label()).toBe('Create PR');

    button().click();
    await settle();

    expect(onRetargetBeforeCreate).toHaveBeenCalledOnce();
    expect(cmd.createPr).not.toHaveBeenCalled();
    expect(label()).toBe('Create PR');

    menuItem('Create draft PR').click();
    await settle();

    expect(onRetargetBeforeCreate).toHaveBeenCalledTimes(2);
    expect(cmd.createPr).not.toHaveBeenCalled();
  });

  it('creates the pull request on any other branch', async () => {
    mountButton({ branch: branch() });

    button().click();
    await settle();

    expect(cmd.createPr).toHaveBeenCalledWith('child', undefined, false);
    expect(label()).toBe('Creating PR…');
  });

  // The app checks the parent too, for the cases the card cannot see: a
  // parent with commits origin lacks, or a merged parent with no retarget
  // to offer. Its refusal is the button's error.
  it("shows the app's refusal as the pull request's error", async () => {
    const refusal =
      "Push 'feat-a' first: it has commits that are not on origin, and a pull request for 'feat-b' is compared against origin/feat-a. No pull request was created.";
    cmd.createPr.mockRejectedValueOnce(new Error(refusal));
    mountButton({ branch: branch() });

    button().click();
    await settle();
    expect(label()).toBe('PR failed');

    button().click();
    await settle();
    expect(document.body.textContent).toContain(refusal);
  });
});
