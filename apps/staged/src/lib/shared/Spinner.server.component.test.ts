// @vitest-environment node
/**
 * The Spinner rendered with svelte/server, where there is no browser: no
 * document, no observers, and a `navigator` that is whatever the runtime
 * left there. Node provides one with no `vendor`. Several components are
 * tested this way with a Spinner inside them (UpdateSettings, for one), so
 * the Spinner has to render there on its own account, with the plain stroke
 * and paused, as it is before anything has been measured.
 */
import { afterEach, describe, expect, it, vi } from 'vitest';
import { render } from 'svelte/server';
import Spinner from './Spinner.svelte';

function renderSpinner(props: { size?: number; icon?: 'loader' | 'refresh'; class?: string } = {}) {
  return render(Spinner, { props }).body;
}

/** The opening tag of the first element carrying `className`. */
function tag(html: string, className: string): string {
  const match = new RegExp(`<[a-z]+\\b[^>]*\\bclass="[^"]*\\b${className}\\b[^"]*"[^>]*>`).exec(
    html
  );
  if (!match) throw new Error(`no element with class ${className}`);
  return match[0];
}

const count = (html: string, needle: string) => html.split(needle).length - 1;

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('Spinner rendered on the server', () => {
  it('has no document or observers to lean on', () => {
    expect(typeof document).toBe('undefined');
    expect(typeof IntersectionObserver).toBe('undefined');
    expect(typeof ResizeObserver).toBe('undefined');
  });

  describe.each([
    ['with the navigator the runtime provides', () => {}],
    ['with a navigator that names no vendor', () => vi.stubGlobal('navigator', {})],
    ['with a navigator whose vendor is not text', () => vi.stubGlobal('navigator', { vendor: 1 })],
    ['with no navigator at all', () => vi.stubGlobal('navigator', undefined)],
  ])('%s', (_name, arrange) => {
    it('renders the plain stroke, with no soft edges', () => {
      arrange();
      const html = renderSpinner({ size: 12 });
      expect(count(html, 'spinner-plain')).toBe(1);
      expect(html).toContain('d="M21 12a9 9 0 1 1-6.219-8.56"');
      expect(html).not.toContain('spinner-soft');
      expect(html).not.toContain('--spinner-unit');
    });

    it('renders paused, at the size it was asked for', () => {
      arrange();
      const html = renderSpinner({ size: 12, class: 'text-muted' });
      expect(tag(html, 'spinner-rotor')).not.toContain('spinning');
      for (const svg of ['spinner-box', 'spinner-svg']) {
        expect(tag(html, svg)).toContain('width="12"');
        expect(tag(html, svg)).toContain('height="12"');
      }
      expect(tag(html, 'spinner')).toContain('aria-hidden="true"');
      expect(tag(html, 'spinner')).toContain('text-muted');
    });

    it('renders both paths of the refresh icon', () => {
      arrange();
      expect(count(renderSpinner({ icon: 'refresh' }), 'spinner-plain')).toBe(2);
    });
  });

  // Nothing but the engine check is consulted while the component is set up:
  // the viewport and the laid-out size are only watched once it is mounted.
  it('renders the soft edges for an Apple vendor, sized for `size`, without measuring', () => {
    vi.stubGlobal('navigator', { vendor: 'Apple Computer, Inc.' });
    const html = renderSpinner({ size: 12 });
    expect(tag(html, 'spinner-soft')).toContain('--spinner-unit: 4');
    expect(count(html, 'stroke-opacity=')).toBe(6);
    expect(count(html, 'spinner-plain')).toBe(1);
    expect(tag(html, 'spinner-rotor')).not.toContain('spinning');
  });
});
