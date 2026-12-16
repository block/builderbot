import { flushSync, mount, tick, unmount } from 'svelte';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ComponentProps } from 'svelte';
import type { Branch, ProjectRepo, RecentRepo } from '../../types';

// The Add Repository dialog with its real form, repo fields and dialog
// chrome. The recent-repo chips sit inside the form, ahead of Add. While
// they had no `type` each was a submit button: a click on one picked its
// repo and submitted the form in the same press, and a Return, which
// presses a form's first submit button, did that to the first chip. So one
// Return added a repo nobody picked, with Add itself still disabled.
const { commands } = vi.hoisted(() => ({
  commands: {
    listRecentRepos: vi.fn(),
    listUserRepos: vi.fn(),
    searchGithubRepos: vi.fn(),
    getGithubRepo: vi.fn(),
    checkMonorepoModules: vi.fn(),
    detectDefaultBranch: vi.fn(),
    listRepoDirectories: vi.fn(),
    validateSubpath: vi.fn(),
    getPrForRepo: vi.fn(),
    getParentRepo: vi.fn(),
    listPullRequests: vi.fn(),
    listGitBranches: vi.fn(),
  },
}));

vi.mock('../../api/commands', () => commands);
vi.mock('../../stores/repoBadges.svelte', () => ({
  repoBadgeStore: { lookup: () => undefined, ensureForRepos: vi.fn() },
}));

import AddRepoModal from './AddRepoModal.svelte';
import { reactiveProps } from '../sessions/testStubs/reactiveProps.svelte';

const recents: RecentRepo[] = [
  { id: 'r1', githubRepo: 'acme/widgets', subpath: null, lastUsedAt: 2 },
  { id: 'r2', githubRepo: 'acme/gadgets', subpath: 'packages/app', lastUsedAt: 1 },
];

let component: ReturnType<typeof mount> | null = null;

/** Let the dialog open, bits-ui settle its focus and the recents load. */
async function settle() {
  await new Promise((resolve) => setTimeout(resolve, 30));
  await tick();
  flushSync();
}

async function open(
  extra: Partial<ComponentProps<typeof AddRepoModal>> = {},
  { chipCount = recents.length }: { chipCount?: number } = {}
) {
  // The handlers go last, so a test always reads its own mocks back.
  const handlers = { onAdded: vi.fn(), onBranchAdded: vi.fn(), onClose: vi.fn() };
  // Reactive, so a test can close the dialog and open it again.
  const live = reactiveProps({ open: true, ...extra, ...handlers });
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(AddRepoModal, { target, props: live });
  flushSync();
  await settle();
  await vi.waitFor(() => expect(chips()).toHaveLength(chipCount));
  return live;
}

function dialog(): HTMLElement {
  const found = document.querySelector<HTMLElement>('[data-slot="dialog-content"]');
  if (!found) throw new Error('no dialog');
  return found;
}

function form(): HTMLFormElement {
  return dialog().querySelector('form')!;
}

function chips(): HTMLButtonElement[] {
  return [...document.querySelectorAll<HTMLButtonElement>('.recent-chip')];
}

/** The chip of the repo named `name`, wherever it is listed. */
function chipOf(name: string): HTMLButtonElement {
  const found = chips().find((chip) => chip.textContent?.includes(name));
  if (!found) throw new Error(`no chip for ${name}`);
  return found;
}

/** The ⌘ number each chip shows, in order: null for a chip with none. */
function chipShortcuts(): (string | null)[] {
  return chips().map(
    (chip) => chip.querySelector('.recent-chip-shortcut')?.textContent?.trim() ?? null
  );
}

/** The chips in order, as `name` or `name (in project)`. */
function chipList(): string[] {
  return chips().map((chip) => {
    const name = chip.querySelector('.chip-name')!.textContent!.replace(/\s+/g, '');
    return chip.hasAttribute('data-in-project') ? `${name} (in project)` : name;
  });
}

function searchField(): HTMLInputElement {
  return dialog().querySelector<HTMLInputElement>('input[role="combobox"]')!;
}

/** ⌘1–⌘9. The form takes it from the window, the open dropdown from its field. */
async function pressCommandDigit(digit: number, target: EventTarget = window) {
  target.dispatchEvent(
    new KeyboardEvent('keydown', {
      key: String(digit),
      metaKey: true,
      bubbles: true,
      cancelable: true,
    })
  );
  flushSync();
  await settle();
}

