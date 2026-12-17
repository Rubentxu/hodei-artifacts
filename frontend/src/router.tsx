import {
  createBrowserRouter,
  Link,
  Navigate,
  type RouteObject,
} from 'react-router-dom';

// Import from index files for consistency
import { Login } from '@/pages/Login';
import { Dashboard } from '@/pages/Dashboard';
import { NotFound } from '@/pages/NotFound';
import { ProfilePage } from '@/pages/profile';
import { TokensPage } from '@/pages/settings/tokens';
import { CapabilityRequired } from '@/features/console/components/CapabilityRequired';
import {
  LegacyRepositoryRedirect,
  LegacySearchRedirect,
} from '@/shared/components/LegacyRedirects';
import { AdminPage, UsersPage } from '@/pages/admin';
import { PoliciesPage } from '@/pages/settings/policies';
import ConsoleRepositoriesPage from '@/pages/console/ConsoleRepositoriesPage';
import ConsoleBrowsePage from '@/pages/console/ConsoleBrowsePage';
import ConsolePackagePage from '@/pages/console/ConsolePackagePage';
import ConsoleAccountUsagePage from '@/pages/console/ConsoleAccountUsagePage';
import ConsoleActivityPage from '@/pages/console/ConsoleActivityPage';
import ConsolePolicyStudioPage from '@/pages/console/ConsolePolicyStudioPage';

import { applyDocumentTitleForMatches } from '@/shared/lib/documentTitle';
import { readRuntimeConfig } from '@/shared/lib/runtimeConfig';
import { setApiRedirectHandler } from '@/shared/api/client';
import { rememberReturnTo } from '@/shared/stores/auth.store';
import { MainLayout } from '@/components/templates/MainLayout';
import {
  AdministrativeRequired,
  AuthRequired,
} from '@/shared/components/ProtectedRoute';

// Each route declares the name of its screen in `handle.documentTitle`;
// the subscription under the router applies it as `<Screen> · Hodei
// Artifacts` on every navigation (see shared/lib/documentTitle). A
// redirect declares the title of its destination, so the document
// never announces a screen the address does not land on. The one
// route with no declared name is the artifact detail: its title is
// the loaded artifact's own path, owned by PackageDetailView, and
// arrives with the data instead of an interim generic name.

