import { describe, expect, it } from 'vitest';
import type { IndependentPhase, SessionStatus } from '../types';
import { canRetryIntegration } from './independentPhase';

describe('canRetryIntegration', () => {
  const session = (status: SessionStatus, independentPhase: IndependentPhase | null) => ({
    status,
    independentPhase,
  });

  it('is offered on a session that ended before its commits landed', () => {
    // The statuses the backend puts back on the queue (`queue_for_integration`).
    for (const status of ['error', 'cancelled', 'paused'] satisfies SessionStatus[]) {
      for (const phase of ['awaiting_integration', 'integrating'] satisfies IndependentPhase[]) {
        expect(canRetryIntegration(session(status, phase)), `${status} ${phase}`).toBe(true);
      }
    }
  });

  it('is not offered while the landing is queued, running or out of reach', () => {
    for (const status of ['queued', 'running', 'disconnected'] satisfies SessionStatus[]) {
      expect(canRetryIntegration(session(status, 'integrating')), status).toBe(false);
      expect(canRetryIntegration(session(status, 'awaiting_integration')), status).toBe(false);
    }
  });

  it('is not offered on a completed session, which the backend refuses', () => {
    expect(canRetryIntegration(session('completed', 'integrating'))).toBe(false);
  });

  it('is not offered on a session in any other phase, or with none', () => {
    for (const phase of [
      'implementing',
      'integrated',
      null,
    ] satisfies (IndependentPhase | null)[]) {
      expect(canRetryIntegration(session('error', phase)), String(phase)).toBe(false);
      expect(canRetryIntegration(session('cancelled', phase)), String(phase)).toBe(false);
    }
  });
});
