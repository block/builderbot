import { describe, expect, it } from 'vitest';

import noteSource from '../../../../src-tauri/src/session_runner/integration/tests/kept_work_note.txt?raw';
import { renderMarkdown } from './renderMarkdown';

/**
 * The note the backend writes in a session's transcript about work it kept
 * (`session_runner/integration/settle.rs`, `note_kept_work`), for files with
 * names Markdown reads as markup. The backend's test
 * `the_note_for_set_aside_files_is_written_for_markdown_and_the_row_is_not`
 * holds its output to this file, and the chat pane renders it with
 * `renderMarkdown`.
 */
const note = noteSource.trimEnd();

const COMMIT = '1'.repeat(40);

function decoded(html: string): string {
  return html
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'")
    .replace(/&amp;/g, '&');
}

const BLOCK = /<pre><code>([\s\S]*?)<\/code><\/pre>/g;

function codeBlocks(html: string): string[] {
  return [...html.matchAll(BLOCK)].map((match) => decoded(match[1]));
}

function codeSpans(html: string): string[] {
  return [...html.replace(BLOCK, '').matchAll(/<code>([\s\S]*?)<\/code>/g)].map((match) =>
    decoded(match[1])
  );
}

describe('the note about kept work, as the chat pane renders it', () => {
  const html = renderMarkdown(note);

  it('shows every file name as it is', () => {
    expect(codeSpans(html)).toEqual([
      '_gone_.txt',
      'docs/*starred*.md',
      '"new\\nline.txt"',
      'src/__init__.py',
      'we`ird ``` name.txt',
      '_gone_.txt',
    ]);
    expect(html).not.toMatch(/<(strong|em|a|del)\b/);
  });

  it('shows each command whole, in a block of its own', () => {
    expect(codeBlocks(html)).toEqual([
      `git --literal-pathspecs restore --source=${COMMIT} --worktree -- 'docs/*starred*.md' src/__init__.py\n`,
      `git --literal-pathspecs restore --source='${COMMIT}^3' --worktree -- 'new\nline.txt' 'we\`ird \`\`\` name.txt'\n`,
    ]);
  });

  it('leaves nothing but its own words outside them', () => {
    const words = decoded(html.replace(BLOCK, '').replace(/<code>[\s\S]*?<\/code>/g, '…'))
      .replace(/<\/?p>/g, '')
      .replace(/\s+/g, ' ')
      .trim();

    expect(words).toBe(
      'A note from Staged, not from the agent, about work it kept while landing this ' +
        "session's commits. What was uncommitted in the branch worktree and was not there " +
        'before the integration (…, …, …, …, …) was taken out of it and is kept in the commit ' +
        `${COMMIT}, under refs/staged/kept/session-1/. To put the files back as they were, ` +
        'over what is at those paths now, run at the top of the branch worktree: and, for ' +
        'the files git did not track, Not on disk then, so the commit has no file for them: ' +
        "…. That commit's first parent is where the branch was. Staged keeps a commit under " +
        'refs/staged/kept/ until 30 days after its session has landed or been deleted.'
    );
  });

  it('would not, written as the row has it', () => {
    // The names as they are and the command between backticks: what the
    // note was before it was written for Markdown.
    const plain = renderMarkdown(
      "(src/__init__.py, we`ird.txt) run: `git restore -- src/__init__.py 'we`ird.txt'`."
    );

    expect(plain).toContain('<strong>init</strong>');
    expect(codeSpans(plain)).not.toContain("git restore -- src/__init__.py 'we`ird.txt'");
  });
});
