import { describe, expect, it } from 'vitest';
import { parallelUnavailableReason, type ParallelSessionProvider } from './parallelSession';

const providers: ParallelSessionProvider[] = [
  { id: 'claude', label: 'Claude Code', supportsIndependentSessions: true },
  { id: 'codex', label: 'Codex', supportsIndependentSessions: true },
  { id: 'amp', label: 'Amp', supportsIndependentSessions: false },
  // A provider list from a backend that predates the flag.
  { id: 'legacy', label: 'Legacy' },
];

const base = { remote: false, providerId: 'claude', providers, providersLoaded: true };

describe('parallelUnavailableReason', () => {
  it('is null for a local branch and an agent that can work in a second directory', () => {
    expect(parallelUnavailableReason(base)).toBeNull();
    expect(parallelUnavailableReason({ ...base, providerId: 'codex' })).toBeNull();
  });

  it('names the agent that cannot', () => {
    expect(parallelUnavailableReason({ ...base, providerId: 'amp' })).toBe(
      'Not available with Amp.'
    );
    expect(parallelUnavailableReason({ ...base, providerId: 'legacy' })).toBe(
      'Not available with Legacy.'
    );
  });

  it('falls back to the id of an agent that is not in the list', () => {
    expect(parallelUnavailableReason({ ...base, providerId: 'mystery' })).toBe(
      'Not available with mystery.'
    );
  });

  it('says so for a remote branch, ahead of anything about the agent', () => {
    expect(parallelUnavailableReason({ ...base, remote: true })).toBe(
      'Not available on a remote branch.'
    );
    expect(parallelUnavailableReason({ ...base, remote: true, providerId: 'amp' })).toBe(
      'Not available on a remote branch.'
    );
    expect(
      parallelUnavailableReason({ ...base, remote: true, providers: [], providersLoaded: false })
    ).toBe('Not available on a remote branch.');
  });

  it('waits for the agent list before judging the agent', () => {
    expect(parallelUnavailableReason({ ...base, providers: [], providersLoaded: false })).toBe(
      'Looking for installed agents…'
    );
  });

  it('says so when no agent is installed, or none is selected', () => {
    expect(parallelUnavailableReason({ ...base, providers: [], providerId: null })).toBe(
      'Not available: no installed agent was found.'
    );
    expect(parallelUnavailableReason({ ...base, providerId: null })).toBe(
      'Not available: no installed agent was found.'
    );
  });
});
