import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { http, HttpResponse } from 'msw';
import { MemoryRouter, useRoutes } from 'react-router-dom';
import { afterEach, describe, expect, it } from 'vitest';
import { routeConfig } from '@/router';
import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';

const Routes = () => useRoutes(routeConfig);

describe('IAM policy navigation with independent permissions', () => {
  afterEach(() => act(() => useAuthStore.getState().logout()));
  it('navigates from overview when list is denied, creates only after POST succeeds, and keeps admin closed', async () => {
    let creates = 0;
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({
          account: 'acme',
          stored_bytes: 0,
          in_flight_bytes: 0,
          active_uploads: 0,
          limits: {
            max_stored_bytes_per_account: null,
            max_concurrent_uploads_per_account: null,
            retry_after_secs: 1,
          },
          accounting: {
            durable_storage: {
              authority: 'in-process',
              durable: false,
              stored_bytes: 0,
              limit: null,
            },
            in_flight: { authority: 'in-process', durable: false, bytes: 0 },
            session_counters: {
              authority: 'in-process',
              durable: false,
              active_uploads: 0,
              note: 'the counters of this process: rate shaping, not accounting',
            },
          },
          note: 'this deployment has no durable quota authority: the ledger is in memory and rate-shaping, a restart forgets it, and it is not a billing book',
        })
      ),
      http.get(
        '/api/v1/iam/policies',
        () => new HttpResponse(null, { status: 403 })
      ),
      http.post('/api/v1/iam/policies', async ({ request }) => {
        expect(await request.json()).toMatchObject({
          policy_id: 'sample',
          policy_content: 'permit;',
        });
        creates++;
        return HttpResponse.json({
          hrn: 'policy-hrn',
          content: 'permit;',
          description: null,
        });
      })
    );
    act(() =>
      useAuthStore.getState().login(
        {
          id: 'alice',
          name: 'Alice',
          email: '',
          role: 'unknown',
          createdAt: '',
        },
        'token'
      )
    );
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <MemoryRouter initialEntries={['/']}>
          <Routes />
        </MemoryRouter>
      </QueryClientProvider>
    );
    fireEvent.click(
      await screen.findByRole('link', { name: 'IAM access policies' })
    );
    await screen.findByRole('heading', { name: 'Access Policies' });
    expect(await screen.findByRole('alert')).toHaveTextContent('permission');
    fireEvent.change(screen.getByLabelText('Policy ID'), {
      target: { value: 'sample' },
    });
    fireEvent.change(screen.getByLabelText('Cedar content'), {
      target: { value: 'permit;' },
    });
    fireEvent.click(screen.getByRole('button', { name: /^Create$/ }));
    expect(await screen.findByRole('status')).toHaveTextContent(
      'IAM policy created'
    );
    expect(creates).toBe(1);
    await act(async () => {
      await useAuthStore.getState().probeAdministrativeCapability();
    });
    await waitFor(() =>
      expect(useAuthStore.getState().administrativeCapability).toBe('denied')
    );
  });
});
