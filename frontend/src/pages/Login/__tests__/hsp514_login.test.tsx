/**
 * The sign-in page says where the token comes from (HSP-514).
 *
 * There is no sign-up and no token page in this console: in a real
 * deployment the administrator who operates it issues the access token
 * for an account, so the page names that administrator and the next
 * step for someone who has no token yet. A refused token keeps the
 * clear refusal it already had.
 */
import { http, HttpResponse } from 'msw';
import { screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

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

describe('the first screen of the sign-in page', () => {
  beforeEach(() => {
    useAuthStore.getState().logout();
    useUIStore.getState().clearNotifications();
  });

  afterEach(() => {
    useAuthStore.getState().logout();
    useUIStore.getState().clearNotifications();
  });

  it('explains who issues the token and the next step without one', () => {
    render(
      <MemoryRouter initialEntries={['/login']}>
        <Login />
      </MemoryRouter>
    );

    expect(
      screen.getByText(/administrator who operates this deployment/)
    ).toBeInTheDocument();
    expect(
      screen.getByText(/ask that administrator for it/)
    ).toBeInTheDocument();
  });

  it('keeps the clear refusal when the service rejects the token', async () => {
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
      </MemoryRouter>
    );

    await userEvent.type(screen.getByLabelText('Access token'), aCredential());
    await userEvent.click(screen.getByRole('button', { name: 'Sign in' }));

    await waitFor(() => {
      expect(useUIStore.getState().notifications).toHaveLength(1);
    });
    expect(useUIStore.getState().notifications[0]).toMatchObject({
      type: 'error',
      title: 'Sign in failed',
      message: 'The service did not accept this access token.',
    });
    expect(useAuthStore.getState().isAuthenticated).toBe(false);
  });
});
