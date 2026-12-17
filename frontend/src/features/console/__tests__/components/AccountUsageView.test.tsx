/**
 * Account usage and quota view tests.
 *
 * Verifies AC1 (authoritative server response), AC2 (null/unconfigured limits
 * vs 0), AC3 (403/5xx/unavailable never renders as 0 usage), AC4 (query key
 * scoped by principal/session), and Overview reuse of the same query hook.
 */

import { http, HttpResponse, delay } from 'msw';
import { act, screen, waitFor } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, describe, expect, expectTypeOf, it } from 'vitest';

import Dashboard from '@/pages/Dashboard/Dashboard';
import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';
import type { paths } from '@/shared/types/api-contract.generated';

import { accountUsage } from '../../api/consoleApi';
import { AccountUsageSummary } from '../../components/AccountUsageSummary';
import { AccountUsageView } from '../../components/AccountUsageView';

type CanonicalUsageResponse =
  paths['/api/v1/account/usage']['get']['responses'][200]['content']['application/json'];

const baseUsage: CanonicalUsageResponse = {
  account: 'acct-alpha',
  stored_bytes: 2048,
  in_flight_bytes: 512,
  active_uploads: 2,
  limits: {
    max_stored_bytes_per_account: 1048576,
    max_concurrent_uploads_per_account: 5,
    retry_after_secs: 30,
  },
  accounting: {
    durable_storage: {
      authority: 'in-process',
      durable: false,
      stored_bytes: 2048,
      limit: 1048576,
    },
    in_flight: {
      authority: 'in-process',
      durable: false,
      bytes: 512,
    },
    session_counters: {
      authority: 'in-process',
      durable: false,
      active_uploads: 2,
      note: 'the counters of this process: rate shaping, not accounting',
    },
  },
  note: 'this deployment has no durable quota authority: the ledger is in memory and rate-shaping, a restart forgets it, and it is not a billing book',
};

