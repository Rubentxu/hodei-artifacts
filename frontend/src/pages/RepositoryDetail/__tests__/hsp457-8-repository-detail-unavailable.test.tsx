import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen } from '@testing-library/react';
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
import { RouterProvider } from 'react-router-dom';
import { router } from '@/router';
import { openAPIClient } from '@/shared/api/openapi-client';
import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';
import type { User } from '@/shared/types';

// The detail route must not reach any client: the spy observes the
// fabrication boundary that invents a detail for any address it serves,
// leaving every other consumer of the module exactly as it is.
vi.mock('@/shared/api/openapi-client', async importOriginal => {
  const actual =
    await importOriginal<typeof import('@/shared/api/openapi-client')>();
  const spied = Object.create(
    Object.getPrototypeOf(actual.openAPIClient)
  ) as typeof actual.openAPIClient;
  Object.assign(spied, actual.openAPIClient);
  spied.getRepository = vi.fn(() =>
    Promise.reject(
      new Error('the repository detail must not reach any client')
    )
  );
  return { ...actual, openAPIClient: spied };
});

const authenticatedUser: User = {
  id: 'principal-detail-test',
  email: 'detail@example.org',
  name: 'Detail User',
  // The service discloses no role, so the session of the console carries
  // an unknown one: what the principal may do is what the service says.
  role: 'unknown',
  createdAt: '2026-01-01T00:00:00Z',
};

// A bookmark opens the console already at the repository address: the
// router moves to it before any route renders, so the first thing the
// person sees of the address is the page that answers for it.
const openBookmark = async () => {
  await act(async () => {
    await router.navigate('/repositories/repo-1', { replace: true });
  });
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>
  );
};

describe('Repository detail unavailable notice', () => {
  let requests = 0;

  beforeEach(() => {
    act(() =>
      useAuthStore.getState().login(authenticatedUser, 'token-detail')
    );
    requests = 0;
    server.events.on('request:start', () => {
      requests += 1;
    });
  });

  afterEach(() => {
    server.events.removeAllListeners('request:start');
    act(() => useAuthStore.getState().logout());
  });

  it('tells the truth to an authenticated bookmark instead of rendering a fabricated repository', async () => {
    const view = await openBookmark();
    try {
      expect(
        await screen.findByRole('heading', {
          name: 'Detalle de repositorio no disponible',
        })
      ).toBeInTheDocument();
      expect(
        screen.queryByRole('heading', { name: 'example-repo' })
      ).not.toBeInTheDocument();
      // No detail is fabricated for the address: the client boundary stays
      // untouched, so no request leaves the detail route.
      expect(vi.mocked(openAPIClient.getRepository)).not.toHaveBeenCalled();
      // The notice route renders without a single network request.
      expect(requests).toBe(0);
      // The address stays while the notice is shown.
      expect(window.location.pathname).toBe(
        '/portal/tools/repositories/repo-1'
      );
      // The session survives the notice: the page neither signs out nor
      // forces a re-authentication.
      expect(useAuthStore.getState().isAuthenticated).toBe(true);
    } finally {
      view.unmount();
    }
  });

  it('keeps the address until the person clicks the manual link to the real catalog', async () => {
    server.use(
      http.get('/api/v1/catalog/repositories', () =>
        HttpResponse.json({
          repositories: [
            {
              name: 'catalogo-real',
              format: 'maven',
              mode: 'hosted',
              channel: 'open',
            },
          ],
        })
      ),
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({ capabilities: [] })
      )
    );
    const view = await openBookmark();
    try {
      const catalogLink = await screen.findByRole('link', {
        name: 'Abrir el catálogo de repositorios',
      });
      // The manual link respects the prefix the console is served under.
      expect(
        new URL(catalogLink.getAttribute('href')!, window.location.href)
          .pathname
      ).toBe('/portal/tools/console/repositories');
      expect(window.location.pathname).toBe(
        '/portal/tools/repositories/repo-1'
      );
      await userEvent.click(catalogLink);
      // The destination is the real catalog console rendering what the
      // catalog API answered, not a stand-in for it.
      expect(
        await screen.findByRole('heading', { name: 'Repositories' })
      ).toBeInTheDocument();
      expect(await screen.findByText('catalogo-real')).toBeInTheDocument();
      expect(requests).toBeGreaterThan(0);
      expect(window.location.pathname).toBe(
        '/portal/tools/console/repositories'
      );
    } finally {
      view.unmount();
    }
  });

  it('preserves the session and the logout from the notice route', async () => {
    const view = await openBookmark();
    try {
      expect(
        await screen.findByRole('heading', {
          name: 'Detalle de repositorio no disponible',
        })
      ).toBeInTheDocument();
      expect(useAuthStore.getState().isAuthenticated).toBe(true);
      await userEvent.click(
        screen.getAllByRole('button', { name: 'Logout' })[0]
      );
      expect(
        await screen.findByRole('heading', {
          name: /Sign in to Hodei Artifacts/i,
        })
      ).toBeInTheDocument();
      expect(window.location.pathname).toBe('/portal/tools/login');
      expect(useAuthStore.getState().isAuthenticated).toBe(false);
      // Leaving the notice route signs out without calling anything.
      expect(requests).toBe(0);
    } finally {
      view.unmount();
    }
  });
});
