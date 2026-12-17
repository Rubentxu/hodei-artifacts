/**
 * Redirects for retired legacy addresses.
 *
 * These addresses used to mount their own screens —a second, complete
 * search over the catalog browser, and a notice-only repository stub
 * in another language. There is one search surface and one catalog
 * now, so the legacy addresses land on it instead of keeping a
 * duplicate alive that would drift from the real one.
 */

import { Navigate, useLocation, useParams } from 'react-router-dom';

/**
 * Query parameters of the canonical browse (`/console/browse`).
 *
 * The legacy search address carried the same filter names the
 * browser reads —repository, package, version, text, format,
 * digest, tag— plus the browser's own aliases and paging, so a
 * bookmarked legacy search lands on the canonical page with its
 * search intact instead of being silently emptied.
 */
const BROWSE_QUERY_PARAMS = [
  'repository',
  'package',
  'version',
  'text',
  'format',
  'digest',
  'tag',
  'attribute',
  'offset',
  'q',
  'query',
] as const;

/** The legacy `/search` address: a redirect to the canonical browser. */
export const LegacySearchRedirect = () => {
  const location = useLocation();
  const params = new URLSearchParams();
  for (const [key, value] of new URLSearchParams(location.search)) {
    if (
      (BROWSE_QUERY_PARAMS as readonly string[]).includes(key) &&
      value !== ''
    ) {
      params.append(key, value);
    }
  }
  const search = params.toString();
  return (
    <Navigate
      to={search ? `/console/browse?${search}` : '/console/browse'}
      replace
    />
  );
};

/**
 * The legacy repository address: a redirect to the catalog browser
 * scoped to the requested repository, which is the surface where
 * the repositories of the account really live.
 */
export const LegacyRepositoryRedirect = () => {
  const { id } = useParams<{ id: string }>();
  if (!id) {
    return <Navigate to="/console/browse" replace />;
  }
  const params = new URLSearchParams({ repository: id });
  return <Navigate to={`/console/browse?${params.toString()}`} replace />;
};