describe('AccountUsageView', () => {
  it('uses the canonical response type for the account usage producer', () => {
    expectTypeOf<Awaited<ReturnType<typeof accountUsage>>>().toEqualTypeOf<CanonicalUsageResponse>();
  });

  afterEach(() => {
    useAuthStore.getState().logout();
  });

  it('does not render 0 usage while loading', async () => {
    server.use(
      http.get('/api/v1/account/usage', async () => {
        await delay('infinite');
        return HttpResponse.json({});
      })
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(
      await screen.findByText('Loading account usage…')
    ).toBeInTheDocument();
    expect(screen.queryByTestId('stored-bytes-value')).not.toBeInTheDocument();
    expect(screen.queryByText('0 B')).not.toBeInTheDocument();
  });

  it('displays authoritative usage and configured limits from the server', async () => {
    server.use(
      http.get('/api/v1/account/usage', () => HttpResponse.json(baseUsage))
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByText('acct-alpha')).toBeInTheDocument();
    expect(screen.getByText('Stored bytes in this process')).toBeInTheDocument();
    expect(screen.queryByText('Stored bytes')).not.toBeInTheDocument();
    expect(screen.getByTestId('stored-bytes-value')).toHaveTextContent('2 KB');
    expect(screen.getByTestId('in-flight-bytes-value')).toHaveTextContent(
      '512 B'
    );
    expect(screen.getByTestId('storage-limit-value')).toHaveTextContent('1 MB');
    expect(screen.getByTestId('active-uploads-value')).toHaveTextContent('2');
    expect(screen.getByTestId('upload-limit-value')).toHaveTextContent('5');
    expect(screen.getByText('30s')).toBeInTheDocument();
    expect(screen.getByText(baseUsage.note)).toBeInTheDocument();
    // HSP-519: without a durable authority the page must say which
    // process holds the counter, or an immediate 0 after an upload
    // reads like a delay that does not exist.
    expect(
      screen.getByText(/counted only by the process that served each upload/)
    ).toBeInTheDocument();
  });

  it('does not warn about per-process counters when a durable authority keeps them', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json<CanonicalUsageResponse>({
          ...baseUsage,
          accounting: {
            ...baseUsage.accounting,
            durable_storage: {
              ...baseUsage.accounting.durable_storage,
              authority: 'the-test-authority',
              durable: true,
            },
          },
        })
      )
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByText('acct-alpha')).toBeInTheDocument();
    expect(screen.getByText('Stored bytes')).toBeInTheDocument();
    expect(
      screen.queryByText('Stored bytes in this process')
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/counted only by the process that served each upload/)
    ).not.toBeInTheDocument();
  });

  it('distinguishes null/unconfigured limits from zero limits', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json<CanonicalUsageResponse>({
          ...baseUsage,
          stored_bytes: 0,
          in_flight_bytes: 0,
          active_uploads: 0,
          limits: {
            max_stored_bytes_per_account: null,
            max_concurrent_uploads_per_account: null,
            retry_after_secs: 15,
          },
          accounting: {
            durable_storage: {
              ...baseUsage.accounting.durable_storage,
              stored_bytes: 0,
              limit: null,
            },
            in_flight: { ...baseUsage.accounting.in_flight, bytes: 0 },
            session_counters: {
              ...baseUsage.accounting.session_counters,
              active_uploads: 0,
            },
          },
        })
      )
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByTestId('storage-limit-value')).toHaveTextContent(
      'No limit configured'
    );
    expect(screen.getByTestId('upload-limit-value')).toHaveTextContent(
      'No limit configured'
    );
    expect(
      screen.queryByText(/Unlimited \/ Not configured/)
    ).not.toBeInTheDocument();
    expect(screen.getByTestId('stored-bytes-value')).toHaveTextContent('0 B');
  });

  it('renders zero limits explicitly as 0 rather than unlimited', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json<CanonicalUsageResponse>({
          ...baseUsage,
          stored_bytes: 0,
          in_flight_bytes: 0,
          active_uploads: 0,
          limits: {
            max_stored_bytes_per_account: 0,
            max_concurrent_uploads_per_account: 0,
            retry_after_secs: 60,
          },
          accounting: {
            durable_storage: {
              ...baseUsage.accounting.durable_storage,
              stored_bytes: 0,
              limit: 0,
            },
            in_flight: { ...baseUsage.accounting.in_flight, bytes: 0 },
            session_counters: {
              ...baseUsage.accounting.session_counters,
              active_uploads: 0,
            },
          },
        })
      )
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByTestId('storage-limit-value')).toHaveTextContent(
      '0 B'
    );
    expect(screen.getByTestId('upload-limit-value')).toHaveTextContent('0');
    expect(
      screen.queryByText(/Unlimited \/ Not configured/)
    ).not.toBeInTheDocument();
    expect(screen.queryByText(/No limit configured/)).not.toBeInTheDocument();
  });

  it('shows permission error on 403 and never renders 0 usage', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json(
          { error: 'permission', message: 'forbidden' },
          { status: 403 }
        )
      )
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    expect(screen.queryByTestId('stored-bytes-value')).not.toBeInTheDocument();
    expect(screen.queryByText('0 B')).not.toBeInTheDocument();
  });

  it('shows unavailable error on 503 and never renders 0 usage', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json(
          { error: 'unavailable', message: 'the usage is not available' },
          { status: 503 }
        )
      )
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The service cannot answer right now'
    );
    expect(screen.queryByTestId('stored-bytes-value')).not.toBeInTheDocument();
    expect(screen.queryByText('0 B')).not.toBeInTheDocument();
  });

  it('shows network failure as unavailable and never renders 0 usage', async () => {
    server.use(http.get('/api/v1/account/usage', () => HttpResponse.error()));

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The service cannot answer right now'
    );
    expect(screen.queryByTestId('stored-bytes-value')).not.toBeInTheDocument();
    expect(screen.queryByText('0 B')).not.toBeInTheDocument();
  });

  it('shows error on 500 and never renders 0 usage', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ error: 'internal' }, { status: 500 })
      )
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The decision could not be taken'
    );
    expect(screen.queryByTestId('stored-bytes-value')).not.toBeInTheDocument();
    expect(screen.queryByText('0 B')).not.toBeInTheDocument();
  });

  it('scopes the query key by principal so switching accounts does not leak cached data', async () => {
    server.use(
      http.get('/api/v1/account/usage', ({ request }) => {
        const auth = request.headers.get('authorization');
        if (auth === 'Bearer token-beta') {
          return HttpResponse.json<CanonicalUsageResponse>({
            ...baseUsage,
            account: 'acct-beta',
            stored_bytes: 4096,
            accounting: {
              ...baseUsage.accounting,
              durable_storage: {
                ...baseUsage.accounting.durable_storage,
                stored_bytes: 4096,
              },
            },
          });
        }
        return HttpResponse.json(baseUsage);
      })
    );

    useAuthStore.getState().login(
      {
        id: 'principal-alpha',
        email: 'alpha@example.com',
        name: 'Alpha',
        role: 'user',
        createdAt: '2026-01-01T00:00:00Z',
      },
      'token-alpha'
    );

    render(
      <MemoryRouter>
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findByText('acct-alpha')).toBeInTheDocument();
    expect(screen.getByTestId('stored-bytes-value')).toHaveTextContent('2 KB');

    act(() => {
      useAuthStore.getState().login(
        {
          id: 'principal-beta',
          email: 'beta@example.com',
          name: 'Beta',
          role: 'user',
          createdAt: '2026-01-01T00:00:00Z',
        },
        'token-beta'
      );
    });

    await waitFor(() => {
      expect(screen.getByText('acct-beta')).toBeInTheDocument();
    });
    expect(screen.getByTestId('stored-bytes-value')).toHaveTextContent('4 KB');
  });

  it('reuses the same principal-scoped query between the Dashboard summary and account usage details', async () => {
    let requestCount = 0;
    server.use(
      http.get('/api/v1/account/usage', () => {
        requestCount += 1;
        return HttpResponse.json(baseUsage);
      })
    );

    render(
      <MemoryRouter>
        <AccountUsageSummary />
        <AccountUsageView />
      </MemoryRouter>
    );

    expect(await screen.findAllByText('acct-alpha')).toHaveLength(2);
    expect(requestCount).toBe(1);
    expect(screen.getByRole('link', { name: 'View details' })).toHaveAttribute(
      'href',
      '/console/usage'
    );
  });

  it('renders AccountUsageSummary inside Dashboard Overview without falling back to 0 on error', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json(
          { error: 'unavailable', message: 'the usage is not available' },
          { status: 503 }
        )
      )
    );

    render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );

    expect(
      await screen.findByText('Account Usage & Quotas')
    ).toBeInTheDocument();
    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The service cannot answer right now'
    );
  });
});
