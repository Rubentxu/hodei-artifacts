import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

vi.hoisted(async () => {
  // Browser navigation uses Node's Request, so its signals must share that realm.
  const { transferableAbortController } = await import('node:util');
  const controller = transferableAbortController();
  vi.stubGlobal('AbortController', controller.constructor);
  vi.stubGlobal('AbortSignal', controller.signal.constructor);
  Object.assign(globalThis, {
    __HODEI_CONSOLE_CONFIG__: {
      basePath: '/portal/tools',
      apiBaseUrl: '/api/v1',
    },
  });
  window.history.replaceState(null, '', '/portal/tools/');
});
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { http, HttpResponse } from 'msw';
import {
  MemoryRouter,
  RouterProvider,
  useLocation,
  useRoutes,
} from 'react-router-dom';
import { routeConfig, router } from '@/router';
import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';
import type { User } from '@/shared/types';

/** A complete package detail answer, for the document-title route test. */
const detailPackage = {
  repository: 'libs',
  asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz',
  package_name: 'requests',
  package_version: '2.32.3',
  digest: { algorithm: 'sha256', value: 'a'.repeat(64) },
  size_bytes: 2048,
  updated_at: '2026-11-17T00:00:00Z',
  download: {
    kind: 'direct',
    surface: 'repository',
    repository: 'libs',
    path: 'requests/2.32.3/requests-2.32.3.tar.gz',
  },
  blob: {
    digest: { algorithm: 'sha256', value: 'a'.repeat(64) },
    scope: 'global',
    size_bytes: 2048,
    updated_at: '2026-11-17T00:00:00Z',
  },
  published: {
    package_name: 'requests',
    package_version: '2.32.3',
    digest: { algorithm: 'sha256', value: 'a'.repeat(64) },
    size_bytes: 2048,
    published_at: '2026-11-17T00:00:00Z',
  },
  lineage: { subject: null, referrers: [] },
  capsule: {
    subject: 'hrn:hodei:artifacts:eu:acme:repository/libs',
    version: '1',
    content_hash: 'b'.repeat(64),
    profile: {
      subject: {
        partition: 'hodei',
        service: 'artifacts',
        region: 'eu',
        account_id: 'acme',
        resource_type: 'repository',
        resource_id: 'libs',
      },
      dimensions: [{ name: 'integrity', state: 'verified', evidence: [] }],
    },
  },
  trust: { state: 'quarantined', decision: null },
};

const authenticatedUser: User = {
  id: 'principal-router-test',
  email: 'router@example.org',
  name: 'Router User',
  // The service discloses no role, so the session of the console carries
  // an unknown one: what the principal may do is what the service says.
  role: 'unknown',
  createdAt: '2026-01-01T00:00:00Z',
};

vi.mock('@/pages/Dashboard', () => ({
  Dashboard: () => <div data-testid="overview-page">Overview Page</div>,
}));

vi.mock('@/pages/console/ConsoleRepositoriesPage', () => ({
  default: () => (
    <div data-testid="catalog-repositories-page">Catalog Repositories</div>
  ),
}));

vi.mock('@/pages/console/ConsoleBrowsePage', () => ({
  default: () => <div data-testid="catalog-browse-page">Catalog Browse</div>,
}));

const LocationDisplay = () => {
  const location = useLocation();
  const fromPath = (location.state as { from?: { pathname?: string } } | null)
    ?.from?.pathname;
  return (
    <>
      <div data-testid="current-pathname">{location.pathname}</div>
      <div data-testid="current-search">{location.search}</div>
      <div data-testid="redirect-from">{fromPath ?? ''}</div>
    </>
  );
};

const TestRoutes = () => {
  const element = useRoutes(routeConfig);
  return (
    <>
      {element}
      <LocationDisplay />
    </>
  );
};

function renderRoute(initialEntry: string) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });

  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter initialEntries={[initialEntry]}>
        <TestRoutes />
      </MemoryRouter>
    </QueryClientProvider>
  );
}

