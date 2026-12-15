import { flushSync, mount, tick, unmount, type ComponentProps } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// "Change base", from the field to the app's answer, with the real dialog
// chrome. The app retargets the pull request on GitHub before it writes the
// base, so its refusal arrives here as a rejected change: the dialog shows
// it and stays open. A change made from the menu offers a restack; one made
// from the "parent merged" chip restacks as part of the same step.

import ChangeBaseDialog from './ChangeBaseDialog.svelte';

type Props = ComponentProps<typeof ChangeBaseDialog>;

let component: ReturnType<typeof mount> | null = null;
let target: HTMLElement;

/** bits-ui focuses the dialog on a 0 ms timer after it opens; let it, then render. */
async function settle() {
  await new Promise((resolve) => setTimeout(resolve, 30));
  await tick();
  flushSync();
}

async function open(extra: Partial<Props> = {}): Promise<Props> {
  const props: Props = {
    open: true,
    branchName: 'feat-b',
    currentBase: 'origin/feat-a',
    ...extra,
  };
  component = mount(ChangeBaseDialog, { target, props });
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

function field(): HTMLInputElement {
  const input = dialog()?.querySelector<HTMLInputElement>('input');
  if (!input) throw new Error('no base field');
  return input;
}

function type(value: string) {
  const input = field();
  input.value = value;
  input.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
}

function buttonNamed(name: string): HTMLButtonElement {
  const found = [...document.querySelectorAll('button')].find(
    (b) => b.textContent?.trim() === name
  );
  if (!found) throw new Error(`no "${name}" button`);
  return found;
}

async function submit() {
  dialog()!
    .querySelector('form')!
    .dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  await settle();
}

function alertText(): string | null {
  return dialog()?.querySelector('[role="alert"]')?.textContent?.trim() ?? null;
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

describe('ChangeBaseDialog from the menu', () => {
  it('opens on the current base and says the pull request is retargeted first', async () => {
    await open({ prNumber: 7, onChangeBase: vi.fn(), onRestack: vi.fn() });

    expect(dialogText()).toContain('Change Base');
    expect(dialogText()).toContain('New base for feat-b');
    expect(field().value).toBe('feat-a');
    expect(dialogText()).toContain(
      'PR #7 is retargeted on GitHub first. If GitHub refuses, the base is not changed.'
    );
    expect(dialogText()).toContain('The branch is not rebased.');
  });

  it('says only the base in Staged changes when there is no open pull request', async () => {
    await open({ onChangeBase: vi.fn() });

    expect(dialogText()).toContain(
      'This branch has no open pull request, so only its base in Staged changes.'
    );
  });

  it('changes the base, then offers a restack that runs only when taken', async () => {
    const onChangeBase = vi.fn(async () => 'origin/main');
    const onRestack = vi.fn();
    await open({ prNumber: 7, onChangeBase, onRestack });

    type(' origin/main ');
    await submit();

    expect(onChangeBase).toHaveBeenCalledTimes(1);
    expect(onChangeBase).toHaveBeenCalledWith('main');
    expect(onRestack).not.toHaveBeenCalled();
    expect(dialogText()).toContain('Base Changed');
    expect(dialogText()).toContain('feat-b is now based on main. It has not been rebased.');

    buttonNamed('Restack').click();
    await settle();

    expect(onRestack).toHaveBeenCalledTimes(1);
    expect(dialog()).toBeNull();
  });

  it('leaves the branch as it is when the offer is declined', async () => {
    const onRestack = vi.fn();
    await open({ onChangeBase: vi.fn(async () => 'origin/main'), onRestack });
    type('main');
    await submit();

    buttonNamed('Not Now').click();
    await settle();

    expect(onRestack).not.toHaveBeenCalled();
    expect(dialog()).toBeNull();
  });

  it('closes after the change when the branch cannot be rebased right now', async () => {
    const onChangeBase = vi.fn(async () => 'origin/main');
    await open({ onChangeBase, restackUnavailableReason: 'Command in progress' });
    type('main');
    await submit();

    expect(onChangeBase).toHaveBeenCalledWith('main');
    expect(dialog()).toBeNull();
  });

  it("shows GitHub's refusal and stays open with nothing offered", async () => {
    const refusal =
      "GitHub did not retarget PR #7 to 'nope', so the base was not changed: Validation Failed";
    const onChangeBase = vi.fn(async (_base: string): Promise<string> => {
      throw new Error(refusal);
    });
    const onRestack = vi.fn();
    await open({ prNumber: 7, onChangeBase, onRestack });

    type('nope');
    await submit();

    expect(alertText()).toBe(refusal);
    expect(field().value).toBe('nope');
    expect(dialogText()).not.toContain('Base Changed');
    expect(onRestack).not.toHaveBeenCalled();

    // Typing clears the refusal; a second try is sent.
    type('main');
    expect(alertText()).toBeNull();
    onChangeBase.mockResolvedValueOnce('origin/main');
    await submit();
    expect(onChangeBase).toHaveBeenLastCalledWith('main');
    expect(dialogText()).toContain('Base Changed');
  });

  it('asks the app for nothing when the base is blank or unchanged', async () => {
    const onChangeBase = vi.fn();
    await open({ onChangeBase });

    await submit();
    expect(alertText()).toBe("This branch is already based on 'feat-a'.");

    type('  ');
    await submit();
    expect(alertText()).toBe('Enter the branch to base this branch on.');
    expect(onChangeBase).not.toHaveBeenCalled();
  });
});

describe('ChangeBaseDialog from a merged parent', () => {
  it('opens on the parent’s base and promises the restack', async () => {
    await open({
      mode: 'retarget-and-restack',
      initialBase: 'origin/main',
      prNumber: 7,
      onChangeBase: vi.fn(),
      onRestack: vi.fn(),
    });

    expect(field().value).toBe('main');
    expect(buttonNamed('Retarget and Restack')).toBeTruthy();
    expect(dialogText()).toContain('Then the branch is restacked');
  });

  it('says why it opened when a pull request was asked for, above the field', async () => {
    const reason =
      'feat-a (PR #101) has been merged. This branch is still based on it. Retarget and restack it first, then create its pull request.';
    await open({
      mode: 'retarget-and-restack',
      initialBase: 'origin/main',
      reason,
      onChangeBase: vi.fn(),
      onRestack: vi.fn(),
    });

    const note = dialog()!.querySelector<HTMLElement>('[role="note"]')!;
    expect(note.textContent?.trim()).toBe(reason);
    expect(note.compareDocumentPosition(field()) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it('has no such line when opened from the chip or the menu', async () => {
    await open({
      mode: 'retarget-and-restack',
      initialBase: 'origin/main',
      onChangeBase: vi.fn(),
      onRestack: vi.fn(),
    });

    expect(dialog()!.querySelector('[role="note"]')).toBeNull();
  });

  it('retargets, then restacks, without a second question', async () => {
    const order: string[] = [];
    const onChangeBase = vi.fn(async (base: string) => {
      order.push(`base ${base}`);
      return `origin/${base}`;
    });
    const onRestack = vi.fn(() => {
      order.push('restack');
    });
    await open({
      mode: 'retarget-and-restack',
      initialBase: 'main',
      prNumber: 7,
      onChangeBase,
      onRestack,
    });

    await submit();

    expect(order).toEqual(['base main', 'restack']);
    expect(dialog()).toBeNull();
  });

  it('does not restack a branch whose retarget was refused', async () => {
    const onRestack = vi.fn();
    await open({
      mode: 'retarget-and-restack',
      initialBase: 'main',
      prNumber: 7,
      onChangeBase: vi.fn(async () => {
        throw new Error('GitHub did not retarget PR #7');
      }),
      onRestack,
    });

    await submit();

    expect(alertText()).toBe('GitHub did not retarget PR #7');
    expect(onRestack).not.toHaveBeenCalled();
    expect(dialog()).not.toBeNull();
  });

  it('only changes the base, and says why, when the branch cannot be restacked now', async () => {
    const onChangeBase = vi.fn(async () => 'origin/main');
    await open({
      mode: 'retarget-and-restack',
      initialBase: 'main',
      onChangeBase,
      restackUnavailableReason: 'A rebase is already queued or running',
    });

    expect(dialogText()).toContain(
      'It cannot be restacked right now: A rebase is already queued or running.'
    );
    buttonNamed('Change Base');
    await submit();

    expect(onChangeBase).toHaveBeenCalledWith('main');
    expect(dialog()).toBeNull();
  });
});
