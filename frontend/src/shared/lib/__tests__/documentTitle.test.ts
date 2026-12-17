/**
 * The document title, declared once (HSP-549).
 *
 * The format is the contract: every screen reads `<Screen> · Hodei
 * Artifacts`, an empty screen reads the bare application name, and a
 * route that declares no name —the artifact detail, whose title
 * arrives with its data— resolves to nothing here so it is never
 * announced with an interim generic title.
 */

import { afterEach, describe, expect, it } from 'vitest';

import {
  APP_DOCUMENT_TITLE,
  applyDocumentTitleForMatches,
  documentTitleForMatches,
  formatDocumentTitle,
} from '../documentTitle';

describe('formatDocumentTitle', () => {
  it('announces the screen before the application name', () => {
    expect(formatDocumentTitle('Repositories')).toBe(
      'Repositories · Hodei Artifacts'
    );
    expect(formatDocumentTitle('Browse')).toBe('Browse · Hodei Artifacts');
  });

  it('keeps an artifact path as the screen name, verbatim', () => {
    expect(formatDocumentTitle('requests/2.32.3/requests-2.32.3.tar.gz')).toBe(
      'requests/2.32.3/requests-2.32.3.tar.gz · Hodei Artifacts'
    );
  });

  it('falls back to the bare application name for an empty screen', () => {
    expect(formatDocumentTitle('')).toBe(APP_DOCUMENT_TITLE);
    expect(formatDocumentTitle('   ')).toBe(APP_DOCUMENT_TITLE);
    expect(APP_DOCUMENT_TITLE).toBe('Hodei Artifacts');
  });

  it('trims and collapses whitespace in the declared name', () => {
    expect(formatDocumentTitle('  Account   Usage ')).toBe(
      'Account Usage · Hodei Artifacts'
    );
  });
});

describe('documentTitleForMatches', () => {
  it('resolves the deepest declared name, skipping unnamed layouts', () => {
    expect(
      documentTitleForMatches([
        { handle: undefined },
        { handle: { documentTitle: 'Repositories' } },
      ])
    ).toBe('Repositories · Hodei Artifacts');
  });

  it('reads the raw router-state shape, where the handle lives on the route', () => {
    // `router.state.matches` —what the router subscription reads— nest
    // the declaration under `route`, unlike the matches `useMatches`
    // returns. Both shapes must resolve.
    expect(
      documentTitleForMatches([
        { route: { handle: undefined } },
        { route: { handle: { documentTitle: 'Browse' } } },
      ])
    ).toBe('Browse · Hodei Artifacts');
    expect(
      documentTitleForMatches([{ route: null }, { route: {} }])
    ).toBeNull();
  });

  it('lets the leaf win over an ancestor declaration', () => {
    expect(
      documentTitleForMatches([
        { handle: { documentTitle: 'Console' } },
        { handle: { documentTitle: 'Browse' } },
      ])
    ).toBe('Browse · Hodei Artifacts');
  });

  it('falls back to an ancestor when the leaf declares no name', () => {
    expect(
      documentTitleForMatches([
        { handle: { documentTitle: 'Console' } },
        { handle: { documentTitle: undefined } },
        {},
      ])
    ).toBe('Console · Hodei Artifacts');
  });

  it('resolves redirects to their declared destination name', () => {
    // A redirect route declares the title of the screen it lands on,
    // so the document never announces a screen the address is not.
    expect(
      documentTitleForMatches([{ handle: { documentTitle: 'Browse' } }])
    ).toBe('Browse · Hodei Artifacts');
  });

  it('resolves nothing for the artifact detail route, which owns its title', () => {
    const detailMatches = [
      { handle: undefined },
      // No handle at all on the leaf: the loaded artifact names it.
      {},
    ];
    expect(documentTitleForMatches(detailMatches)).toBeNull();
  });

  it('ignores non-string and blank declarations instead of announcing them', () => {
    expect(
      documentTitleForMatches([
        { handle: { documentTitle: 42 } },
        { handle: { documentTitle: '   ' } },
        { handle: { documentTitle: null } },
        { handle: 'Repositories' },
        { handle: null },
      ])
    ).toBeNull();
  });

  it('resolves nothing when there are no matches', () => {
    expect(documentTitleForMatches([])).toBeNull();
    expect(documentTitleForMatches(null)).toBeNull();
    expect(documentTitleForMatches(undefined)).toBeNull();
  });
});

describe('applyDocumentTitleForMatches', () => {
  afterEach(() => {
    document.title = 'Hodei Artifacts';
  });

  it('writes the declared title and reports it', () => {
    expect(
      applyDocumentTitleForMatches([
        { handle: { documentTitle: 'Repositories' } },
      ])
    ).toBe(true);
    expect(document.title).toBe('Repositories · Hodei Artifacts');
  });

  it('leaves a title owned by the screen untouched', () => {
    document.title = 'requests/2.32.3/pkg.tgz · Hodei Artifacts';
    expect(applyDocumentTitleForMatches([{}, { handle: undefined }])).toBe(
      false
    );
    expect(document.title).toBe('requests/2.32.3/pkg.tgz · Hodei Artifacts');
  });
});
