import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import StackChips from './StackChips.svelte';
import type { StackChip } from './stackFlags';

// A chip is text. One that offers an action is a button while the card
// gives it something to call: "parent merged" offers "Retarget and restack".

const merged: StackChip = {
  kind: 'parent-merged',
  label: 'parent merged',
  title: 'feat-a (PR #5) has been merged. This branch is still based on it.',
  action: {
    base: 'main',
    label: 'Retarget…',
    title:
      'feat-a (PR #5) has been merged. This branch is still based on it. Retarget this branch to main and restack it.',
  },
};
const behindParent: StackChip = {
  kind: 'behind-parent',
  label: 'behind parent',
  title: 'feat-a has commits this branch is not based on.',
};

let component: ReturnType<typeof mount> | null = null;

function mountChips(props: ComponentProps<typeof StackChips>) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(StackChips, { target, props });
  flushSync();
}

function chip(kind: string): HTMLElement {
  const found = document.querySelector<HTMLElement>(`[data-stack-chip="${kind}"]`);
  if (!found) throw new Error(`no ${kind} chip`);
  return found;
}

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
});

describe('StackChips', () => {
  it('makes a chip with an action a button that says what the click does', () => {
    const onAction = vi.fn();
    mountChips({ chips: [merged, behindParent], onAction });

    const button = chip('parent-merged');
    expect(button.tagName).toBe('BUTTON');
    // The state, then what the click does, set apart by the chip's styles.
    expect(button.firstChild?.textContent?.trim()).toBe('parent merged');
    expect(button.querySelector('.stack-chip-action')?.textContent).toBe('Retarget…');
    expect(button.getAttribute('aria-label')).toBe(merged.action!.title);
    expect(button.title).toBe(merged.action!.title);

    button.click();

    expect(onAction).toHaveBeenCalledTimes(1);
    expect(onAction).toHaveBeenCalledWith(merged);
  });

  it('leaves a chip with no action as text', () => {
    mountChips({ chips: [merged, behindParent], onAction: vi.fn() });

    const plain = chip('behind-parent');
    expect(plain.tagName).toBe('SPAN');
    expect(plain.textContent).toBe('behind parent');
    expect(plain.title).toBe(behindParent.title);
  });

  it('leaves every chip as text where the card has nothing to call', () => {
    mountChips({ chips: [merged] });

    const plain = chip('parent-merged');
    expect(plain.tagName).toBe('SPAN');
    expect(plain.textContent).toBe('parent merged');
    expect(plain.title).toBe(merged.title);
  });
});