export const routeConfig: RouteObject[] = [
  {
    path: '/login', // Login page
    handle: { documentTitle: 'Sign in' },
    element: <Login />,
  },
  {
    element: (
      <AuthRequired>
        <MainLayout />
      </AuthRequired>
    ), // Guarded layout for all authenticated console and legacy/admin routes
    children: [
      {
        path: '/', // Overview (primary landing)
        handle: { documentTitle: 'Dashboard' },
        element: <Dashboard />,
      },
      {
        path: '/dashboard',
        handle: { documentTitle: 'Dashboard' },
        element: <Navigate to="/" replace />,
      },
      {
        path: '/overview',
        handle: { documentTitle: 'Dashboard' },
        element: <Navigate to="/" replace />,
      },
      {
        // Primary Repositories experience (Catalog Console: /api/v1/catalog/repositories)
        path: '/console/repositories',
        handle: { documentTitle: 'Repositories' },
        element: <ConsoleRepositoriesPage />,
      },
      {
        path: '/catalog/repositories',
        handle: { documentTitle: 'Repositories' },
        element: <Navigate to="/console/repositories" replace />,
      },
      {
        // Primary Artifacts experience (Catalog Console browser & asset detail)
        path: '/console/browse',
        handle: { documentTitle: 'Browse' },
        element: <ConsoleBrowsePage />,
      },
      {
        path: '/browse',
        handle: { documentTitle: 'Browse' },
        element: <Navigate to="/console/browse" replace />,
      },
      {
        // The path of the asset is a wildcard: the slashes are part of
        // the name of the content inside the repository. No document
        // title is declared here: PackageDetailView titles the
        // document with the loaded artifact's path when the data
        // arrives, so no interim generic title names this screen.
        path: '/console/packages/:repository/*',
        element: <ConsolePackagePage />,
      },
      {
        // The legacy artifact workspace uploaded against a client-side
        // simulation and presented the result as accepted without any
        // server call. It is retired: the catalog browser is the surface
        // that answers for artifacts, and the address redirects there.
        path: '/artifacts',
        handle: { documentTitle: 'Browse' },
        element: <Navigate to="/console/browse" replace />,
      },
      {
        // Retired duplicate search screen: the canonical browser is
        // the one search surface, and this address redirects to it
        // with its filters (see LegacySearchRedirect).
        path: '/search',
        handle: { documentTitle: 'Browse' },
        element: <LegacySearchRedirect />,
      },
      {
        // Administration hub. The area is administrative, so it opens only
        // for a principal the service admits to the administrative surface:
        // a valid credential is not a permission.
        path: '/admin',
        handle: { documentTitle: 'Administration' },
        element: (
          <AdministrativeRequired>
            <AdminPage />
          </AdministrativeRequired>
        ),
      },
      {
        // Retired stub page: the address redirects to the catalog
        // browser scoped to the requested repository.
        path: '/repositories/:id',
        handle: { documentTitle: 'Browse' },
        element: <LegacyRepositoryRedirect />,
      },
      {
        path: '/admin/users',
        handle: { documentTitle: 'User Management' },
        element: (
          <AdministrativeRequired>
            <CapabilityRequired feature="userManagement">
              <UsersPage />
            </CapabilityRequired>
          </AdministrativeRequired>
        ),
      },
      {
        path: '/users',
        handle: { documentTitle: 'User Management' },
        element: <Navigate to="/admin/users" replace />,
      },
      {
        // Offered only by deployments that declare token
        // management: elsewhere the address is not a page (see
        // CapabilityRequired), and no link points here.
        path: '/settings/tokens',
        handle: { documentTitle: 'API Tokens' },
        element: (
          <CapabilityRequired feature="tokenManagement">
            <TokensPage />
          </CapabilityRequired>
        ),
      },
      {
        path: '/tokens',
        handle: { documentTitle: 'API Tokens' },
        element: <Navigate to="/settings/tokens" replace />,
      },
      {
        path: '/settings/policies',
        handle: { documentTitle: 'Access Policies' },
        // The route stays open so a refusal is shown in place; the page
        // itself withholds the policy form when the load is refused (403),
        // instead of offering an operation that can only fail (HSP-517).
        element: <PoliciesPage />,
      },
      {
        path: '/policies',
        handle: { documentTitle: 'Access Policies' },
        element: <Navigate to="/settings/policies" replace />,
      },
      {
        // Offered only by deployments that declare profile
        // management: elsewhere the address is not a page (see
        // CapabilityRequired), and no link points here.
        path: '/profile',
        handle: { documentTitle: 'Profile' },
        element: (
          <CapabilityRequired feature="profileManagement">
            <ProfilePage />
          </CapabilityRequired>
        ),
      },
      {
        path: '/openapi-demo',
        handle: { documentTitle: 'OpenAPI demo unavailable' },
        // No main landmark here: the layout provides the single one
        // for every route it mounts, and a nested main would announce
        // two main contents for the same document.
        element: (
          <>
            <h1>OpenAPI demo unavailable</h1>
            <p>
              This demonstration used simulated data and is not available in the
              production console.
            </p>
            <p>
              <Link
                to="/"
                className="mt-4 inline-block rounded-md border border-[var(--hodei-border)] px-3 py-1.5 text-sm font-medium text-[var(--hodei-text)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)]"
              >
                Go to the overview
              </Link>
            </p>
          </>
        ),
      },
      {
        path: '/console/usage',
        handle: { documentTitle: 'Account Usage' },
        element: <ConsoleAccountUsagePage />,
      },
      {
        // The account activity line: audit history with risk, runtime
        // and usage joined when scoped to an artifact by query
        // parameters from its detail. Each read's permission is the
        // service's to refuse, in place (HSP-524).
        path: '/console/activity',
        handle: { documentTitle: 'Activity' },
        element: <ConsoleActivityPage />,
      },
      {
        // Policy Studio: edit, validate, simulate and activate a trust policy
        path: '/console/policy-studio',
        handle: { documentTitle: 'Policy Studio' },
        element: <ConsolePolicyStudioPage />,
      },
    ],
  },
  {
    path: '*', // Catch-all for 404
    handle: { documentTitle: 'Page not found' },
    element: <NotFound />,
  },
];

const basename = readRuntimeConfig().basePath;

export const router = createBrowserRouter(routeConfig, { basename });

// The document title follows the route: every navigation applies the
// deepest declared screen name, and a route that declares none (the
// artifact detail) is left to the title that arrives with its data.
// The subscription lives for the life of this singleton router.
const applyRouteDocumentTitle = () => {
  applyDocumentTitleForMatches(router.state.matches);
};
applyRouteDocumentTitle();
router.subscribe(applyRouteDocumentTitle);

// Session expiry uses the same router as guards and sign-in, never a root-level
// document assignment. Return locations stay logical so sign-in adds the prefix once.
setApiRedirectHandler(path => {
  const location = router.state.location;
  const pathname =
    basename === '/'
      ? location.pathname
      : location.pathname.slice(basename.length) || '/';
  const from =
    pathname === path ? location.state?.from : { ...location, pathname };
  if (pathname !== path) {
    rememberReturnTo(`${pathname}${location.search}${location.hash}`);
  }
  void router.navigate(path, { replace: true, state: { from } });
});
