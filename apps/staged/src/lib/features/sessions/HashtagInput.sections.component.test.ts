import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import type { HashtagItem } from '../../types';
import HashtagInput from './HashtagInput.svelte';

// The # dropdown's section headings. A project session's items come from
// every branch of the project. A repo with one branch heads its section with
// the repo, as before; a repo with several gets a section per branch, headed
// by the repo and the branch (items carry `sectionBranch` then).

function note(id: string, title: string, overrides: Partial<HashtagItem> = {}): HashtagItem {
  return {
    type: 'note',
    id,
    title,
    color: '--note-color',
    bgColor: '--note-bg',
    repoSlug: 'acme/widgets',
    repoSubpath: null,
    ...overrides,
  };
}

let component: ReturnType<typeof mount> | null = null;
let target: HTMLElement;

function render(items: HashtagItem[]) {
  target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(HashtagInput, { target, props: { value: '', items } });
  flushSync();
  const editor = target.querySelector<HTMLElement>('.hashtag-editor');
  if (!editor) throw new Error('editor not rendered');
  return editor;
}

/** Type `text` into the editor with the caret at its end, as a keystroke would leave it. */
function type(editor: HTMLElement, text: string) {
  editor.textContent = text;
  const textNode = editor.firstChild;
  if (!textNode) throw new Error('no text node');
  const range = document.createRange();
  range.setStart(textNode, text.length);
  range.collapse(true);
  const selection = window.getSelection();
  if (!selection) throw new Error('no selection');
  selection.removeAllRanges();
  selection.addRange(range);
  editor.dispatchEvent(new InputEvent('input', { bubbles: true }));
  flushSync();
}

/** Each section of the open dropdown: its heading's parts and its options. */
function sections() {
  return [...document.querySelectorAll<HTMLElement>('.hashtag-dropdown-section')].map(
    (section) => ({
      repo: section.querySelector<HTMLElement>('.hashtag-section-repo .repo-label')?.title ?? null,
      branch: section.querySelector('.hashtag-section-branch')?.textContent?.trim() ?? null,
      label: section.querySelector('.hashtag-section-label')?.textContent?.trim() ?? null,
      options: [...section.querySelectorAll('[role="option"]')].map((option) =>
        option.querySelector('.hashtag-item-title')?.textContent?.trim()
      ),
    })
  );
}

beforeEach(() => {
  // jsdom lays nothing out; the dropdown placement only needs a rect.
  if (!('getBoundingClientRect' in Range.prototype)) {
    Object.defineProperty(Range.prototype, 'getBoundingClientRect', {
      configurable: true,
      value: () => ({ top: 0, bottom: 0, left: 0, right: 0, width: 0, height: 0 }),
    });
  }
  // Nor does it scroll; an arrow key brings the highlighted option into view.
  if (!('scrollIntoView' in Element.prototype)) {
    Object.defineProperty(Element.prototype, 'scrollIntoView', {
      configurable: true,
      value: () => {},
    });
  }
});

afterEach(() => {
  if (component) unmount(component);
  component = null;
  target.remove();
  document.querySelectorAll('.hashtag-dropdown').forEach((el) => el.remove());
});

describe('HashtagInput dropdown sections', () => {
  it('heads a repo with one branch by the repo alone', () => {
    const editor = render([
      note('n1', 'First note', { branchName: 'feature-a' }),
      note('n2', 'Second note', { branchName: 'feature-a' }),
    ]);
    type(editor, '#');

    expect(sections()).toEqual([
      { repo: 'acme/widgets', branch: null, label: null, options: ['First note', 'Second note'] },
    ]);
  });

  it('gives each branch of a repo with several its own section, named after the branch', () => {
    const editor = render([
      { ...note('p1', 'Plan'), type: 'project-note', repoSlug: undefined },
      note('n1', 'Parser notes', { sectionBranch: 'feature-a' }),
      note('n2', 'Renderer notes', { sectionBranch: 'feature-b' }),
      note('n3', 'Parser follow-up', { sectionBranch: 'feature-a' }),
      note('n4', 'Gadget notes', { repoSlug: 'acme/gadgets' }),
    ]);
    type(editor, '#');

    expect(sections()).toEqual([
      { repo: null, branch: null, label: 'Project notes', options: ['Plan'] },
      {
        repo: 'acme/widgets',
        branch: 'feature-a',
        label: null,
        options: ['Parser notes', 'Parser follow-up'],
      },
      { repo: 'acme/widgets', branch: 'feature-b', label: null, options: ['Renderer notes'] },
      { repo: 'acme/gadgets', branch: null, label: null, options: ['Gadget notes'] },
    ]);
  });

  it('keeps the branch in the heading when the filter leaves one branch of the repo', () => {
    const editor = render([
      note('n1', 'Parser notes', { sectionBranch: 'feature-a' }),
      note('n2', 'Renderer notes', { sectionBranch: 'feature-b' }),
    ]);
    type(editor, '#render');

    expect(sections()).toEqual([
      { repo: 'acme/widgets', branch: 'feature-b', label: null, options: ['Renderer notes'] },
    ]);
  });

  it('numbers the options across branch sections in the order the arrow keys walk', () => {
    const editor = render([
      note('n1', 'Parser notes', { sectionBranch: 'feature-a' }),
      note('n2', 'Renderer notes', { sectionBranch: 'feature-b' }),
      note('n3', 'Parser follow-up', { sectionBranch: 'feature-a' }),
    ]);
    type(editor, '#');

    const titleOfActive = () => {
      const id = editor.getAttribute('aria-activedescendant');
      return id
        ? document.getElementById(id)?.querySelector('.hashtag-item-title')?.textContent?.trim()
        : null;
    };
    const arrowDown = () => {
      editor.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true })
      );
      flushSync();
    };

    expect(titleOfActive()).toBe('Parser notes');
    arrowDown();
    expect(titleOfActive()).toBe('Parser follow-up');
    arrowDown();
    expect(titleOfActive()).toBe('Renderer notes');
  });
});