describe('Canonical product routing & legacy aliases', () => {
  beforeEach(() => {
    // The service admits this principal to the administrative surface:
    // the administrative area opens for it and not for every principal
    // that holds a credential.
    server.use(
      http.get('/api/v1/iam/policies', () =>
        HttpResponse.json({ policies: [] })
      )
    );
    act(() => {
      useAuthStore.getState().login(authenticatedUser, 'token-router');
    });
  });

  afterEach(() => {
    act(() => {
      useAuthStore.getState().logout();
    });
  });

  it('preserves legacy aliases via redirects', async () => {
    const dashboardView = renderRoute('/dashboard');
    expect(await screen.findByTestId('overview-page')).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent('/');
    dashboardView.unmount();

    const browseView = renderRoute('/browse');
    expect(
      await screen.findByTestId('catalog-browse-page')
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/console/browse'
    );
    browseView.unmount();

    // The retired legacy workspace address lands on the catalog browser:
    // no surface presents an upload as accepted without a server.
    const artifactsView = renderRoute('/artifacts');
    expect(
      await screen.findByTestId('catalog-browse-page')
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/console/browse'
    );
    artifactsView.unmount();

    // The alias still lands on the users address; with the default
    // capabilities answer (no user management declared) the gate
    // answers there instead of mounting a page that cannot manage:
    // the motive is stated where the person stands, with a way
    // back, and the session is untouched.
    const usersView = renderRoute('/users');
    expect(await screen.findByTestId('capability-unavailable')).toHaveAttribute(
      'data-feature',
      'userManagement'
    );
    expect(
      await screen.findByRole('heading', {
        name: 'User management is not available in this deployment',
      })
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/admin/users'
    );
    expect(
      screen.getByRole('link', { name: 'Go to the overview' })
    ).toHaveAttribute('href', '/');
    usersView.unmount();

    // The alias still lands on the tokens address; with the default
    // capabilities answer (no token management declared) the gate
    // answers there instead of mounting the page.
    const tokensView = renderRoute('/tokens');
    expect(
      await screen.findByTestId('capability-unavailable')
    ).toBeInTheDocument();
    expect(
      screen.queryByRole('heading', { name: 'API Tokens', level: 1 })
    ).not.toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/settings/tokens'
    );
    tokensView.unmount();
  });

  it('redirects canonical aliases and distinguishes policy settings from legacy paths', async () => {
    const overviewView = renderRoute('/overview');
    expect(await screen.findByTestId('overview-page')).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent('/');
    overviewView.unmount();

    const catalogView = renderRoute('/catalog/repositories');
    expect(
      await screen.findByTestId('catalog-repositories-page')
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/console/repositories'
    );
    catalogView.unmount();

    const policiesView = renderRoute('/policies');
    expect(
      await screen.findByRole('heading', {
        name: 'Access Policies',
        level: 1,
      })
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/settings/policies'
    );
    policiesView.unmount();
  });

  it('retired Registry (/repositories) falls to the catch-all instead of announcing repositories', async () => {
    const registryView = renderRoute('/repositories');
    expect(
      await screen.findByRole('heading', { name: 'Page not found' })
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/repositories'
    );
    registryView.unmount();

    renderRoute('/console/repositories');
    expect(
      await screen.findByTestId('catalog-repositories-page')
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/console/repositories'
    );
  });

  it('Administration hub no longer links to the retired Registry surface', async () => {
    renderRoute('/admin');

    expect(
      await screen.findByRole('heading', { name: 'Administration' })
    ).toBeInTheDocument();
    expect(screen.queryByText('Repository Registry')).not.toBeInTheDocument();
    expect(
      screen.queryByRole('link', { name: /Repository Registry/i })
    ).not.toBeInTheDocument();
  });

  it('retires the duplicate search screen: /search redirects to the canonical browse keeping its filters', async () => {
    const view = renderRoute(
      '/search?repository=libs&package=requests&version=2.32.3&text=requests&format=pypi&digest=sha256:abc&tag=latest&bogus=drop-me'
    );
    expect(
      await screen.findByTestId('catalog-browse-page')
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/console/browse'
    );
    const search = screen.getByTestId('current-search').textContent ?? '';
    const params = new URLSearchParams(search);
    expect(params.get('repository')).toBe('libs');
    expect(params.get('package')).toBe('requests');
    expect(params.get('version')).toBe('2.32.3');
    expect(params.get('text')).toBe('requests');
    expect(params.get('format')).toBe('pypi');
    expect(params.get('digest')).toBe('sha256:abc');
    expect(params.get('tag')).toBe('latest');
    expect(params.has('bogus')).toBe(false);
    view.unmount();

    const bareView = renderRoute('/search');
    expect(
      await screen.findByTestId('catalog-browse-page')
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-search')).toHaveTextContent('');
    bareView.unmount();
  });

  it('retires the repository stub: /repositories/:id redirects to the real catalog browser scoped to it', async () => {
    const view = renderRoute('/repositories/repo-1');
    expect(
      await screen.findByTestId('catalog-browse-page')
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/console/browse'
    );
    expect(screen.getByTestId('current-search')).toHaveTextContent(
      '?repository=repo-1'
    );
    expect(
      screen.queryByText(/Esta vista no tiene servicio/)
    ).not.toBeInTheDocument();
    view.unmount();
  });

  it('does not mount tokens or profile as pages when the deployment does not declare them', async () => {
    // The default capabilities answer declares neither feature, so
    // a direct address is answered by the gate, not by the page.
    const tokensView = renderRoute('/settings/tokens');
    const tokensGate = await screen.findByTestId('capability-unavailable');
    expect(tokensGate).toHaveAttribute('data-feature', 'tokenManagement');
    expect(
      screen.queryByRole('heading', { name: 'API Tokens', level: 1 })
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole('link', { name: 'API Tokens' })
    ).not.toBeInTheDocument();
    tokensView.unmount();

    const profileView = renderRoute('/profile');
    const profileGate = await screen.findByTestId('capability-unavailable');
    expect(profileGate).toHaveAttribute('data-feature', 'profileManagement');
    expect(
      screen.queryByRole('heading', { name: 'Profile', level: 1 })
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole('link', { name: 'Profile' })
    ).not.toBeInTheDocument();
    profileView.unmount();
  });

  it('mounts tokens and profile, and links them, when the deployment declares them', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [],
          declared_formats: [],
          profiles: [],
          deployment: {
            token_management: { available: true },
            profile_management: { available: true },
          },
          actions: [],
        })
      )
    );

    const tokensView = renderRoute('/settings/tokens');
    expect(
      await screen.findByRole('heading', { name: 'API Tokens', level: 1 })
    ).toBeInTheDocument();
    expect(
      screen.queryByTestId('capability-unavailable')
    ).not.toBeInTheDocument();
    // The header user area links both surfaces without a direct URL.
    expect(
      screen.getAllByRole('link', { name: 'API Tokens' }).length
    ).toBeGreaterThan(0);
    expect(
      screen.getAllByRole('link', { name: 'Profile' }).length
    ).toBeGreaterThan(0);
    tokensView.unmount();

    const profileView = renderRoute('/profile');
    expect(
      await screen.findByRole('heading', { name: 'Profile', level: 1 })
    ).toBeInTheDocument();
    profileView.unmount();
  });

  it('keeps the previous page when the capabilities answer cannot be read', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(
          { message: 'the capabilities are not available' },
          { status: 503 }
        )
      )
    );
    const view = renderRoute('/settings/tokens');
    // On doubt the gate does not invent a verdict: the page mounts
    // as it did before, with its own honest notice inside.
    expect(
      await screen.findByRole('heading', { name: 'API Tokens', level: 1 })
    ).toBeInTheDocument();
    expect(
      screen.queryByTestId('capability-unavailable')
    ).not.toBeInTheDocument();
    view.unmount();
  });

  it('hides the API Tokens destination from Administration when the deployment does not declare it', async () => {
    renderRoute('/admin');
    expect(
      await screen.findByRole('heading', { name: 'Administration' })
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(
        screen.queryByRole('link', { name: /API Tokens/ })
      ).not.toBeInTheDocument()
    );
  });

  it('renders skip-to-content link targeting main content in MainLayout', async () => {
    renderRoute('/');

    const skipLink = await screen.findByRole('link', {
      name: 'Skip to main content',
    });
    expect(skipLink).toHaveAttribute('href', '/#main-content');
    const main = screen.getByRole('main');
    expect(main).toHaveAttribute('id', 'main-content');
    expect(main).toHaveAttribute('tabindex', '-1');
  });
});

