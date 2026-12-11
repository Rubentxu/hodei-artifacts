import { screen } from '@testing-library/react';
import { http, HttpResponse } from 'msw';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it } from 'vitest';
import { render } from '@/shared/test/test-utils';
import { server } from '@/shared/test/mocks/server';
import Dashboard from './Dashboard';

describe('Dashboard', () => {
  it('shows authoritative account usage and only navigable registry actions', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({
          account: 'real-account',
          stored_bytes: 2048,
          in_flight_bytes: 0,
          active_uploads: 2,
          limits: {
            max_stored_bytes_per_account: null,
            max_concurrent_uploads_per_account: null,
            retry_after_secs: 30,
          },
        })
      )
    );
    render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );
    expect(await screen.findByText('real-account')).toBeInTheDocument();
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
      screen.getByText(/statistics are not available/)
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/spring-boot-configs|npm-public|\+12%|\+23%/)
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole('button', {
        name: /upload artifact|create repository|manage users/i,
      })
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
