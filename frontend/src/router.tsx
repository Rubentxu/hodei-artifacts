import {
  createBrowserRouter,
  Navigate,
  Link,
  type RouteObject,
} from 'react-router-dom';

// Import from index files for consistency
import { Login } from '@/pages/Login';
import { Dashboard } from '@/pages/Dashboard';
import { RepositoryDetail } from '@/pages/RepositoryDetail';
import { NotFound } from '@/pages/NotFound';
import { SearchPage } from '@/pages/search';
import { ProfilePage } from '@/pages/profile';
import { TokensPage } from '@/pages/settings/tokens';
import { AdminPage, UsersPage } from '@/pages/admin';
import { PoliciesPage } from '@/pages/settings/policies';
import ConsoleRepositoriesPage from '@/pages/console/ConsoleRepositoriesPage';
import ConsoleBrowsePage from '@/pages/console/ConsoleBrowsePage';
import ConsolePackagePage from '@/pages/console/ConsolePackagePage';
import ConsoleAccountUsagePage from '@/pages/console/ConsoleAccountUsagePage';
import ConsolePolicyStudioPage from '@/pages/console/ConsolePolicyStudioPage';

import { readRuntimeConfig } from '@/shared/lib/runtimeConfig';
import { setApiRedirectHandler } from '@/shared/api/client';
import { rememberReturnTo } from '@/shared/stores/auth.store';
import { MainLayout } from '@/components/templates/MainLayout';
import {
  AdministrativeRequired,
  AuthRequired,
} from '@/shared/components/ProtectedRoute';

export const routeConfig: RouteObject[] = [
  {
    path: '/login', // Login page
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
        element: (
          <>
            <nav
              aria-label="Access management"
              className="container mx-auto px-4 pt-4"
            >
              <Link
                to="/settings/policies"
                className="text-[var(--hodei-link)] underline"
              >
                IAM access policies
              </Link>
            </nav>
            <Dashboard />
          </>
        ),
      },
      {
        path: '/dashboard',
        element: <Navigate to="/" replace />,
      },
      {
        path: '/overview',
        element: <Navigate to="/" replace />,
      },
      {
        // Primary Repositories experience (Catalog Console: /api/v1/catalog/repositories)
        path: '/console/repositories',
        element: <ConsoleRepositoriesPage />,
      },
      {
        path: '/catalog/repositories',
        element: <Navigate to="/console/repositories" replace />,
      },
      {
        // Primary Artifacts experience (Catalog Console browser & asset detail)
        path: '/console/browse',
        element: <ConsoleBrowsePage />,
      },
      {
        path: '/browse',
        element: <Navigate to="/console/browse" replace />,
      },
      {
        // The path of the asset is a wildcard: the slashes are part of
        // the name of the content inside the repository.
        path: '/console/packages/:repository/*',
        element: <ConsolePackagePage />,
      },
      {
        // The legacy artifact workspace uploaded against a client-side
        // simulation and presented the result as accepted without any
        // server call. It is retired: the catalog browser is the surface
        // that answers for artifacts, and the address redirects there.
        path: '/artifacts',
        element: <Navigate to="/console/browse" replace />,
      },
      {
        path: '/search',
        element: <SearchPage />,
      },
      {
        // Administration hub. The area is administrative, so it opens only
        // for a principal the service admits to the administrative surface:
        // a valid credential is not a permission.
        path: '/admin',
        element: (
          <AdministrativeRequired>
            <AdminPage />
          </AdministrativeRequired>
        ),
      },
      {
        path: '/repositories/:id',
        element: <RepositoryDetail />,
      },
      {
        path: '/admin/users',
        element: (
          <AdministrativeRequired>
            <UsersPage />
          </AdministrativeRequired>
        ),
      },
      {
        path: '/users',
        element: <Navigate to="/admin/users" replace />,
      },
      {
        path: '/settings/tokens',
        element: <TokensPage />,
      },
      {
        path: '/tokens',
        element: <Navigate to="/settings/tokens" replace />,
      },
      {
        path: '/settings/policies',
        // The route stays open so a refusal is shown in place; the page
        // itself withholds the policy form when the load is refused (403),
        // instead of offering an operation that can only fail (HSP-517).
        element: <PoliciesPage />,
      },
      {
        path: '/policies',
        element: <Navigate to="/settings/policies" replace />,
      },
      {
        path: '/profile',
        element: <ProfilePage />,
      },
      {
        path: '/openapi-demo',
        element: (
          <main>
            <h1>OpenAPI demo unavailable</h1>
            <p>
              This demonstration used simulated data and is not available in the
              production console.
            </p>
          </main>
        ),
      },
      {
        path: '/console/usage',
        element: <ConsoleAccountUsagePage />,
      },
      {
        // Policy Studio: edit, validate, simulate and activate a trust policy
        path: '/console/policy-studio',
        element: <ConsolePolicyStudioPage />,
      },
    ],
  },
  {
    path: '*', // Catch-all for 404
    element: <NotFound />,
  },
];

const basename = readRuntimeConfig().basePath;

export const router = createBrowserRouter(routeConfig, { basename });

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
    rememberReturnTo(
      `${pathname}${location.search}${location.hash}`
    );
  }
  void router.navigate(path, { replace: true, state: { from } });
});
