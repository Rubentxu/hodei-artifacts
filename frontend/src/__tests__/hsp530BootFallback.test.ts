/**
 * The boot fallback speaks the language the document declares (HSP-530),
 * and leaves the DOM once the console mounts (HSP-548).
 *
 * The fallback that offers a retry when the bundle never loads used to
 * be written in Spanish inside a page declared lang="en", so every
 * screen carried a Spanish button in its DOM. The inline script now
 * renders the notice from a small en/es dictionary keyed by the
 * document language, and the recovery (reload) is unchanged. What is
 * measured here is the rendered text under each declared language.
 *
 * The notice also used to stay in the DOM of every screen after a
 * successful boot — hidden, but still a second H1 in each page's
 * heading inventory. Mounting into #root now unmounts it; a boot that
 * never mounts keeps the notice present and visible, as before.
 */

import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it, vi } from 'vitest';

// jsdom ships no types for this toolchain; only the used shape is declared.
interface BootWindow {
  document: Document;
  close: () => void;
  setTimeout: (
    handler: (...args: unknown[]) => void,
    timeout?: number,
    ...args: unknown[]
  ) => unknown;
}
interface BootDom {
  window: BootWindow;
}
type BootDomCtor = new (
  html: string,
  options: {
    runScripts: string;
    url: string;
    beforeParse?: (window: BootWindow) => void;
  }
) => BootDom;

// @ts-expect-error -- jsdom ships no types for this toolchain; the shape used is declared above.
import { JSDOM } from 'jsdom';

const BootDOM = JSDOM as unknown as BootDomCtor;

// Under the jsdom environment import.meta.url is not a file URL, so the
// entry document is located from the working directory the runner
// started in (the frontend root, per package.json).
const indexPath = [
  resolve(process.cwd(), 'index.html'),
  resolve(process.cwd(), 'frontend/index.html'),
].find(candidate => existsSync(candidate));
if (!indexPath) {
  throw new Error('index.html not found from the test working directory');
}
const indexHtml = readFileSync(indexPath, 'utf8');

/**
 * Load the entry document under a declared language. With
 * `accelerateWatchdog` the 8s failure watchdog fires on the next tick
 * instead of keeping the test waiting on wall-clock time.
 */
const loadDom = (lang: string, accelerateWatchdog = false) => {
  const html = indexHtml.replace('<html lang="en">', `<html lang="${lang}">`);
  return new BootDOM(html, {
    runScripts: 'dangerously',
    url: 'http://localhost/',
    ...(accelerateWatchdog
      ? {
          beforeParse(window: BootWindow) {
            const scheduled = window.setTimeout.bind(window);
            window.setTimeout = (handler, _timeout, ...args) =>
              scheduled(handler, 0, ...args);
          },
        }
      : {}),
  });
};

/** The fallback notice as the declared language renders it. */
const fallbackIn = (lang: string) => {
  const dom = loadDom(lang);
  const { document } = dom.window;
  const notice = document.getElementById('hodei-boot-fallback');
  const heading = notice?.querySelector('h1')?.textContent ?? '';
  const button = notice?.querySelector('button');
  const rendered = {
    heading,
    button: button?.textContent?.trim() ?? '',
    reload: button?.getAttribute('onclick') ?? '',
    text: notice?.textContent ?? '',
  };
  dom.window.close();
  return rendered;
};

describe('the boot fallback language', () => {
  it('renders in English under lang="en", with the reload recovery intact', () => {
    const fallback = fallbackIn('en');
    expect(fallback.heading).toBe('The console could not be loaded');
    expect(fallback.button).toBe('Retry');
    expect(fallback.text).not.toContain('Reintentar');
    expect(fallback.reload).toContain('reload');
  });

  it('renders in Spanish under lang="es"', () => {
    const fallback = fallbackIn('es');
    expect(fallback.heading).toBe('La consola no se pudo cargar');
    expect(fallback.button).toBe('Reintentar');
    expect(fallback.reload).toContain('reload');
  });
});

describe('the boot fallback lifecycle', () => {
  it('unmounts the fallback once the console mounts into #root', async () => {
    const dom = loadDom('en');
    const { document } = dom.window;
    try {
      expect(document.getElementById('hodei-boot-fallback')).not.toBeNull();

      // Simulate the first React commit into #root.
      document
        .getElementById('root')
        ?.appendChild(document.createElement('div'));

      await vi.waitFor(() => {
        expect(document.getElementById('hodei-boot-fallback')).toBeNull();
      });
      expect(document.querySelector('#hodei-boot-fallback h1')).toBeNull();
      expect(document.querySelectorAll('h1')).toHaveLength(0);
    } finally {
      dom.window.close();
    }
  });

  it('keeps the notice present and visible when the console never mounts', async () => {
    const dom = loadDom('en', true);
    const { document } = dom.window;
    try {
      await vi.waitFor(() => {
        const notice = document.getElementById('hodei-boot-fallback');
        expect(notice).not.toBeNull();
        expect(notice?.hidden).toBe(false);
      });

      const notice = document.getElementById('hodei-boot-fallback');
      expect(notice?.querySelector('h1')?.textContent).toBe(
        'The console could not be loaded'
      );
      expect(notice?.querySelector('button')?.textContent?.trim()).toBe(
        'Retry'
      );
      expect(
        notice?.querySelector('button')?.getAttribute('onclick') ?? ''
      ).toContain('reload');
    } finally {
      dom.window.close();
    }
  });

  it('unmounts the fallback on a late mount, after the watchdog revealed it', async () => {
    const dom = loadDom('en', true);
    const { document } = dom.window;
    try {
      await vi.waitFor(() => {
        expect(document.getElementById('hodei-boot-fallback')?.hidden).toBe(
          false
        );
      });

      document
        .getElementById('root')
        ?.appendChild(document.createElement('div'));

      await vi.waitFor(() => {
        expect(document.getElementById('hodei-boot-fallback')).toBeNull();
      });
    } finally {
      dom.window.close();
    }
  });
});
