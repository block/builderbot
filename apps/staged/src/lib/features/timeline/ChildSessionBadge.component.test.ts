import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type ChildSessionBadge from './ChildSessionBadge.svelte';
import ChildSessionBadgeInRow from './testStubs/ChildSessionBadgeInRow.svelte';

// The badge sits inside its parent's timeline row, whose body click opens the
// parent's dialog. A badge that opens the child's chat therefore has to be a
// button that keeps its click to itself, for a queued child as much as a
// running one.

type BadgeProps = ComponentProps<typeof ChildSessionBadge>;

let component: ReturnType<typeof mount> | null = null;
let host: HTMLElement;
/** The click handler of the row the badge sits in. */
let onRowClick: ReturnType<typeof vi.fn<() => void>>;

function render(props: Partial<BadgeProps>): HTMLElement {
  component = mount(ChildSessionBadgeInRow, {
    target: host,
    props: {
      sessionType: 'note',
      status: 'running',
      label: 'Plan',
      title: 'Plan it',
      onRowClick,
      ...props,
    },
  });
  flushSync();
  const badge = host.querySelector<HTMLElement>('.child-session-badge');
  if (!badge) throw new Error('badge not rendered');
  return badge;
}

beforeEach(() => {
  onRowClick = vi.fn<() => void>();
  host = document.createElement('div');
  document.body.appendChild(host);
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  host.remove();
});

describe('ChildSessionBadge', () => {
  it.each<BadgeProps['status']>(['queued', 'running', 'disconnected'])(
    'is a button that opens the chat and stops the click when %s',
    (status) => {
      const onclick = vi.fn();
      const badge = render({ status, onclick });

      expect(badge.tagName).toBe('BUTTON');
      badge.click();
      flushSync();

      expect(onclick).toHaveBeenCalledTimes(1);
      expect(onRowClick).not.toHaveBeenCalled();
    }
  );

  it('keeps a queued badge dimmed and labelled as queued once it is a button', () => {
    const badge = render({ status: 'queued', sessionType: 'commit', onclick: vi.fn() });

    expect(badge.classList.contains('queued')).toBe(true);
    expect(badge.getAttribute('title')).toBe('Commit (queued): Plan it');
    expect(badge.getAttribute('aria-label')).toBe('Open chat — Commit (queued): Plan it');
  });

  it('dims only a queued badge', () => {
    const badge = render({ status: 'running', onclick: vi.fn() });

    expect(badge.classList.contains('queued')).toBe(false);
  });

  it('is a plain span that lets the click through when it has nothing to open', () => {
    const badge = render({ status: 'queued' });

    expect(badge.tagName).toBe('SPAN');
    badge.click();

    expect(onRowClick).toHaveBeenCalledTimes(1);
  });
});
