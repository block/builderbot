// Mounts the notice a branch card shows over its timeline when the branch's
// diff includes commits that are its parent's.
import { flushSync, mount, unmount } from 'svelte';
import { afterEach, describe, expect, it } from 'vitest';
import type { StackParentCommits } from '../../types';
import StackStaleBanner from './StackStaleBanner.svelte';
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';

const merged: StackParentCommits = {
  tipSha: 'a'.repeat(40),
  count: 3,
  mergedPrNumber: 101,
  mergedBranchName: 'feat-auth-api',
};

let component: ReturnType<typeof mount> | null = null;

function render(commits: StackParentCommits | null | undefined, baseBranch = 'main') {
  const target = document.createElement('div');
  document.body.appendChild(target);
  const props = reactiveProps({ commits, baseBranch });
  component = mount(StackStaleBanner, { target, props });
  flushSync();
  const banner = () => target.querySelector<HTMLElement>('.stack-stale-banner');
  const text = () => banner()?.textContent?.replace(/\s+/g, ' ').trim();
  return { props, banner, text };
}

afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = '';
});

describe('StackStaleBanner', () => {
  it('renders nothing for a branch that carries none of a parent', () => {
    expect(render(null).banner()).toBeNull();
    expect(render(undefined).banner()).toBeNull();
  });

  it("names the merged parent, its pull request and how many commits are the parent's", () => {
    const { banner, text } = render(merged);

    expect(text()).toBe(
      "Includes 3 commits from feat-auth-api (merged as #101). They stay in this branch's diff, commit list and pull request until it is restacked."
    );
    expect(banner()!.querySelector('code')?.textContent).toBe('feat-auth-api');
    expect(banner()!.getAttribute('role')).toBe('note');
  });

  it('does not style the stand-in for an unnamed merged branch as a branch name', () => {
    const { banner, text } = render({ ...merged, mergedBranchName: null });

    expect(text()).toContain('Includes 3 commits from a merged branch (merged as #101).');
    expect(banner()!.querySelector('code')).toBeNull();
  });

  it('names the base for a rewritten parent', () => {
    const { banner, text } = render(
      { tipSha: 'b'.repeat(40), count: 1, mergedPrNumber: null, mergedBranchName: null },
      'feat-auth-api'
    );

    expect(text()).toContain(
      'Includes 1 commit from an earlier version of feat-auth-api, which was rewritten.'
    );
    expect(banner()!.querySelector('code')?.textContent).toBe('feat-auth-api');
  });

  it('goes away once the branch is restacked', () => {
    const { props, banner } = render(merged);
    expect(banner()).not.toBeNull();

    props.commits = null;
    flushSync();

    expect(banner()).toBeNull();
  });
});