function selectedRepoName(): string | null {
  return dialog().querySelector('.repo-name')?.textContent ?? null;
}

/** The search field's dropdown, opened, as `name` or `name (in project)`. */
async function dropdownList(): Promise<string[]> {
  searchField().dispatchEvent(new FocusEvent('focus'));
  flushSync();
  await settle();
  return [...document.querySelectorAll<HTMLElement>('[role="listbox"] .repo-item')].map((item) => {
    const name = item.querySelector('.repo-name')!.textContent!.replace(/\s+/g, '');
    const marked = item.querySelector('.in-project-tag')?.textContent === 'in project';
    expect(item.hasAttribute('data-in-project')).toBe(marked);
    return marked ? `${name} (in project)` : name;
  });
}

function addButton(): HTMLButtonElement {
  const found = [...form().querySelectorAll('button')].find((b) => b.textContent?.trim() === 'Add');
  if (!found) throw new Error('no Add button');
  return found;
}

/** The form's one submit button, whatever it says. */
function submitButton(): HTMLButtonElement {
  return form().querySelector<HTMLButtonElement>('button[type="submit"]')!;
}

function title(): string {
  return dialog().querySelector('[data-slot="dialog-title"]')!.textContent!.trim();
}

function hint(): string | null {
  return dialog().querySelector('.branch-mode-hint')?.textContent?.trim() ?? null;
}

function errorText(): string | null {
  return dialog().querySelector('.error-message')?.textContent?.trim() ?? null;
}

function branchBadge(): string {
  return dialog().querySelector('label[for="project-branch"] .field-badge')!.textContent!.trim();
}

/** The branch field, once the picker has replaced its read-only stand-in. */
async function branchInput(): Promise<HTMLInputElement> {
  return vi.waitFor(() => {
    const input = dialog().querySelector<HTMLInputElement>('input#project-branch:not([readonly])');
    if (!input) throw new Error('no branch picker yet');
    return input;
  });
}

async function typeBranch(name: string) {
  const input = await branchInput();
  input.value = name;
  input.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
  await settle();
}

async function typeSubpath(value: string) {
  const input = dialog().querySelector<HTMLInputElement>('input#project-subpath')!;
  input.value = value;
  input.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
  await settle();
}

function pressReturn(el: Element) {
  const event = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true });
  el.dispatchEvent(event);
  flushSync();
  return event;
}

/**
 * What a browser does for a Return typed in one of the form's fields
 * (HTML's implicit submission), which jsdom leaves out: it presses the
 * form's default button, the first one in tree order that submits, and does
 * nothing while that button is disabled.
 */
function browserReturnInField(target: HTMLFormElement) {
  const defaultButton = [...target.elements].find(
    (el): el is HTMLButtonElement => el instanceof HTMLButtonElement && el.type === 'submit'
  );
  if (defaultButton && !defaultButton.disabled) defaultButton.click();
  flushSync();
  return defaultButton;
}

function expectNothingAdded(props: { onAdded: unknown; onClose: unknown }) {
  expect(props.onAdded).not.toHaveBeenCalled();
  expect(props.onClose).not.toHaveBeenCalled();
  // No repo was picked either: the chips are still offered, Add is still off
  // and nothing was looked up for a repo.
  expect(chips()).toHaveLength(recents.length);
  expect(addButton().disabled).toBe(true);
  expect(commands.checkMonorepoModules).not.toHaveBeenCalled();
}

