import { beforeAll, describe, expect, it } from 'vitest';
import launchResumePlanSource from '../../../../src-tauri/src/launch_resume/plan.rs?raw';
import rateLimitSchedulerSource from '../../../../src-tauri/src/rate_limit_scheduler.rs?raw';
import restartSource from '../../../../src-tauri/src/session_commands/restart.rs?raw';
import authResumeSource from '../../../../src-tauri/src/session_runner/auth_resume.rs?raw';
import integrationPromptSource from '../../../../src-tauri/src/session_runner/integration/prompt.rs?raw';
import { RESUME_PROMPT } from '../../shared/resumePrompt';
import { RESUME_ROW_PROMPT } from './sessionRowState';
import {
  STAGED_RESUME_PROMPT_PREFIXES,
  STAGED_RESUME_PROMPTS,
  isStagedResumePrompt,
} from './stagedResumePrompts';

// The backend persists a resume prompt as a plain user row, and the live hint
// keeps it out of a session's subtitle by matching its text
// (`isStagedResumePrompt`). Nothing at runtime connects the two: the prompts
// are string constants in Rust and string constants here. These tests read
// the Rust sources as text, so rewording a prompt on one side, or adding a
// resume prompt the frontend has not heard of, fails here instead of putting
// Staged's own words in a subtitle.

/**
 * Every `const …RESUME_PROMPT: &str = "…";` in `source`, by name, with the
 * string's `\`-newline continuations joined the way rustc joins them. No
 * other escape is decoded: a value that still holds a `\` is not the string
 * rustc builds. It is returned as it stands, and a test below rejects it.
 */
function rustResumePrompts(source: string): Record<string, string> {
  const prompts: Record<string, string> = {};
  const declaration = /const (\w*RESUME_PROMPT): &str =\s*"((?:[^"\\]|\\[\s\S])*)";/g;
  for (const [, name, literal] of source.matchAll(declaration)) {
    prompts[name] = literal.replace(/\\\r?\n\s*/g, '');
  }
  return prompts;
}

describe('STAGED_RESUME_PROMPTS', () => {
  // Parsed in a hook, with every check on the result in a test of its own, so
  // that a Rust source this file cannot read fails a test that names what is
  // wrong, not the collection of the whole file.
  let backend: Record<string, string>;

  beforeAll(() => {
    backend = {
      ...rustResumePrompts(rateLimitSchedulerSource),
      ...rustResumePrompts(launchResumePlanSource),
      ...rustResumePrompts(authResumeSource),
    };
  });

  it('finds the resume prompts in the Rust sources', () => {
    expect(Object.keys(backend).sort()).toEqual([
      'AUTH_RESUME_PROMPT',
      'AUTO_RETRY_RESUME_PROMPT',
      'NETWORK_RESUME_PROMPT',
      'PROJECT_SESSION_RESUME_PROMPT',
      'PROJECT_SESSION_WAITING_RESUME_PROMPT',
      'REPO_SESSION_RESUME_PROMPT',
    ]);
  });

  it('reads each Rust literal without an escape it cannot decode', () => {
    // Any escape other than a line continuation would need decoding before
    // the word-for-word comparison below means anything.
    const undecoded = Object.keys(backend).filter((name) => backend[name].includes('\\'));
    expect(undecoded).toEqual([]);
  });

  it('matches the backend word for word, with nothing missing on either side', () => {
    expect({ ...STAGED_RESUME_PROMPTS }).toEqual(backend);
  });

  it('uses the Resume buttons’ prompt for the automatic retry', () => {
    expect(backend.AUTO_RETRY_RESUME_PROMPT).toBe(RESUME_PROMPT);
  });

  it('gives a row’s Resume button the same prompt as the chat’s', () => {
    expect(RESUME_ROW_PROMPT).toBe(RESUME_PROMPT);
  });
});

describe('STAGED_RESUME_PROMPT_PREFIXES', () => {
  // The integration prompt and the restart prompt are built per session, so
  // only the first sentence of each is a constant, and only that is compared.
  let backend: Record<string, string>;

  beforeAll(() => {
    backend = {
      ...rustResumePrompts(integrationPromptSource),
      ...rustResumePrompts(restartSource),
    };
  });

  it('finds the prompt openings in the Rust sources', () => {
    expect(Object.keys(backend).sort()).toEqual([
      'INTEGRATION_RESUME_PROMPT',
      'RESTART_RESUME_PROMPT',
    ]);
  });

  it('reads each Rust literal without an escape it cannot decode', () => {
    const undecoded = Object.keys(backend).filter((name) => backend[name].includes('\\'));
    expect(undecoded).toEqual([]);
  });

  it('matches the backend word for word, with nothing missing on either side', () => {
    expect({ ...STAGED_RESUME_PROMPT_PREFIXES }).toEqual(backend);
  });

  it('shares no name with the whole-text prompts', () => {
    const shared = Object.keys(STAGED_RESUME_PROMPT_PREFIXES).filter(
      (name) => name in STAGED_RESUME_PROMPTS
    );
    expect(shared).toEqual([]);
  });
});

describe('isStagedResumePrompt', () => {
  it('recognises a prompt built on a fixed opening, whatever follows it', () => {
    const opening = STAGED_RESUME_PROMPT_PREFIXES.INTEGRATION_RESUME_PROMPT;
    expect(isStagedResumePrompt(opening)).toBe(true);
    expect(
      isStagedResumePrompt(
        `${opening} You have been working in a private worktree.\n\n` +
          'Branch worktree (integrate here):  /projects/p/widget\n\n' +
          'The user sent this while you were waiting to land. Take it into account:\n\n' +
          'also update the docs\n'
      )
    ).toBe(true);
  });

  it('recognises the prompt of a session continued after it landed', () => {
    const opening = STAGED_RESUME_PROMPT_PREFIXES.RESTART_RESUME_PROMPT;
    expect(isStagedResumePrompt(opening)).toBe(true);
    expect(
      isStagedResumePrompt(
        `${opening} Your private worktree was removed when they landed and has been created ` +
          'again for this turn.\n\nThe user sent this to continue the session:\n\nrename the flag\n'
      )
    ).toBe(true);
    expect(isStagedResumePrompt('Your commits have landed on the branch, and so have mine')).toBe(
      false
    );
  });

  it('does not match a reply that only starts with the same words', () => {
    expect(
      isStagedResumePrompt('Your implementation is ready to land on the branch.txt, is it not?')
    ).toBe(false);
    expect(isStagedResumePrompt('Your implementation is ready')).toBe(false);
  });

  it('recognises each resume prompt', () => {
    for (const prompt of Object.values(STAGED_RESUME_PROMPTS)) {
      expect(isStagedResumePrompt(prompt)).toBe(true);
    }
  });

  it('ignores surrounding and repeated whitespace', () => {
    expect(isStagedResumePrompt('  Continue where\nyou left off.\n')).toBe(true);
  });

  it('does not match a reply that only starts like one', () => {
    expect(isStagedResumePrompt('Continue where you left off, but skip the tests')).toBe(false);
    expect(isStagedResumePrompt('Continue')).toBe(false);
  });
});
