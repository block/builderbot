import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { BranchTimeline as BranchTimelineData, CommitTimelineItem } from '../../types';
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';
import { agentState } from '../agents/agent.svelte';
import { START_IN_PARALLEL_LABEL } from './queuedSessionStart';
import BranchTimeline from './BranchTimeline.svelte';

// "Start in parallel" on the real timeline: which queued rows have it on
// their menu, when it is disabled and what it says, and what picking it
// asks for. The rule itself is `startInParallelOffer`; this is the timeline
// feeding it the row and the branch.

const CAP = 3;

/** A pending commit row, as the backend sends one. */
function commit(sessionId: string, fields: Partial<CommitTimelineItem> = {}): CommitTimelineItem {
  return {
    id: `commit-${sessionId}`,
    sha: '',
    shortSha: '',
    subject: sessionId,
    author: '',
    authorEmail: '',
    timestamp: 1,
    sortTimestamp: 1,
    order: 0,
    sessionId,
    sessionStatus: 'queued',
    completionReason: null,
    isOwnCommit: true,
    ...fields,
  };
}

function timelineOf(commits: CommitTimelineItem[]): BranchTimelineData {
  return {
    commits,
    notes: [],
    reviews: [],
    images: [],
    gitState: null,
    independentImplementCap: CAP,
  };
}

/** A commit session at work in a side worktree: it holds one parallel slot. */
function implementing(index: number): CommitTimelineItem {
  return commit(`implementing-${index}`, {
    sessionStatus: 'running',
    independentPhase: 'implementing',
  });
}

let component: ReturnType<typeof mount> | null = null;
let onStartQueuedInParallel: ReturnType<typeof vi.fn<(sessionId: string) => void>>;
let onStartQueuedNow: ReturnType<typeof vi.fn<(sessionId: string) => void>>;

/** The timeline's props as a plain object type, which `reactiveProps` wants. */
type TimelineProps = {
  [K in keyof ComponentProps<typeof BranchTimeline>]: ComponentProps<typeof BranchTimeline>[K];
};

function render(commits: CommitTimelineItem[], extra: Partial<TimelineProps> = {}) {
  const props = reactiveProps<TimelineProps>({
    timeline: timelineOf(commits),
    onStartQueuedNow,
    onStartQueuedInParallel,
    onDeletePendingCommit: () => {},
    ...extra,
  });
  component = mount(BranchTimeline, { target: document.body, props });
  flushSync();
  return props;
}

function closeMenu() {
  document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
  flushSync();
}

/** Right-clicks the row of `sessionId`'s commit: the menu's items, by their text. */
function menuFor(sessionId: string): Map<string, HTMLElement> {
  closeMenu();
  const row = document.querySelector<HTMLElement>(
    `[data-timeline-context-menu-key="pending-${sessionId}"]`
  );
  if (!row) return new Map();
  row.dispatchEvent(
    new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 10, clientY: 10 })
  );
  flushSync();
  const items = new Map<string, HTMLElement>();
  const content = document.querySelector<HTMLElement>('[data-slot="context-menu-content"]');
  for (const item of content?.querySelectorAll<HTMLElement>('[role="menuitem"]') ?? []) {
    items.set(item.textContent?.replace(/\s+/g, ' ').trim() ?? '', item);
  }
  return items;
}

/** The "Start in parallel" item on `sessionId`'s row, if its menu has one. */
function startInParallelItem(sessionId: string): HTMLElement | undefined {
  return [...menuFor(sessionId)].find(([text]) => text.startsWith(START_IN_PARALLEL_LABEL))?.[1];
}

/** What the item says under its label when it is disabled; null when it can be picked. */
function unavailableReason(sessionId: string): string | null | undefined {
  const item = startInParallelItem(sessionId);
  if (!item) return undefined;
  if (!item.hasAttribute('data-disabled')) return null;
  return item.textContent?.replace(/\s+/g, ' ').trim().slice(START_IN_PARALLEL_LABEL.length).trim();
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
  onStartQueuedInParallel = vi.fn<(sessionId: string) => void>();
  onStartQueuedNow = vi.fn<(sessionId: string) => void>();
  agentState.providers = [
    { id: 'claude', label: 'Claude Code', supportsIndependentSessions: true },
    { id: 'amp', label: 'Amp', supportsIndependentSessions: false },
  ];
  agentState.loaded = true;
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
  agentState.providers = [];
  agentState.loaded = false;
  vi.unstubAllGlobals();
});

