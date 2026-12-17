/**
 * The document title, declared once.
 *
 * Every screen titles the document as `<Screen> · Hodei Artifacts`:
 * the format lives here and nowhere else, so a screen announced in a
 * tab, in the history or by a screen reader always reads the same way.
 * The bare application name is the title of the document before a
 * screen has anything to say —it is the `<title>` of `index.html` and
 * the neutral title a screen with no name yet keeps.
 *
 * Routes declare their screen name in their router `handle`
 * (`handle.documentTitle`, see `src/router.tsx`); the router applies
 * the deepest declared name on every navigation. A route that declares
 * none —the artifact detail, whose name is the loaded artifact— applies
 * nothing here: its title arrives with its data (see PackageDetailView),
 * so no interim generic title ever names the wrong screen.
 */

/** The application name every document title ends with. */
export const APP_DOCUMENT_TITLE = 'Hodei Artifacts';

/** `<Screen> · Hodei Artifacts`, or the bare application name for an empty screen. */
export const formatDocumentTitle = (screenTitle: string): string => {
  const trimmed = screenTitle.trim().replace(/\s+/g, ' ');
  return trimmed.length > 0
    ? `${trimmed} · ${APP_DOCUMENT_TITLE}`
    : APP_DOCUMENT_TITLE;
};

/** The router `handle` shape that carries a screen name. */
export interface DocumentTitleHandle {
  documentTitle?: unknown;
}

/**
 * The slice of a router match this module reads. Both match shapes
 * are accepted: the ones `useMatches` returns carry `handle`
 * directly, while the raw `router.state.matches` the subscription
 * reads carry it on their `route`.
 */
export interface DocumentTitleMatch {
  handle?: unknown;
  route?: { handle?: unknown } | null;
}

/**
 * The formatted title of the deepest match that declares a screen
 * name, or `null` when no match declares one (a screen whose title is
 * owned elsewhere, or no matches at all). Non-string declarations are
 * ignored rather than announced.
 */
export const documentTitleForMatches = (
  matches: ReadonlyArray<DocumentTitleMatch> | null | undefined
): string | null => {
  if (!matches) return null;
  for (let index = matches.length - 1; index >= 0; index -= 1) {
    const match = matches[index];
    const handle: unknown = match?.handle ?? match?.route?.handle;
    if (
      handle !== null &&
      typeof handle === 'object' &&
      'documentTitle' in handle
    ) {
      const declared = (handle as DocumentTitleHandle).documentTitle;
      if (typeof declared === 'string' && declared.trim().length > 0) {
        return formatDocumentTitle(declared);
      }
    }
  }
  return null;
};

/**
 * Applies the title the matches declare, when they declare one.
 * Returns whether a title was declared; a screen that owns its title
 * (the artifact detail) is left untouched, so this never overwrites
 * the name that arrived with its data. The document is only written
 * when the title actually changes.
 */
export const applyDocumentTitleForMatches = (
  matches: ReadonlyArray<DocumentTitleMatch> | null | undefined
): boolean => {
  const title = documentTitleForMatches(matches);
  if (title === null) return false;
  if (document.title !== title) {
    document.title = title;
  }
  return true;
};