describe('Route authentication guard', () => {
  beforeEach(() => {
    act(() => {
      useAuthStore.getState().logout();
    });
  });

  afterEach(() => {
    act(() => {
      useAuthStore.getState().logout();
    });
  });

  it.each([
    '/',
    '/console/repositories',
    '/console/browse',
    '/console/usage',
    '/console/policy-studio',
    '/admin',
    '/repositories/repo-1',
    '/artifacts',
    '/admin/users',
    '/settings/tokens',
    '/settings/policies',
    '/profile',
  ])(
    'redirects anonymous access on private route %s to /login preserving destination',
    async privatePath => {
      const view = renderRoute(privatePath);

      expect(
        await screen.findByRole('heading', {
          name: /Sign in to Hodei Artifacts/i,
        })
      ).toBeInTheDocument();
      expect(screen.getByTestId('current-pathname')).toHaveTextContent(
        '/login'
      );
      expect(screen.getByTestId('redirect-from')).toHaveTextContent(
        privatePath
      );

      view.unmount();
    }
  );

  it('keeps /login accessible without a session and preserves public 404 catch-all', async () => {
    const loginView = renderRoute('/login');
    expect(
      await screen.findByRole('heading', {
        name: /Sign in to Hodei Artifacts/i,
      })
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent('/login');
    loginView.unmount();

    const notFoundView = renderRoute('/non-existent-route');
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/non-existent-route'
    );
    expect(
      screen.queryByRole('heading', { name: /Sign in to Hodei Artifacts/i })
    ).not.toBeInTheDocument();
    notFoundView.unmount();
  });
});