describe('BranchTimeline "Start in parallel"', () => {
  it('is on the menu of a queued serial commit session, beside "Start now", and starts that session', () => {
    render([commit('first'), commit('second', { sessionProvider: 'claude' })]);

    const items = menuFor('second');
    expect([...items.keys()]).toEqual(['Start now', START_IN_PARALLEL_LABEL, 'Delete']);

    items.get(START_IN_PARALLEL_LABEL)!.click();
    flushSync();

    expect(onStartQueuedInParallel.mock.calls).toEqual([['second']]);
    expect(onStartQueuedNow).not.toHaveBeenCalled();
  });

  it('is only on a queued commit session that is serial and has never started', () => {
    render([
      commit('fresh'),
      commit('waiting-to-implement', { independentPhase: 'implementing' }),
      commit('waiting-to-land', { independentPhase: 'awaiting_integration' }),
      commit('rebase', { pipelineKind: 'rebase' }),
      commit('squash', { pipelineKind: 'squash' }),
      commit('resumes', { resumesConversation: true }),
      commit('running', { sessionStatus: 'running' }),
      commit('stopped', { sessionStatus: 'cancelled', completionReason: 'interrupted' }),
    ]);

    expect(unavailableReason('fresh')).toBeNull();
    for (const row of [
      'waiting-to-implement',
      'waiting-to-land',
      'rebase',
      'squash',
      'resumes',
      'running',
      'stopped',
    ]) {
      expect(startInParallelItem(row), row).toBeUndefined();
    }
  });

  it('is disabled on a remote branch and says so', () => {
    render([commit('queued', { sessionProvider: 'claude' })], { remote: true });

    expect(unavailableReason('queued')).toBe('Not available on a remote branch.');
    startInParallelItem('queued')!.click();
    flushSync();
    expect(onStartQueuedInParallel).not.toHaveBeenCalled();
  });

  it('is disabled for a session whose agent cannot run in parallel, naming the agent', () => {
    render([commit('on-amp', { sessionProvider: 'amp' }), commit('on-claude')]);

    expect(unavailableReason('on-amp')).toBe('Not available with Amp.');
    // A session that names no agent runs on the first one installed.
    expect(unavailableReason('on-claude')).toBeNull();
  });

  it('is disabled when no agent is installed, and while agents are being looked for', () => {
    agentState.providers = [];
    render([commit('queued')]);
    expect(unavailableReason('queued')).toBe('Not available: no installed agent was found.');

    agentState.loaded = false;
    flushSync();
    expect(unavailableReason('queued')).toBe('Looking for installed agents…');
  });

  it('is left out while every parallel slot is taken, and comes back when one is free', () => {
    const queued = commit('queued');
    const props = render([queued, ...[0, 1, 2].map(implementing)]);
    expect(startInParallelItem('queued')).toBeUndefined();

    props.timeline = timelineOf([queued, implementing(0), implementing(1)]);
    flushSync();
    expect(unavailableReason('queued')).toBeNull();
  });

  it('is left out while the branch is provisioning, transferring, or the row is being deleted', () => {
    const queued = commit('queued');
    const props = render([queued], { provisioningLabel: 'Creating worktree…' });
    expect(startInParallelItem('queued')).toBeUndefined();

    props.provisioningLabel = undefined;
    flushSync();
    expect(unavailableReason('queued')).toBeNull();

    props.transferring = true;
    flushSync();
    expect(startInParallelItem('queued')).toBeUndefined();

    props.transferring = false;
    props.deletingItems = [{ type: 'commit', id: queued.id! }];
    flushSync();
    expect(startInParallelItem('queued')).toBeUndefined();
  });

  it('is not offered where nothing handles it', () => {
    render([commit('queued')], { onStartQueuedInParallel: undefined });

    expect(startInParallelItem('queued')).toBeUndefined();
    expect([...menuFor('queued').keys()]).toEqual(['Start now', 'Delete']);
  });
});
