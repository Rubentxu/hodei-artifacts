/**
 * The sign-in of the console, against the service.
 *
 * The service has no user and no password, so the form takes the only
 * credential there is: a bearer token. What is measured here is that the
 * token is verified against the service before a session exists, that a
 * token the service refuses opens nothing, and that the application never
 * asks a route the service does not serve.
 */

import { http, HttpResponse } from 'msw';
import { screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter, useLocation } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, type Mock } from 'vitest';

import { useAuthStore } from '@/shared/stores/auth.store';
import { useUIStore } from '@/shared/stores/ui.store';
import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';

import Login from '../Login';

/** A credential with the claims the service would accept. */
const aCredential = (claims: Record<string, unknown> = {}) => {
  const encode = (value: unknown) =>
    Buffer.from(JSON.stringify(value)).toString('base64url');
  const header = encode({ alg: 'HS256', typ: 'JWT' });
  const payload = encode({
    sub: 'hrn:hodei:iam::acme:User/alice',
    account: 'acme',
    ...claims,
  });
  return `${header}.${payload}.signature`;
};

const WhereAmI = () => {
  const location = useLocation();
  return <div data-testid="pathname">{location.pathname}</div>;
};

describe('the sign-in of the console', () => {
  /** Every path the application asked the service for. */
  let askedPaths: string[] = [];

  beforeEach(() => {
    askedPaths = [];
    useAuthStore.getState().logout();
    useUIStore.getState().clearNotifications();
    server.events.on('request:start', ({ request }) => {
      askedPaths.push(new URL(request.url).pathname);
    });
  });

  afterEach(() => {
    server.events.removeAllListeners();
    useAuthStore.getState().logout();
    useUIStore.getState().clearNotifications();
  });

  /** Types the credential and offers it to the service. */
  const offer = async (credential: string) => {
    await userEvent.type(screen.getByLabelText('Access token'), credential);
    await userEvent.click(screen.getByRole('button', { name: 'Sign in' }));
  };

  it('opens the session only when the service accepts the credential', async () => {
    const credential = aCredential();
    let observed: string | null = null;

    server.use(
      http.get('/api/v1/account/usage', ({ request }) => {
        observed = request.headers.get('authorization');
        return HttpResponse.json({ account: 'acme' });
      })
    );

    render(
      <MemoryRouter initialEntries={['/login']}>
        <Login />
        <WhereAmI />
      </MemoryRouter>
    );

    await offer(credential);

    await waitFor(() => {
      expect(useAuthStore.getState().isAuthenticated).toBe(true);
      expect(
        screen.getByRole('button', { name: 'Sign in' })
      ).toBeInTheDocument();
    });

    expect(useAuthStore.getState().token).toBe(credential);
    expect(useAuthStore.getState().user?.id).toBe(
      'hrn:hodei:iam::acme:User/alice'
    );
    expect(observed).toBe(`Bearer ${credential}`);
  });

  it('opens no session when the service refuses the credential', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json(
          { error: 'unauthorized', message: 'unauthorized' },
          { status: 401 }
        )
      )
    );

    render(
      <MemoryRouter initialEntries={['/login']}>
        <Login />
        <WhereAmI />
      </MemoryRouter>
    );

    await offer(aCredential());

    await waitFor(() => {
      expect(useUIStore.getState().notifications).not.toHaveLength(0);
      expect(
        screen.getByRole('button', { name: 'Sign in' })
      ).toBeInTheDocument();
    });

    const state = useAuthStore.getState();
    expect(state.isAuthenticated).toBe(false);
    expect(state.token).toBeNull();
    expect(state.user).toBeNull();
    expect(screen.getByTestId('pathname')).toHaveTextContent('/login');
  });

  it('never asks a route that the service does not serve', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );

    render(
      <MemoryRouter initialEntries={['/login']}>
        <Login />
        <WhereAmI />
      </MemoryRouter>
    );

    await offer(aCredential());

    await waitFor(() => {
      expect(useAuthStore.getState().isAuthenticated).toBe(true);
      expect(
        screen.getByRole('button', { name: 'Sign in' })
      ).toBeInTheDocument();
    });

    expect(askedPaths).toEqual(['/api/v1/account/usage']);
  });

  it('keeps the credential out of localStorage', async () => {
    const credential = aCredential();
    const storage = globalThis.localStorage.setItem as Mock;
    storage.mockClear();

    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );

    render(
      <MemoryRouter initialEntries={['/login']}>
        <Login />
        <WhereAmI />
      </MemoryRouter>
    );

    await offer(credential);

    await waitFor(() => {
      expect(useAuthStore.getState().isAuthenticated).toBe(true);
      expect(
        screen.getByRole('button', { name: 'Sign in' })
      ).toBeInTheDocument();
    });

    const written = storage.mock.calls
      .map(call => String(call[1]))
      .filter(value => value.includes(credential));
    expect(written).toEqual([]);
  });

  // The router also matches '/login/' and '/LOGIN' against this page, so
  // a return-to spelled either way is this page itself and sign-in falls
  // back to the default destination instead of landing back here (HSP-513).
  it.each(['/login/', '/LOGIN'])(
    'falls back to the default destination when the return-to is %s',
    async returnTo => {
      server.use(
        http.get('/api/v1/account/usage', () =>
          HttpResponse.json({ account: 'acme' })
        )
      );

      render(
        <MemoryRouter
          initialEntries={[
            { pathname: '/login', state: { from: { pathname: returnTo } } },
          ]}
        >
          <Login />
          <WhereAmI />
        </MemoryRouter>
      );

      await offer(aCredential());

      await waitFor(() => {
        expect(useAuthStore.getState().isAuthenticated).toBe(true);
        expect(screen.getByTestId('pathname').textContent).toBe('/');
      });
    }
  );
});
