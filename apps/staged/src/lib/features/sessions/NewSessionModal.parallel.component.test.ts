import { flushSync, mount, tick, unmount, type ComponentProps } from 'svelte';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { Branch, BranchSessionType, CommitMode } from '../../types';

// The "Run in parallel" switch: where it is offered, when it is disabled and
// what it says then, what it does to the Start/Queue button, and what the
// modal submits. The editor, dialog, and agent picker are stubbed out.
vi.mock('$lib/components/ui/dialog', () =>
  import('./testStubs/dialogMock').then((m) => m.dialogModuleMock())
);
vi.mock('./HashtagInput.svelte', () => import('./testStubs/PromptInputStub.svelte'));
vi.mock('./ImageAttachment.svelte', () => import('./testStubs/EmptyStub.svelte'));
vi.mock('../agents/AcpConfigPicker.svelte', () => import('./testStubs/AgentPickerStub.svelte'));
vi.mock('../branches/dragDrop', () => ({ subscribeDragDrop: () => () => {} }));

const agentState = vi.hoisted(() => ({
  providers: [] as Array<{ id: string; label: string; supportsIndependentSessions?: boolean }>,
  loaded: true,
}));
vi.mock('../agents/agent.svelte', () => ({ agentState }));

import NewSessionModal from './NewSessionModal.svelte';

const branch = {
  id: 'branch-1',
  projectId: 'project-1',
  branchName: 'feature-branch',
  worktreePath: '/tmp/worktree',
} as unknown as Branch;

type Props = ComponentProps<typeof NewSessionModal>;

function mountModal(props: Partial<Props> = {}) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  return mount(NewSessionModal, {
    target,
    props: {
      open: true,
      branch,
      mode: 'commit',
      initialPrompt: 'Make the change',
      hashtagItems: [],
      onClose: () => {},
      onSubmit: () => {},
      ...props,
    },
  });
}

async function settle() {
  for (let i = 0; i < 8; i++) {
    await tick();
  }
  flushSync();
}

async function mountSettled(props: Partial<Props> = {}) {
  const modal = mountModal(props);
  flushSync();
  await settle();
  return modal;
}

const parallelSwitch = () => document.querySelector<HTMLButtonElement>('button[role="switch"]');

function requireSwitch(): HTMLButtonElement {
  const el = parallelSwitch();
  if (!el) throw new Error('parallel switch not rendered');
  return el;
}

/** What the switch says beside its label: its hint, or why it is unavailable. */
function switchHint(): string {
  const id = requireSwitch().getAttribute('aria-describedby');
  return (id && document.getElementById(id)?.textContent?.trim()) || '';
}

async function pickAgent(id: 'claude' | 'amp') {
  const btn = document.querySelector<HTMLButtonElement>(`[data-testid="pick-agent-${id}"]`);
  if (!btn) throw new Error(`agent picker stub has no ${id}`);
  btn.click();
  await settle();
}

async function toggleSwitch() {
  requireSwitch().click();
  await settle();
}

function submitButton(): HTMLButtonElement {
  const btn = document.querySelector<HTMLButtonElement>('button[type="submit"]');
  if (!btn) throw new Error('submit button not rendered');
  return btn;
}

const submitLabel = () => submitButton().textContent?.trim();

async function pressModeShortcut(key: string) {
  window.dispatchEvent(new KeyboardEvent('keydown', { key, ctrlKey: true, cancelable: true }));
  await settle();
}

/** The branch-card rule for a branch whose worktree is busy and whose parallel slots are free. */
const busyBranch = (_mode: BranchSessionType, commitMode: CommitMode) => commitMode === 'serial';

