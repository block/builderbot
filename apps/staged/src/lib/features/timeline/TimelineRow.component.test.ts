import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import TimelineRow from './TimelineRow.svelte';

// The row's body click. The row honours whatever handler its parent passes,
// so a queued, running or failed row opens its session the way a finished
// one opens its artifact; only a row being deleted ignores the click, and a
// row given no handler does not read as clickable.

type RowProps = ComponentProps<typeof TimelineRow>;

let component: ReturnType<typeof mount> | null = null;
let host: HTMLElement;

function render(props: RowProps): HTMLElement {
  component = mount(TimelineRow, { target: host, props });
  flushSync();
  const row = host.querySelector<HTMLElement>('.timeline-row');
  if (!row) throw new Error('row not rendered');
  return row;
}

function button(row: HTMLElement, label: string): HTMLButtonElement {
  const found = row.querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`);
  if (!found) throw new Error(`no "${label}" button`);
  return found;
}

/** A click on the row's title: it bubbles to the row body as a real one does. */
function clickBody(row: HTMLElement) {
  const title = row.querySelector<HTMLElement>('.timeline-title');
  if (!title) throw new Error('title not rendered');
  title.click();
  flushSync();
}

beforeEach(() => {
  host = document.createElement('div');
  document.body.appendChild(host);
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  host.remove();
});

describe('TimelineRow body click', () => {
  it.each<RowProps['type']>([
    'note',
    'commit',
    'generating-note',
    'pending-commit',
    'generating-review',
    'queued-commit',
    'queued-note',
    'failed-review',
    'failed-note',
  ])('calls onItemClick on a %s row and reads as clickable', (type) => {
    const onItemClick = vi.fn();
    const row = render({ type, title: 'Row', sessionId: 'session-1', onItemClick });

    expect(row.classList.contains('clickable')).toBe(true);
    clickBody(row);

    expect(onItemClick).toHaveBeenCalledTimes(1);
  });

  it('keeps the pending and failed looks on a row that opens something', () => {
    const pending = render({ type: 'generating-note', title: 'Row', onItemClick: vi.fn() });
    expect(pending.classList.contains('pending')).toBe(true);
    unmount(component!);

    const failed = render({ type: 'failed-commit', title: 'Row', onItemClick: vi.fn() });
    expect(failed.classList.contains('failed')).toBe(true);
  });

  it.each<RowProps['type']>(['note', 'generating-note', 'queued-commit', 'failed-review'])(
    'ignores the click on a %s row being deleted',
    (type) => {
      const onItemClick = vi.fn();
      const row = render({
        type,
        title: 'Row',
        sessionId: 'session-1',
        deleting: true,
        onItemClick,
      });

      expect(row.classList.contains('clickable')).toBe(false);
      clickBody(row);

      expect(onItemClick).not.toHaveBeenCalled();
    }
  );

  it.each<RowProps['type']>([
    'note',
    'generating-note',
    'failed-review',
    'git-info',
    'provisioning',
  ])('does not read as clickable on a %s row given no handler', (type) => {
    const row = render({ type, title: 'Row', sessionId: 'session-1' });

    expect(row.classList.contains('clickable')).toBe(false);
    // Nothing to call; the click must simply not throw.
    clickBody(row);
  });
});

describe('TimelineRow action buttons', () => {
  it('opens the chat from the chat button without also clicking the row', () => {
    const onItemClick = vi.fn();
    const onSessionClick = vi.fn();
    const row = render({
      type: 'generating-note',
      title: 'Row',
      sessionId: 'session-1',
      onItemClick,
      onSessionClick,
    });

    button(row, 'View session').click();
    flushSync();

    expect(onSessionClick.mock.calls).toEqual([['session-1']]);
    expect(onItemClick).not.toHaveBeenCalled();
  });

  it('resumes from the Resume button without also clicking the row', () => {
    const onItemClick = vi.fn();
    const onResumeClick = vi.fn();
    const row = render({
      type: 'failed-note',
      title: 'Row',
      sessionId: 'session-1',
      onItemClick,
      onResumeClick,
    });

    button(row, 'Resume').click();
    flushSync();

    expect(onResumeClick).toHaveBeenCalledTimes(1);
    expect(onItemClick).not.toHaveBeenCalled();
  });

  it('deletes from the Delete button without also clicking the row', () => {
    const onItemClick = vi.fn();
    const onDeleteClick = vi.fn();
    const row = render({
      type: 'failed-commit',
      title: 'Row',
      sessionId: 'session-1',
      onItemClick,
      onDeleteClick,
    });

    button(row, 'Delete').click();
    flushSync();

    expect(onDeleteClick).toHaveBeenCalledTimes(1);
    expect(onItemClick).not.toHaveBeenCalled();
  });

  it('still has no chat button on a queued row: the row click is the way in', () => {
    const row = render({
      type: 'queued-commit',
      title: 'Row',
      sessionId: 'session-1',
      onItemClick: vi.fn(),
      onSessionClick: vi.fn(),
    });

    expect(row.querySelector('button[aria-label="View session"]')).toBeNull();
  });

  it("opens a queued child's chat from its badge, not the parent row's dialog", () => {
    const onItemClick = vi.fn();
    const onChildSessionClick = vi.fn();
    const row = render({
      type: 'generating-note',
      title: 'Row',
      sessionId: 'session-1',
      onItemClick,
      onChildSessionClick,
      childSessionBadges: [
        { key: 'child-1', sessionType: 'commit', status: 'queued', label: 'Fix', title: 'Fix it' },
      ],
    });

    const badge = row.querySelector<HTMLElement>('.child-session-badge');
    if (!badge) throw new Error('badge not rendered');
    badge.click();
    flushSync();

    expect(onChildSessionClick.mock.calls).toEqual([['child-1']]);
    expect(onItemClick).not.toHaveBeenCalled();
  });
});