describe('Published browser router', () => {
  afterEach(() => {
    document.title = 'Hodei Artifacts';
  });
  it('redirects the legacy repository address to the scoped catalog browser inside the published prefix', async () => {
    act(() => useAuthStore.getState().login(authenticatedUser, 'token-router'));
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = render(
      <QueryClientProvider client={queryClient}>
        <RouterProvider router={router} />
      </QueryClientProvider>
    );
    try {
      await act(async () => {
        await router.navigate('/repositories/repo-1');
      });
      // There is no stub page any more: the address redirects by
      // itself to the catalog browser scoped to the requested
      // repository, under the same runtime prefix, and logout from
      // there stays inside it too.
      expect(
        await screen.findByTestId('catalog-browse-page')
      ).toBeInTheDocument();
      expect(
        screen.queryByText(/Esta vista no tiene servicio/)
      ).not.toBeInTheDocument();
      expect(window.location.pathname).toBe('/portal/tools/console/browse');
      expect(
        new URLSearchParams(window.location.search).get('repository')
      ).toBe('repo-1');
      await userEvent.click(
        screen.getAllByRole('button', { name: 'Logout' })[0]
      );
      expect(
        await screen.findByRole('heading', {
          name: /Sign in to Hodei Artifacts/i,
        })
      ).toBeInTheDocument();
      expect(window.location.pathname).toBe('/portal/tools/login');
    } finally {
      view.unmount();
      act(() => useAuthStore.getState().logout());
    }
  });

  it('keeps an expired session redirect and reauthentication return under the runtime prefix', async () => {
    const errors = vi.spyOn(console, 'error');
    let policyRequests = 0;
    server.use(
      http.get('/api/v1/iam/policies', () => {
        policyRequests += 1;
        return policyRequests === 1
          ? HttpResponse.json({ message: 'Expired session' }, { status: 401 })
          : HttpResponse.json({ policies: [] });
      }),
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );
    try {
      act(() =>
        useAuthStore.getState().login(authenticatedUser, 'expired-token')
      );
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      render(
        <QueryClientProvider client={queryClient}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      );
      await act(async () => {
        await router.navigate('/settings/policies?view=mine#selected');
      });
      expect(
        await screen.findByRole('heading', {
          name: /Sign in to Hodei Artifacts/i,
        })
      ).toBeInTheDocument();
      expect(policyRequests).toBe(1);
      expect(useAuthStore.getState().isAuthenticated).toBe(false);
      expect(window.location.pathname).toBe('/portal/tools/login');
      expect(router.state.location.state?.from).toMatchObject({
        pathname: '/settings/policies',
        search: '?view=mine',
        hash: '#selected',
      });
      const encode = (value: unknown) =>
        Buffer.from(JSON.stringify(value)).toString('base64url');
      const credential = `${encode({ alg: 'HS256', typ: 'JWT' })}.${encode({ sub: 'alice', account: 'acme' })}.signature`;
      await userEvent.type(screen.getByLabelText('Access token'), credential);
      await userEvent.click(screen.getByRole('button', { name: 'Sign in' }));
      expect(
        await screen.findByRole('heading', {
          name: 'Access Policies',
          level: 1,
        })
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(
          window.location.pathname +
            window.location.search +
            window.location.hash
        ).toBe('/portal/tools/settings/policies?view=mine#selected')
      );
      // jsdom reports real cross-document assignments instead of committing them.
      // Observe that seam without replacing the client's production redirect port.
      expect(
        errors.mock.calls
          .flat()
          .map(String)
          .filter(message => /Not implemented: navigation/.test(message))
      ).toEqual([]);
    } finally {
      errors.mockRestore();
      act(() => useAuthStore.getState().logout());
    }
  });

  it('returns to the original destination after sign-in even when the navigation state did not survive (HSP-513)', async () => {
    // The shared test setup stubs the tab storage with inert mocks; this
    // test needs one that actually keeps what the guards remember.
    const originalSessionStorage = globalThis.sessionStorage;
    const backing = new Map<string, string>();
    globalThis.sessionStorage = {
      getItem: (key: string) => backing.get(key) ?? null,
      setItem: (key: string, value: string) => {
        backing.set(key, value);
      },
      removeItem: (key: string) => {
        backing.delete(key);
      },
      clear: () => {
        backing.clear();
      },
      key: (index: number) => Array.from(backing.keys())[index] ?? null,
      get length() {
        return backing.size;
      },
    } as Storage;
    try {
      act(() => useAuthStore.getState().logout());
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      server.use(
        http.get('/api/v1/account/usage', () =>
          HttpResponse.json({ account: 'acme' })
        )
      );
      render(
        <QueryClientProvider client={queryClient}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      );
      await act(async () => {
        await router.navigate('/console/repositories?sort=name#selected');
      });
      expect(
        await screen.findByRole('heading', {
          name: /Sign in to Hodei Artifacts/i,
        })
      ).toBeInTheDocument();
      expect(window.location.pathname).toBe('/portal/tools/login');
      // Reaching the sign-in page again without navigation state: what
      // the guard remembered in the tab storage is all that remains.
      await act(async () => {
        await router.navigate('/login');
      });
      const encode = (value: unknown) =>
        Buffer.from(JSON.stringify(value)).toString('base64url');
      const credential = `${encode({ alg: 'HS256', typ: 'JWT' })}.${encode({ sub: 'alice', account: 'acme' })}.signature`;
      await userEvent.type(screen.getByLabelText('Access token'), credential);
      await userEvent.click(screen.getByRole('button', { name: 'Sign in' }));
      expect(
        await screen.findByTestId('catalog-repositories-page')
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(
          window.location.pathname +
            window.location.search +
            window.location.hash
        ).toBe('/portal/tools/console/repositories?sort=name#selected')
      );
      // The successful sign-in persisted the session to the tab storage
      // and consumed the remembered destination.
      expect(backing.get('hodei-auth-session')).toContain(credential);
      expect(backing.has('hodei-return-to')).toBe(false);
    } finally {
      globalThis.sessionStorage = originalSessionStorage;
      act(() => useAuthStore.getState().logout());
    }
  });

  it('keeps the native skip link on the current document despite the runtime base', async () => {
    const base = document.createElement('base');
    base.href = '/portal/tools/';
    document.head.prepend(base);
    try {
      act(() =>
        useAuthStore.getState().login(authenticatedUser, 'token-router')
      );
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      render(
        <QueryClientProvider client={queryClient}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      );
      await act(async () => {
        await router.navigate('/console/browse?sort=name#selected');
      });
      expect(
        await screen.findByTestId('catalog-browse-page')
      ).toBeInTheDocument();
      const link = screen.getByRole('link', { name: 'Skip to main content' });
      const target = new URL(link.getAttribute('href')!, document.baseURI);
      expect(target.pathname + target.search + target.hash).toBe(
        '/portal/tools/console/browse?sort=name#main-content'
      );
      await userEvent.click(link);
      await waitFor(() =>
        expect(
          window.location.pathname +
            window.location.search +
            window.location.hash
        ).toBe('/portal/tools/console/browse?sort=name#main-content')
      );
      expect(screen.getByRole('main')).toHaveAttribute('id', 'main-content');
      expect(screen.getByRole('main')).toHaveAttribute('tabindex', '-1');
    } finally {
      base.remove();
      act(() => useAuthStore.getState().logout());
    }
  });

  it('keeps sign-in, return destination and navigation links under the runtime prefix', async () => {
    useAuthStore.getState().logout();
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );
    render(
      <QueryClientProvider client={queryClient}>
        <RouterProvider router={router} />
      </QueryClientProvider>
    );
    await act(async () => {
      await router.navigate('/console/browse?sort=name#selected');
    });
    expect(
      await screen.findByRole('heading', {
        name: /Sign in to Hodei Artifacts/i,
      })
    ).toBeInTheDocument();
    expect(window.location.pathname).toBe('/portal/tools/login');
    const encode = (value: unknown) =>
      Buffer.from(JSON.stringify(value)).toString('base64url');
    const credential = `${encode({ alg: 'HS256', typ: 'JWT' })}.${encode({ sub: 'alice', account: 'acme' })}.signature`;
    await userEvent.type(screen.getByLabelText('Access token'), credential);
    await userEvent.click(screen.getByRole('button', { name: 'Sign in' }));
    expect(
      await screen.findByTestId('catalog-browse-page')
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(
        window.location.pathname + window.location.search + window.location.hash
      ).toBe('/portal/tools/console/browse?sort=name#selected')
    );
    const links = screen
      .getAllByRole('link')
      .map(link => link.getAttribute('href'))
      .filter((href): href is string => !!href && !href.startsWith('#'));
    expect(links.length).toBeGreaterThan(0);
    for (const href of links) expect(href).toMatch(/^\/portal\/tools(?:\/|$)/);
    act(() => useAuthStore.getState().logout());
  });

  it('titles the document per route through the published router (HSP-549)', async () => {
    server.use(
      http.get('/api/v1/iam/policies', () =>
        HttpResponse.json({ policies: [] })
      ),
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );
    act(() => useAuthStore.getState().login(authenticatedUser, 'token-router'));
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = render(
      <QueryClientProvider client={queryClient}>
        <RouterProvider router={router} />
      </QueryClientProvider>
    );
    const navigateTo = async (path: string) => {
      await act(async () => {
        await router.navigate(path);
      });
    };
    try {
      await navigateTo('/console/repositories');
      expect(
        await screen.findByTestId('catalog-repositories-page')
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Repositories · Hodei Artifacts')
      );

      await navigateTo('/console/browse');
      expect(
        await screen.findByTestId('catalog-browse-page')
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Browse · Hodei Artifacts')
      );

      await navigateTo('/');
      expect(await screen.findByTestId('overview-page')).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Dashboard · Hodei Artifacts')
      );

      // An alias announces the screen it lands on, not itself.
      await navigateTo('/dashboard');
      expect(await screen.findByTestId('overview-page')).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Dashboard · Hodei Artifacts')
      );

      // The retired repository address lands on the scoped browser:
      // the document and the screen agree.
      await navigateTo('/repositories/repo-1');
      expect(
        await screen.findByTestId('catalog-browse-page')
      ).toBeInTheDocument();
      expect(window.location.pathname).toBe('/portal/tools/console/browse');
      await waitFor(() =>
        expect(document.title).toBe('Browse · Hodei Artifacts')
      );

      await navigateTo('/settings/policies');
      expect(
        await screen.findByRole('heading', {
          name: 'Access Policies',
          level: 1,
        })
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Access Policies · Hodei Artifacts')
      );

      // A gated address still titles its own screen.
      await navigateTo('/settings/tokens');
      expect(
        await screen.findByTestId('capability-unavailable')
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('API Tokens · Hodei Artifacts')
      );

      await navigateTo('/admin');
      expect(
        await screen.findByRole('heading', {
          name: 'Administration',
          level: 1,
        })
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Administration · Hodei Artifacts')
      );

      await navigateTo('/definitely-not-a-route');
      expect(
        await screen.findByRole('heading', { name: 'Page not found' })
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Page not found · Hodei Artifacts')
      );

      act(() => useAuthStore.getState().logout());
      await navigateTo('/login');
      expect(
        await screen.findByRole('heading', {
          name: /Sign in to Hodei Artifacts/i,
        })
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Sign in · Hodei Artifacts')
      );
    } finally {
      view.unmount();
      act(() => useAuthStore.getState().logout());
    }
  });

  it('titles the artifact detail with the loaded artifact path, then yields the title to the next route (HSP-549)', async () => {
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json(detailPackage)
      )
    );
    act(() => useAuthStore.getState().login(authenticatedUser, 'token-router'));
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = render(
      <QueryClientProvider client={queryClient}>
        <RouterProvider router={router} />
      </QueryClientProvider>
    );
    try {
      await act(async () => {
        await router.navigate(
          '/console/packages/libs/requests/2.32.3/requests-2.32.3.tar.gz'
        );
      });
      // The page H1 names the artifact from the route; the detail
      // view below it keeps its own H2 name.
      expect(
        await screen.findByRole('heading', {
          name: 'requests/2.32.3/requests-2.32.3.tar.gz',
          level: 1,
        })
      ).toBeInTheDocument();
      expect(screen.getAllByRole('heading', { level: 1 })).toHaveLength(1);
      expect(
        await screen.findByRole('heading', { name: 'requests', level: 2 })
      ).toBeInTheDocument();
      // The document title is the loaded artifact's path: the route
      // declares no interim generic name for this screen.
      await waitFor(() =>
        expect(document.title).toBe(
          'requests/2.32.3/requests-2.32.3.tar.gz · Hodei Artifacts'
        )
      );
      expect(document.title).not.toContain('Asset ·');

      await act(async () => {
        await router.navigate('/console/browse');
      });
      expect(
        await screen.findByTestId('catalog-browse-page')
      ).toBeInTheDocument();
      await waitFor(() =>
        expect(document.title).toBe('Browse · Hodei Artifacts')
      );
    } finally {
      view.unmount();
      act(() => useAuthStore.getState().logout());
    }
  });
});