describe('NewSessionModal "Run in parallel" switch', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
    agentState.loaded = true;
    agentState.providers = [
      { id: 'claude', label: 'Claude Code', supportsIndependentSessions: true },
      { id: 'amp', label: 'Amp', supportsIndependentSessions: false },
    ];
  });

  it('is offered for a commit session on a branch, off by default', async () => {
    const modal = await mountSettled();
    await pickAgent('claude');

    const el = requireSwitch();
    expect(el.getAttribute('aria-checked')).toBe('false');
    expect(el.disabled).toBe(false);
    const label = document.getElementById(el.getAttribute('aria-labelledby') ?? '');
    expect(label?.textContent).toBe('Run in parallel');
    expect(switchHint()).toContain('own worktree');

    unmount(modal);
  });

  it('is not offered for a note or a review', async () => {
    const modal = await mountSettled({ loadDraftForMode: vi.fn(async () => null) });
    await pickAgent('claude');
    expect(parallelSwitch()).not.toBeNull();

    await pressModeShortcut('1'); // commit → note
    expect(parallelSwitch()).toBeNull();
    await pressModeShortcut('3'); // note → review
    expect(parallelSwitch()).toBeNull();
    await pressModeShortcut('2'); // review → commit
    expect(parallelSwitch()).not.toBeNull();

    unmount(modal);
  });

  it('reads Start with the switch on while the branch is busy, and Queue with it off', async () => {
    const willQueueForMode = vi.fn(busyBranch);
    const modal = await mountSettled({ willQueueForMode });
    await pickAgent('claude');
    expect(submitLabel()).toBe('Queue');

    await toggleSwitch();
    expect(requireSwitch().getAttribute('aria-checked')).toBe('true');
    expect(willQueueForMode).toHaveBeenLastCalledWith('commit', 'independent');
    expect(submitLabel()).toBe('Start');

    await toggleSwitch();
    expect(submitLabel()).toBe('Queue');

    unmount(modal);
  });

  it('reads Queue with the switch on once the parallel slots are taken', async () => {
    const modal = await mountSettled({ willQueueForMode: () => true });
    await pickAgent('claude');
    await toggleSwitch();
    expect(submitLabel()).toBe('Queue');

    unmount(modal);
  });

  it('submits the independent mode with the switch on, and no mode with it off', async () => {
    const onSubmit = vi.fn();
    const on = await mountSettled({ onSubmit });
    await pickAgent('claude');
    await toggleSwitch();
    submitButton().click();
    await settle();
    expect(onSubmit).toHaveBeenCalledTimes(1);
    expect(onSubmit.mock.calls[0][0]).toMatchObject({
      mode: 'commit',
      provider: 'claude',
      commitMode: 'independent',
    });
    unmount(on);

    document.body.innerHTML = '';
    onSubmit.mockClear();
    const off = await mountSettled({ onSubmit });
    await pickAgent('claude');
    submitButton().click();
    await settle();
    expect(onSubmit).toHaveBeenCalledTimes(1);
    expect(onSubmit.mock.calls[0][0].commitMode).toBeUndefined();
    unmount(off);
  });

  it('is disabled on a remote branch, and says why', async () => {
    const onSubmit = vi.fn();
    const willQueueForMode = vi.fn(busyBranch);
    const modal = await mountSettled({ remote: true, onSubmit, willQueueForMode });
    await pickAgent('claude');

    const el = requireSwitch();
    expect(el.disabled).toBe(true);
    expect(el.getAttribute('aria-checked')).toBe('false');
    expect(switchHint()).toBe('Not available on a remote branch.');
    expect(submitLabel()).toBe('Queue');

    submitButton().click();
    await settle();
    expect(onSubmit.mock.calls[0][0].commitMode).toBeUndefined();

    unmount(modal);
  });

  it('is disabled for an agent that cannot work in a second directory, and names it', async () => {
    const modal = await mountSettled();
    await pickAgent('amp');

    expect(requireSwitch().disabled).toBe(true);
    expect(switchHint()).toBe('Not available with Amp.');

    unmount(modal);
  });

  it('is disabled when no agent is installed', async () => {
    agentState.providers = [];
    const modal = await mountSettled();

    expect(requireSwitch().disabled).toBe(true);
    expect(switchHint()).toBe('Not available: no installed agent was found.');

    unmount(modal);
  });

  it('stops asking for the mode when the agent is changed to one that cannot run it', async () => {
    const onSubmit = vi.fn();
    const willQueueForMode = vi.fn(busyBranch);
    const modal = await mountSettled({ onSubmit, willQueueForMode });
    await pickAgent('claude');
    await toggleSwitch();
    expect(submitLabel()).toBe('Start');

    await pickAgent('amp');
    // The switch shows off and the button goes back to the serial answer…
    expect(requireSwitch().getAttribute('aria-checked')).toBe('false');
    expect(requireSwitch().disabled).toBe(true);
    expect(submitLabel()).toBe('Queue');

    // …and coming back to an agent that can restores what was asked for.
    await pickAgent('claude');
    expect(requireSwitch().getAttribute('aria-checked')).toBe('true');
    expect(submitLabel()).toBe('Start');

    await pickAgent('amp');
    submitButton().click();
    await settle();
    expect(onSubmit.mock.calls[0][0]).toMatchObject({ provider: 'amp' });
    expect(onSubmit.mock.calls[0][0].commitMode).toBeUndefined();

    unmount(modal);
  });
});
