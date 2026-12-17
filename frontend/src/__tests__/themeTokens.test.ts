import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';

// The stylesheet under test is read from disk: vitest runs with the CSS
// pipeline disabled, so a `?raw` import would come back empty. The
// runner's cwd is this package's root (see package.json test script);
// the nested candidate covers a run launched from the repository root.
const cssPath = [
  join(process.cwd(), 'src/index.css'),
  join(process.cwd(), 'frontend/src/index.css'),
].find(existsSync);
if (!cssPath) throw new Error('src/index.css not found from the test cwd');
const css = readFileSync(cssPath, 'utf8');

/**
 * The theme tokens of `index.css` are the contract the dark theme stands
 * on: every surface and text colour of the console resolves to one of
 * them, in light and in dark. When a token pair falls below the WCAG AA
 * contrast for normal text (4.5:1), headings and body copy become
 * illegible on the theme — the exact failure of HSP-515, where the page
 * background went dark but `text-gray-900` titles stayed near-black.
 *
 * These tests parse the shipped stylesheet (not a copy of its values),
 * so a token edited to an illegible value in either theme fails here.
 */

const tokensOf = (selector: string): Map<string, string> => {
  const block = css.match(new RegExp(`${selector}\\s*\\{([^}]*)\\}`));
  if (!block) throw new Error(`token block ${selector} not found in index.css`);
  const tokens = new Map<string, string>();
  for (const declaration of block[1].split(';')) {
    const match = declaration.match(
      /^\s*(--hodei-[\w-]+)\s*:\s*(#[0-9a-fA-F]{6})\s*$/
    );
    if (match) tokens.set(match[1], match[2].toLowerCase());
  }
  return tokens;
};

const luminance = (hex: string): number => {
  const channels = [0, 2, 4].map(offset => {
    const value = parseInt(hex.slice(1 + offset, 3 + offset), 16) / 255;
    return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2];
};

const contrast = (foreground: string, background: string): number => {
  const [hi, lo] = [luminance(foreground), luminance(background)].sort(
    (a, b) => b - a
  );
  return (hi + 0.05) / (lo + 0.05);
};

const REQUIRED_TOKENS = [
  '--hodei-canvas',
  '--hodei-surface',
  '--hodei-surface-muted',
  '--hodei-border',
  '--hodei-text',
  '--hodei-text-muted',
  '--hodei-text-faint',
  '--hodei-link',
  '--hodei-action',
  '--hodei-action-hover',
  '--hodei-action-foreground',
  '--hodei-danger',
  '--hodei-danger-surface',
  '--hodei-danger-border',
  '--hodei-danger-text',
  '--hodei-warning-surface',
  '--hodei-warning-border',
  '--hodei-warning-text',
  '--hodei-success-text',
] as const;

describe.each([
  ['light', ':root'],
  ['dark', '.dark'],
])('theme tokens (%s)', (_theme, selector) => {
  const tokens = tokensOf(selector);

  it('defines every semantic token', () => {
    for (const token of REQUIRED_TOKENS) {
      expect(
        tokens.get(token),
        `${token} missing from ${selector}`
      ).toBeTruthy();
    }
  });

  it.each([
    ['--hodei-text', '--hodei-canvas'],
    ['--hodei-text', '--hodei-surface'],
    ['--hodei-text-muted', '--hodei-canvas'],
    ['--hodei-text-muted', '--hodei-surface'],
    ['--hodei-text-muted', '--hodei-surface-muted'],
    ['--hodei-text-faint', '--hodei-canvas'],
    ['--hodei-text-faint', '--hodei-surface'],
    ['--hodei-link', '--hodei-canvas'],
    ['--hodei-link', '--hodei-surface'],
    ['--hodei-action-foreground', '--hodei-action'],
    ['--hodei-action-foreground', '--hodei-action-hover'],
    ['--hodei-danger-text', '--hodei-danger-surface'],
    ['--hodei-danger-text', '--hodei-canvas'],
    ['--hodei-warning-text', '--hodei-warning-surface'],
    ['--hodei-warning-text', '--hodei-canvas'],
    ['--hodei-success-text', '--hodei-canvas'],
    ['--hodei-success-text', '--hodei-surface'],
  ])('%s on %s reaches 4.5:1', (foreground, background) => {
    const ratio = contrast(tokens.get(foreground)!, tokens.get(background)!);
    expect(
      ratio,
      `${foreground} (${tokens.get(foreground)}) on ${background} (${tokens.get(background)})`
    ).toBeGreaterThanOrEqual(4.5);
  });
});