describe('AddRepoModal', () => {
  beforeAll(() => {
    // jsdom has no Web Animations, which the chips' slide-out starts.
    Element.prototype.animate = () => ({ cancel: () => {} }) as unknown as Animation;
  });

  afterAll(() => {
    delete (Element.prototype as Partial<Element>).animate;
  });

  beforeEach(() => {
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        disconnect() {}
        unobserve() {}
      }
    );
    for (const command of Object.values(commands)) command.mockReset().mockResolvedValue([]);
    commands.listRecentRepos.mockResolvedValue(recents);
    commands.checkMonorepoModules.mockResolvedValue(0);
    commands.detectDefaultBranch.mockResolvedValue('main');
    commands.getPrForRepo.mockResolvedValue(null);
    commands.getParentRepo.mockResolvedValue(null);
    commands.getGithubRepo.mockResolvedValue(null);
  });

  afterEach(() => {
    if (component) unmount(component);
    component = null;
    document.body.innerHTML = '';
    vi.unstubAllGlobals();
  });

  describe('with recent-repo chips shown and no repo selected', () => {
    it('has Add, which is disabled, as the only button that submits the form', async () => {
      await open();

      for (const chip of chips()) {
        expect(chip.form).toBe(form());
        expect(chip.getAttribute('type')).toBe('button');
      }
      const submitters = [...form().elements].filter(
        (el) => (el as HTMLButtonElement).type === 'submit'
      );
      expect(submitters).toEqual([addButton()]);
      expect(addButton().disabled).toBe(true);
    });

    it('adds nothing on Return on the dialog itself', async () => {
      const props = await open();
      dialog().focus();
      expect(document.activeElement).toBe(dialog());

      pressReturn(document.activeElement!);
      await settle();

      expectNothingAdded(props);
    });

    it('adds nothing on Return on the title', async () => {
      const props = await open();

      pressReturn(dialog().querySelector('[data-slot="dialog-title"]')!);
      await settle();

      expectNothingAdded(props);
    });

    it('adds nothing on the Return a browser handles in the empty search field', async () => {
      const props = await open();

      const pressed = browserReturnInField(form());
      await settle();

      expect(pressed).toBe(addButton());
      expectNothingAdded(props);
    });
  });

  it('picks the repo on a click on its chip, and waits for Add', async () => {
    const props = await open();

    chips()[0].click();
    flushSync();
    await settle();

    expect(props.onAdded).not.toHaveBeenCalled();
    expect(props.onClose).not.toHaveBeenCalled();
    expect(dialog().textContent).toContain('acme/widgets');
    expect(addButton().disabled).toBe(false);
  });

  it('adds the picked repo on Return on the dialog', async () => {
    const props = await open();
    chips()[1].click();
    flushSync();
    await settle();
    dialog().focus();

    const event = pressReturn(document.activeElement!);

    await vi.waitFor(() => expect(props.onAdded).toHaveBeenCalledTimes(1));
    expect(props.onAdded.mock.calls[0][0]).toMatchObject({
      nameWithOwner: 'acme/gadgets',
      subpath: 'packages/app',
    });
    expect(props.onClose).toHaveBeenCalledTimes(1);
    expect(event.defaultPrevented).toBe(true);
  });

  // A project can hold several branches of one repository. Picking a repo +
  // subpath it already has used to be refused; now it adds a branch there.
  describe('for a repo the project already has', () => {
    const widgets: ProjectRepo = {
      id: 'row-widgets',
      projectId: 'p1',
      githubRepo: 'acme/widgets',
      subpath: null,
      isPrimary: true,
      reason: null,
      createdAt: 0,
      updatedAt: 0,
    };
    const featureA = {
      id: 'b1',
      projectId: 'p1',
      projectRepoId: widgets.id,
      branchName: 'feature-a',
      prNumber: 7,
      createdAt: 1,
    } as Branch;
    const project = { attachedRepos: [widgets], branches: [featureA] };

    // The hint and the refusal slide out when they no longer apply. The
    // file's stand-in for Web Animations never finishes one, which would
    // leave them in the DOM; here an animation ends on the next task.
    let neverFinishing: typeof Element.prototype.animate;
    beforeEach(() => {
      neverFinishing = Element.prototype.animate;
      Element.prototype.animate = () => {
        const animation = { cancel: () => {}, onfinish: null as (() => void) | null };
        setTimeout(() => animation.onfinish?.(), 0);
        return animation as unknown as Animation;
      };
    });
    afterEach(() => {
      Element.prototype.animate = neverFinishing;
    });

    async function pickWidgets(extra: Partial<ComponentProps<typeof AddRepoModal>> = {}) {
      const props = await open({ ...project, ...extra });
      chipOf('widgets').click();
      flushSync();
      await settle();
      return props;
    }

    // While an attached repo could not be picked it was left out of the
    // chips and the dropdown, so ⌘1–⌘9 counted the repos the project lacks.
    // Listed in its place by recency, it took a number from one of those.
    describe('among the recent repos', () => {
      const sprockets: RecentRepo = {
        id: 'r3',
        githubRepo: 'acme/sprockets',
        subpath: null,
        lastUsedAt: 0,
      };

      beforeEach(() => {
        // widgets, which the project has, is the most recent.
        commands.listRecentRepos.mockResolvedValue([...recents, sprockets]);
      });

      it('is listed after the repos the project lacks, and marked as in the project', async () => {
        await open(project, { chipCount: 3 });

        expect(chipList()).toEqual([
          'acme/gadgets/packages/app',
          'acme/sprockets',
          'acme/widgets (in project)',
        ]);
        expect(chipOf('widgets').querySelector('.chip-in-project')?.textContent).toBe('in project');
        expect(chipOf('widgets').title).toBe(
          'Already in this project. Picking it adds another branch of it.'
        );
        expect(chipOf('gadgets').title).toBe('');
        expect(chipOf('gadgets').querySelector('.chip-in-project')).toBeNull();
      });

      // The dropdown lists the project's own recent repo after the user's
      // repos, so the number it would have as the third chip is another
      // repo there. A chip shows a number only for the repo that number
      // picks in the dropdown too.
      it('shows a ⌘ number on the chips of the repos the project lacks, and none on its own', async () => {
        await open(project, { chipCount: 3 });

        expect(chipShortcuts()).toEqual(['1', '2', null]);
      });

      it('marks nothing, keeps the order and numbers every chip in a project that has none of them', async () => {
        await open({ attachedRepos: [], branches: [] }, { chipCount: 3 });

        expect(chipList()).toEqual(['acme/widgets', 'acme/gadgets/packages/app', 'acme/sprockets']);
        expect(chipShortcuts()).toEqual(['1', '2', '3']);
      });

      const userRepos = [
        {
          name: 'cogs',
          nameWithOwner: 'acme/cogs',
          description: null,
          isPrivate: true,
          updatedAt: '2026-01-01T00:00:00Z',
        },
        {
          name: 'widgets',
          nameWithOwner: 'acme/widgets',
          description: null,
          isPrivate: false,
          updatedAt: '2026-01-01T00:00:00Z',
        },
      ];

      it("lists it last in the search dropdown, after the user's repos, and marks it", async () => {
        commands.listUserRepos.mockResolvedValue(userRepos);
        await open(project, { chipCount: 3 });

        expect(await dropdownList()).toEqual([
          // The recent repos the project lacks, which ⌘1–⌘9 count first.
          'acme/gadgets/packages/app',
          'acme/sprockets',
          // The user's repos, in the order GitHub gave them, as before. One
          // the project has was never left out here, and is now marked.
          'acme/cogs',
          'acme/widgets (in project)',
          // The project's own recent repo, after everything that had a number.
          'acme/widgets (in project)',
        ]);
      });

      it.each([
        // The third chip is the project's own repo, which has no number as
        // a chip. The third item here is the first of the user's repos.
        [3, 'acme/cogs'],
        // The project's own recent repo, last.
        [5, 'acme/widgets'],
      ])(
        'picks with ⌘%i in the open dropdown the repo it picked there before: %s',
        async (digit, repo) => {
          commands.listUserRepos.mockResolvedValue(userRepos);
          await open(project, { chipCount: 3 });
          await dropdownList();

          await pressCommandDigit(digit, searchField());

          expect(selectedRepoName()).toBe(repo);
        }
      );

      it('picks with ⌘1 the repo it picked while attached repos were left out', async () => {
        await open(project, { chipCount: 3 });

        await pressCommandDigit(1);

        expect(selectedRepoName()).toBe('acme/gadgets');
        await vi.waitFor(() => expect(title()).toBe('Add Repository'));
      });

      // With the dropdown closed the chips have the key. The third chip is
      // the project's own repo: it shows no number, and ⌘3 is `acme/cogs`
      // in the dropdown, so it picks nothing here.
      it("picks nothing with the number the project's own chip would have had", async () => {
        await open(project, { chipCount: 3 });

        await pressCommandDigit(3);

        expect(selectedRepoName()).toBeNull();
        expect(chipList()).toHaveLength(3);
      });

      // The chips leave alone a key the dropdown picked an item for, and
      // only that: a key some other handler prevented is still theirs.
      it('picks the chip for a key that a handler other than the dropdown prevented', async () => {
        await open(project, { chipCount: 3 });
        const prevent = (event: Event) => event.preventDefault();
        document.addEventListener('keydown', prevent);
        try {
          await pressCommandDigit(2, document.body);
        } finally {
          document.removeEventListener('keydown', prevent);
        }

        expect(selectedRepoName()).toBe('acme/sprockets');
      });

      // With a search typed, the dropdown's first item is not the first
      // chip. The dropdown picks for the key and the chips leave it.
      it('leaves to the dropdown a key it picked an item for', async () => {
        await open(project, { chipCount: 3 });
        await dropdownList();
        const field = searchField();
        field.value = 'sprock';
        field.dispatchEvent(new Event('input', { bubbles: true }));
        flushSync();
        await settle();

        await pressCommandDigit(1, field);

        expect(selectedRepoName()).toBe('acme/sprockets');
      });

      it('picks the same repos with ⌘1 and ⌘2 as a remote project, which leaves it out', async () => {
        await open({ ...project, canAddBranch: false }, { chipCount: 2 });
        expect(chipList()).toEqual(['acme/gadgets/packages/app', 'acme/sprockets']);

        await pressCommandDigit(2);

        expect(selectedRepoName()).toBe('acme/sprockets');
      });
    });

    it('switches to adding a branch, and needs one named', async () => {
      const props = await pickWidgets();

      expect(title()).toBe('Add Branch');
      expect(hint()).toBe(
        "This project already has acme/widgets, with the branch 'feature-a'. This adds another branch of it, in its own worktree."
      );
      expect(branchBadge()).toBe('Required');
      expect(submitButton().textContent?.trim()).toBe('Add Branch');
      expect(submitButton().disabled).toBe(true);

      // A Return gets nowhere either: the name inferred from the project's
      // went to the repository's first branch.
      dialog().focus();
      pressReturn(document.activeElement!);
      await settle();
      expect(props.onBranchAdded).not.toHaveBeenCalled();
      expect(props.onAdded).not.toHaveBeenCalled();
      expect(props.onClose).not.toHaveBeenCalled();
    });

    it('adds the named branch to the repo row, and attaches nothing', async () => {
      const props = await pickWidgets();
      await typeBranch('feature-b');

      expect(branchBadge()).toBe('New branch');
      expect(submitButton().disabled).toBe(false);
      submitButton().click();

      await vi.waitFor(() => expect(props.onBranchAdded).toHaveBeenCalledTimes(1));
      const [repo, selection] = props.onBranchAdded.mock.calls[0];
      expect(repo.id).toBe(widgets.id);
      expect(selection).toMatchObject({
        nameWithOwner: 'acme/widgets',
        branchName: 'feature-b',
        defaultBranch: 'main',
      });
      expect(selection.subpath).toBeUndefined();
      expect(selection.prNumber).toBeUndefined();
      expect(props.onAdded).not.toHaveBeenCalled();
      expect(props.onClose).toHaveBeenCalledTimes(1);
    });

    it('refuses a branch the repository already has in the project', async () => {
      const props = await pickWidgets();
      await typeBranch('feature-a');

      // The wording is `addBranchBlocker`'s (repoBranches.test.ts).
      expect(errorText()).toContain("'feature-a'");
      expect(submitButton().disabled).toBe(true);

      await typeBranch('feature-a2');
      expect(errorText()).toBeNull();
      expect(submitButton().disabled).toBe(false);
      expect(props.onBranchAdded).not.toHaveBeenCalled();
    });

    it('goes back to attaching the repository under a subpath the project lacks', async () => {
      commands.validateSubpath.mockResolvedValue(true);
      const props = await pickWidgets();
      expect(title()).toBe('Add Branch');

      await typeSubpath('packages/app');

      expect(title()).toBe('Add Repository');
      expect(hint()).toBeNull();
      expect(branchBadge()).toBe('Optional');
      expect(addButton().disabled).toBe(false);
      expect(props.onBranchAdded).not.toHaveBeenCalled();
    });

    it('opens on the repo a branch card asked to add a branch of', async () => {
      await open(
        { ...project, initialRepo: { nameWithOwner: 'acme/widgets' } },
        // The chips give way to the selected repo.
        { chipCount: 0 }
      );

      expect(title()).toBe('Add Branch');
      expect(dialog().querySelector('.repo-name')?.textContent).toBe('acme/widgets');
      expect(commands.checkMonorepoModules).toHaveBeenCalledWith('acme/widgets');
      // The picker mounts for the preselected repo, as it does for a picked one.
      await branchInput();
    });

    it("opens on the next card's repo after a close, and on none from the top bar", async () => {
      const gadgets: ProjectRepo = {
        ...widgets,
        id: 'row-gadgets',
        githubRepo: 'acme/gadgets',
        subpath: 'packages/app',
        isPrimary: false,
      };
      const props = await open(
        {
          attachedRepos: [widgets, gadgets],
          branches: [featureA],
          initialRepo: { nameWithOwner: 'acme/widgets' },
        },
        { chipCount: 0 }
      );
      expect(dialog().querySelector('.repo-name')?.textContent).toBe('acme/widgets');

      props.open = false;
      flushSync();
      await settle();
      await vi.waitFor(() =>
        expect(document.querySelector('[data-slot="dialog-content"]')).toBeNull()
      );

      props.initialRepo = { nameWithOwner: 'acme/gadgets', subpath: 'packages/app' };
      props.open = true;
      flushSync();
      await settle();

      await vi.waitFor(() =>
        expect(dialog().querySelector('.repo-name')?.textContent).toBe('acme/gadgets')
      );
      expect(title()).toBe('Add Branch');
      expect(hint()).toBe(
        'This project already has acme/gadgets/packages/app. This adds a branch of it, in its own worktree.'
      );
      // The form that took the selection is the mounted one: its picker comes up.
      await branchInput();

      props.open = false;
      flushSync();
      await settle();
      await vi.waitFor(() =>
        expect(document.querySelector('[data-slot="dialog-content"]')).toBeNull()
      );

      props.initialRepo = null;
      props.open = true;
      flushSync();
      await settle();

      await vi.waitFor(() => expect(chips()).toHaveLength(recents.length));
      expect(title()).toBe('Add Repository');
      expect(dialog().querySelector('.repo-name')).toBeNull();
    });

    // A card's "New Branch on Top…": the dialog opens on the card's
    // repository with the card's branch as the base. The form has no base
    // field, so the base is said under the form and sent with the branch.
    describe('opened for a new branch on top of a project branch', () => {
      const onFeatureA = {
        ...project,
        initialRepo: { nameWithOwner: 'acme/widgets' },
        stackOn: { projectRepoId: widgets.id, branchName: 'feature-a', base: 'feature-a' },
      };

      it('opens on the repo with the parent as the base, and sends it', async () => {
        const props = await open(onFeatureA, { chipCount: 0 });

        expect(title()).toBe('New Branch on Top');
        expect(dialog().querySelector('.repo-name')?.textContent).toBe('acme/widgets');
        expect(hint()).toBe(
          "Stacked on 'feature-a': the branch starts from origin/feature-a, in its own worktree, and its diff and pull request are read against it."
        );
        expect(branchBadge()).toBe('Required');
        expect(submitButton().disabled).toBe(true);

        await typeBranch('feature-b');
        expect(submitButton().textContent?.trim()).toBe('Add Branch');
        submitButton().click();

        await vi.waitFor(() => expect(props.onBranchAdded).toHaveBeenCalledTimes(1));
        const [repo, selection] = props.onBranchAdded.mock.calls[0];
        expect(repo.id).toBe(widgets.id);
        expect(selection).toMatchObject({
          nameWithOwner: 'acme/widgets',
          branchName: 'feature-b',
          // Not the repository's default branch, which the form looked up.
          defaultBranch: 'feature-a',
        });
        expect(commands.detectDefaultBranch).toHaveBeenCalledWith('acme/widgets');
        expect(props.onAdded).not.toHaveBeenCalled();
      });

      it("sends a de-duplicated parent's name on origin, and names both", async () => {
        const props = await open(
          {
            ...onFeatureA,
            stackOn: { projectRepoId: widgets.id, branchName: 'feature-x-2', base: 'feature-x' },
          },
          { chipCount: 0 }
        );

        expect(hint()).toBe(
          "Stacked on 'feature-x-2' (feature-x on origin): the branch starts from origin/feature-x, in its own worktree, and its diff and pull request are read against it."
        );
        await typeBranch('feature-y');
        submitButton().click();

        await vi.waitFor(() => expect(props.onBranchAdded).toHaveBeenCalledTimes(1));
        expect(props.onBranchAdded.mock.calls[0][1].defaultBranch).toBe('feature-x');
      });

      it('still refuses a branch the repository already has in the project', async () => {
        const props = await open(onFeatureA, { chipCount: 0 });
        await typeBranch('feature-a');

        expect(errorText()).toBe(
          "This project already has the branch 'feature-a' of acme/widgets."
        );
        expect(submitButton().disabled).toBe(true);
        expect(props.onBranchAdded).not.toHaveBeenCalled();
      });

      it('keeps the base GitHub has for a pull request, and says so', async () => {
        commands.getPrForRepo.mockResolvedValue({
          number: 9,
          title: 'Sprockets',
          body: '',
          author: 'someone',
          baseRef: 'main',
          headRef: 'feature-c',
          headRepo: 'acme/widgets',
          draft: false,
          updatedAt: '2026-01-01T00:00:00Z',
        });
        const props = await open(
          { ...onFeatureA, initialRepo: { nameWithOwner: 'acme/widgets', prNumber: 9 } },
          { chipCount: 0 }
        );

        await vi.waitFor(() =>
          expect(hint()).toBe(
            "Pull request #9 targets main, so it is added on main and not on top of 'feature-a'."
          )
        );
        // The title follows the base the branch gets. It read "New Branch
        // on Top" over a line that said the branch is not on top.
        expect(title()).toBe('Add Branch');
        await vi.waitFor(() => expect(submitButton().disabled).toBe(false));
        submitButton().click();

        await vi.waitFor(() => expect(props.onBranchAdded).toHaveBeenCalledTimes(1));
        expect(props.onBranchAdded.mock.calls[0][1]).toMatchObject({
          branchName: 'feature-c',
          prNumber: 9,
          defaultBranch: 'main',
        });
      });

      it('is still titled New Branch on Top for a pull request that targets the parent', async () => {
        commands.getPrForRepo.mockResolvedValue({
          number: 9,
          title: 'Sprockets',
          body: '',
          author: 'someone',
          baseRef: 'feature-a',
          headRef: 'feature-c',
          headRepo: 'acme/widgets',
          draft: false,
          updatedAt: '2026-01-01T00:00:00Z',
        });
        await open(
          { ...onFeatureA, initialRepo: { nameWithOwner: 'acme/widgets', prNumber: 9 } },
          { chipCount: 0 }
        );

        await vi.waitFor(() =>
          expect(hint()).toBe("Pull request #9 targets feature-a, so it is stacked on 'feature-a'.")
        );
        expect(title()).toBe('New Branch on Top');
      });

      it('drops the base when the form leaves the repo row the parent is on', async () => {
        commands.validateSubpath.mockResolvedValue(true);
        const props = await open(onFeatureA, { chipCount: 0 });
        expect(title()).toBe('New Branch on Top');

        await typeSubpath('packages/app');

        expect(title()).toBe('Add Repository');
        expect(hint()).toBeNull();
        addButton().click();

        await vi.waitFor(() => expect(props.onAdded).toHaveBeenCalledTimes(1));
        expect(props.onAdded.mock.calls[0][0]).toMatchObject({
          nameWithOwner: 'acme/widgets',
          subpath: 'packages/app',
          defaultBranch: 'main',
        });
        expect(props.onBranchAdded).not.toHaveBeenCalled();
      });

      it('opens as a plain Add Branch when the next card asks for one', async () => {
        const props = await open(onFeatureA, { chipCount: 0 });
        expect(title()).toBe('New Branch on Top');

        props.open = false;
        flushSync();
        await settle();
        await vi.waitFor(() =>
          expect(document.querySelector('[data-slot="dialog-content"]')).toBeNull()
        );

        props.stackOn = null;
        props.open = true;
        flushSync();
        await settle();

        await vi.waitFor(() => expect(title()).toBe('Add Branch'));
        await typeBranch('feature-b');
        submitButton().click();
        await vi.waitFor(() => expect(props.onBranchAdded).toHaveBeenCalledTimes(1));
        expect(props.onBranchAdded.mock.calls[0][1].defaultBranch).toBe('main');
      });
    });

    describe('in a remote project, whose workspace has one checkout per repository', () => {
      it('refuses the repo, and says why', async () => {
        const props = await open(
          { ...project, canAddBranch: false, initialRepo: { nameWithOwner: 'acme/widgets' } },
          { chipCount: 0 }
        );

        expect(title()).toBe('Add Repository');
        expect(hint()).toBeNull();
        addButton().click();

        await vi.waitFor(() =>
          expect(errorText()).toContain('This repo + subpath is already in the project.')
        );
        expect(errorText()).toContain('one checkout per repository');
        expect(props.onAdded).not.toHaveBeenCalled();
        expect(props.onBranchAdded).not.toHaveBeenCalled();
        expect(props.onClose).not.toHaveBeenCalled();
      });
    });
  });
});
