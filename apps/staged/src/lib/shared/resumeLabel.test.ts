import { describe, expect, it } from 'vitest';
import { resumeButtonLabel } from './resumeLabel';

describe('resumeButtonLabel', () => {
  it('promises a resume only for a session that will resume by itself', () => {
    expect(resumeButtonLabel(true)).toBe('Resume now');
  });

  it('reads Resume for a session nothing will resume', () => {
    expect(resumeButtonLabel(false)).toBe('Resume');
  });

  it('promises nothing when the answer is missing', () => {
    // A row from a backend that does not send the field, or a session the
    // pane has not loaded the row of yet.
    expect(resumeButtonLabel(undefined)).toBe('Resume');
    expect(resumeButtonLabel(null)).toBe('Resume');
  });
});
