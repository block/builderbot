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

function render(
  commits: StackParentCommits | null | undefined,
  baseBranch = 'main',
  unshown: StackParentCommits | null | undefined = undefined
) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  const props = reactiveProps({ commits, baseBranch, unshown });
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
      'Includes 3 commits from feat-auth-api (merged as #101). Restack to remove them.'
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

  // A merged parent's commits on a base that touched their lines again:
  // git shows neither that the base has their changes nor that it lacks them.
  describe('for commits git shows nothing about', () => {
    const unshown: StackParentCommits = { ...merged, count: 2 };

    it('says what could not be shown and what a rebase does, without "Restack"', () => {
      const { banner, text } = render(null, 'main', unshown);

      expect(text()).toBe(
        'Includes 2 commits from feat-auth-api (merged as #101). Git could not show whether main already has their changes, so a rebase keeps them and may stop on one that conflicts. Where it stops, a commit whose change main already has can be skipped. Rebase before squashing.'
      );
      expect(text()).not.toMatch(/restack/i);
      expect(banner()!.querySelector('code')?.textContent).toBe('feat-auth-api');
    });

    it('does not style the stand-in for an unnamed merged branch as a branch name', () => {
      const { banner, text } = render(null, 'main', { ...unshown, mergedBranchName: null });

      expect(text()).toContain('Includes 2 commits from a merged branch (merged as #101).');
      expect(banner()!.querySelector('code')).toBeNull();
    });

    it("gives way to a parent's commits that stay behind", () => {
      const { text } = render(merged, 'main', unshown);

      expect(text()).toBe(
        'Includes 3 commits from feat-auth-api (merged as #101). Restack to remove them.'
      );
    });

    it('goes away once a rebase has settled it', () => {
      const { props, banner } = render(null, 'main', unshown);
      expect(banner()).not.toBeNull();

      props.unshown = null;
      flushSync();

      expect(banner()).toBeNull();
    });
  });

  it('goes away once the branch is restacked', () => {
    const { props, banner } = render(merged);
    expect(banner()).not.toBeNull();

    props.commits = null;
    flushSync();

    expect(banner()).toBeNull();
  });
});
