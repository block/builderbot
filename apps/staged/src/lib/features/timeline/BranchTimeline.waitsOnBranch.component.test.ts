import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { BranchTimeline as BranchTimelineData, CommitTimelineItem } from '../../types';
import { queuedLabel } from '../projects/projectTransfer';
import BranchTimeline from './BranchTimeline.svelte';

// A restack "Restack children" queued waits for the push of the branch
// under it, which is a session of another branch. The real timeline says
// so on the row, so the child's card shows why its restack has not started.

/** A pending commit row, as the backend sends one. */
function commit(sessionId: string, fields: Partial<CommitTimelineItem> = {}): CommitTimelineItem {
  return {
    id: `commit-${sessionId}`,
    sha: '',
    shortSha: '',
    subject: 'Rebase branch',
    author: '',
    authorEmail: '',
    timestamp: 1,
    sortTimestamp: 1,
    order: 0,
    sessionId,
    sessionStatus: 'queued',
    completionReason: null,
    isOwnCommit: true,
    pipelineKind: 'rebase',
    ...fields,
  };
}

let component: ReturnType<typeof mount> | null = null;

function render(commits: CommitTimelineItem[], transferring = false) {
  const timeline: BranchTimelineData = {
    commits,
    notes: [],
    reviews: [],
    images: [],
    gitState: null,
  };
  component = mount(BranchTimeline, {
    target: document.body,
    props: { timeline, transferring, onDeletePendingCommit: () => {} },
  });
  flushSync();
}

function rowText(sessionId: string): string {
  const row = document.querySelector<HTMLElement>(
    `[data-timeline-context-menu-key="pending-${sessionId}"]`
  );
  if (!row) throw new Error(`no row for ${sessionId}`);
  return (row.textContent ?? '').replace(/\s+/g, ' ').trim();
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
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

describe('a queued restack that waits for the branch under it', () => {
  it('says which branch it waits for', () => {
    render([commit('restack', { waitsOnBranch: 'feat-a' })]);

    expect(rowText('restack')).toContain("Queued until 'feat-a' is pushed");
  });

  it('reads as any queued row once it waits on no other branch', () => {
    render([commit('restack'), commit('plain', { waitsOnBranch: null })]);

    for (const sessionId of ['restack', 'plain']) {
      expect(rowText(sessionId)).toContain('Queued');
      expect(rowText(sessionId)).not.toContain('is pushed');
    }
  });

  it("is held by a project's transfer like every queued row, whatever it waits for", () => {
    render([commit('restack', { waitsOnBranch: 'feat-a' })], true);

    expect(rowText('restack')).toContain(queuedLabel(true));
    expect(rowText('restack')).not.toContain('is pushed');
  });

  it('says why it was skipped when the push it waited for did not happen', () => {
    const reason = "Skipped because the push of 'feat-a' failed.";
    render([
      commit('restack', {
        sessionStatus: 'cancelled',
        sessionErrorMessage: reason,
        waitsOnBranch: null,
      }),
    ]);

    expect(rowText('restack')).toContain(reason);
    expect(rowText('restack')).not.toContain('no commit created');
  });

  it('says nothing of the other branch once it is running', () => {
    render([commit('restack', { sessionStatus: 'running', waitsOnBranch: 'feat-a' })]);

    expect(rowText('restack')).not.toContain('is pushed');
  });
});
