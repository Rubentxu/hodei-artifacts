/**
 * The boot fallback speaks the language the document declares (HSP-530).
 *
 * The fallback that offers a retry when the bundle never loads used to
 * be written in Spanish inside a page declared lang="en", so every
 * screen carried a Spanish button in its DOM. The inline script now
 * renders the notice from a small en/es dictionary keyed by the
 * document language, and the recovery (reload) is unchanged. What is
 * measured here is the rendered text under each declared language.
 */

import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

// jsdom ships no types for this toolchain; only the used shape is declared.
interface BootDom {
  window: {
    document: Document;
    close: () => void;
  };
}
type BootDomCtor = new (
  html: string,
  options: { runScripts: string; url: string }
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

/** The fallback notice as the declared language renders it. */
const fallbackIn = (lang: string) => {
  const html = indexHtml.replace('<html lang="en">', `<html lang="${lang}">`);
  const dom = new BootDOM(html, {
    runScripts: 'dangerously',
    url: 'http://localhost/',
  });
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
