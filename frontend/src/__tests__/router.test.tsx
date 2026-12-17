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

    const usersView = renderRoute('/users');
    expect(
      await screen.findByRole('heading', { name: 'User Management' })
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-pathname')).toHaveTextContent(
      '/admin/users'
    );
    usersView.unmount();

    const tokensView = renderRoute('/tokens');
    expect(
      await screen.findByRole('heading', { name: 'API Tokens', level: 1 })
    ).toBeInTheDocument();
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
  it('keeps real repository detail breadcrumbs and logout inside the published prefix', async () => {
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
      // The detail route serves no repository-detail operation: the page says
      // so instead of rendering a fabricated repository, and its manual link
      // opens the catalog console, where the repositories really live.
      expect(
        await screen.findByRole('heading', {
          name: 'Detalle de repositorio no disponible',
        })
      ).toBeInTheDocument();
      const home = screen.getByRole('link', { name: 'Home' });
      const catalog = screen.getByRole('link', {
        name: 'Abrir el catálogo de repositorios',
      });
      expect(
        new URL(home.getAttribute('href')!, window.location.href).pathname
      ).toMatch(/^\/portal\/tools\/?$/);
      expect(
        new URL(catalog.getAttribute('href')!, window.location.href).pathname
      ).toBe('/portal/tools/console/repositories');
      // The address stays while the notice is shown: nothing navigates by
      // itself, the person decides when to leave.
      expect(window.location.pathname).toBe('/portal/tools/repositories/repo-1');
      await userEvent.click(catalog);
      expect(
        await screen.findByTestId('catalog-repositories-page')
      ).toBeInTheDocument();
      expect(window.location.pathname).toBe('/portal/tools/console/repositories');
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
});
