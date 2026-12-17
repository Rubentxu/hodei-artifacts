/**
 * The console of the catalog: the detail of an asset.
 *
 * The path of the asset arrives with the slashes inside it, because the
 * path is what names the content inside the repository.
 */

import { Link, useLocation, useParams } from 'react-router-dom';

import { PageHeader } from '@/components/layout/PageHeader';
import { PackageDetailView } from '@/features/console/components/PackageDetailView';
import { decodePackageRouteParams } from '@/features/console/lib/packageReference';

// Only a query is carried in history state; the return destination stays fixed.
const browseSearchOf = (state: unknown): string => {
  if (!state || typeof state !== 'object' || !('browseSearch' in state)) {
    return '';
  }
  const { browseSearch } = state;
  return typeof browseSearch === 'string' &&
    browseSearch.startsWith('?') &&
    !browseSearch.includes('#')
    ? browseSearch
    : '';
};

const ConsolePackagePage = () => {
  const { pathname, state } = useLocation();
  const { repository: paramRepo = '', '*': paramPath = '' } = useParams();
  const { repository, path } = decodePackageRouteParams(
    pathname,
    paramRepo,
    paramPath
  );

  // The H1 names the artifact from the route itself: the decoded
  // path is available while loading, on failure and once loaded, so
  // the heading never announces a generic asset. The heading outline
  // is unchanged —this page H1 above the detail view's own H2.
  const heading = path.trim() || repository.trim() || 'Asset';

  return (
    <div className="p-6">
      <PageHeader
        title={heading}
        subtitle={
          <Link
            to={{ pathname: '/console/browse', search: browseSearchOf(state) }}
            className="text-[var(--hodei-link)] hover:underline"
          >
            Back to the browser
          </Link>
        }
      />
      <PackageDetailView repository={repository} path={path} />
    </div>
  );
};

export default ConsolePackagePage;
