import { screen } from '@testing-library/react';
import { http, HttpResponse } from 'msw';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it } from 'vitest';
import { render } from '@/shared/test/test-utils';
import { server } from '@/shared/test/mocks/server';
import type { paths } from '@/shared/types/api-contract.generated';
import Dashboard from './Dashboard';

type CanonicalUsageResponse =
  paths['/api/v1/account/usage']['get']['responses'][200]['content']['application/json'];

describe('Dashboard', () => {
  it('shows authoritative account usage and only navigable registry actions', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json<CanonicalUsageResponse>({
          account: 'real-account',
          stored_bytes: 2048,
          in_flight_bytes: 0,
          active_uploads: 2,
          limits: {
            max_stored_bytes_per_account: null,
            max_concurrent_uploads_per_account: null,
            retry_after_secs: 30,
          },
          accounting: {
            durable_storage: {
              authority: 'in-process',
              durable: false,
              stored_bytes: 2048,
              limit: null,
            },
            in_flight: {
              authority: 'in-process',
              durable: false,
              bytes: 0,
            },
            session_counters: {
              authority: 'in-process',
              durable: false,
              active_uploads: 2,
              note: 'the counters of this process: rate shaping, not accounting',
            },
          },
          note: 'this deployment has no durable quota authority: the ledger is in memory and rate-shaping, a restart forgets it, and it is not a billing book',
        })
      )
    );
    render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );
    expect(await screen.findByText('real-account')).toBeInTheDocument();
    expect(screen.getByText('Stored in this process')).toBeInTheDocument();
    expect(screen.queryByText('Stored')).not.toBeInTheDocument();
    expect(
      screen.getByText(/counted only by the process that served each upload/)
    ).toBeInTheDocument();
    expect(screen.getByRole('link', { name: 'Repositories' })).toHaveAttribute(
      'href',
      '/console/repositories'
    );
    expect(
      screen.getByRole('link', { name: 'Browse artifacts' })
    ).toHaveAttribute('href', '/console/browse');
    expect(screen.getByRole('link', { name: 'View details' })).toHaveAttribute(
      'href',
      '/console/usage'
    );
    expect(
      screen.getByRole('heading', { name: 'Access management' })
    ).toBeInTheDocument();
    expect(
      screen.getByRole('link', { name: 'IAM access policies' })
    ).toHaveAttribute('href', '/settings/policies');
    expect(
      screen.getByText(/statistics are not available/)
    ).toBeInTheDocument();
    expect(screen.getAllByText(/No limit configured/).length).toBeGreaterThan(
      0
    );
    expect(
      screen.queryByText(/Unlimited \/ Not configured/)
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/spring-boot-configs|npm-public|\+12%|\+23%/)
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole('button', {
        name: /upload artifact|create repository|manage users/i,
      })
    ).not.toBeInTheDocument();
  });

  it('gives every dashboard link a 24px minimum touch target height', async () => {
    render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );

    // WCAG 2.5.8 asks for at least 24 CSS px; jsdom cannot measure
    // layout, so the contract pinned here is the class pair that the
    // browser turns into that height (min-h-6 = 1.5rem), the same
    // pattern the browse results use. Pixel measurement lives in the
    // Playwright lane.
    const expected: Array<[string, string]> = [
      ['IAM access policies', '/settings/policies'],
      ['View details', '/console/usage'],
      ['Repositories', '/console/repositories'],
      ['Browse artifacts', '/console/browse'],
      ['Account activity', '/console/activity'],
    ];
    for (const [name, href] of expected) {
      const link = screen.getByRole('link', { name });
      expect(link).toHaveAttribute('href', href);
      expect(link.classList.contains('min-h-6')).toBe(true);
      expect(link.classList.contains('inline-flex')).toBe(true);
    }
  });

  it('does not warn about per-process counters when a durable authority keeps them', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json<CanonicalUsageResponse>({
          account: 'real-account',
          stored_bytes: 2048,
          in_flight_bytes: 0,
          active_uploads: 2,
          limits: {
            max_stored_bytes_per_account: null,
            max_concurrent_uploads_per_account: null,
            retry_after_secs: 30,
          },
          accounting: {
            durable_storage: {
              authority: 'the-test-authority',
              durable: true,
              stored_bytes: 2048,
              limit: null,
            },
            in_flight: {
              authority: 'in-process',
              durable: false,
              bytes: 0,
            },
            session_counters: {
              authority: 'in-process',
              durable: false,
              active_uploads: 2,
              note: 'the counters of this process: rate shaping, not accounting',
            },
          },
          note: 'this deployment has no durable quota authority: the ledger is in memory and rate-shaping, a restart forgets it, and it is not a billing book',
        })
      )
    );
    render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );
    expect(await screen.findByText('real-account')).toBeInTheDocument();
    expect(screen.getByText('Stored')).toBeInTheDocument();
    expect(
      screen.queryByText('Stored in this process')
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/counted only by the process that served each upload/)
    ).not.toBeInTheDocument();
  });

  it('reports an unavailable usage service instead of invented usage', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ message: 'unavailable' }, { status: 503 })
      )
    );
    render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );
    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The service cannot answer right now'
    );
    expect(screen.queryByText('0 B')).not.toBeInTheDocument();
    expect(
      screen.getByRole('link', { name: 'Repositories' })
    ).toBeInTheDocument();
  });
});
