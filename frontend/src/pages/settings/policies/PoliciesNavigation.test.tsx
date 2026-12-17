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
import { afterEach, describe, expect, it, vi } from 'vitest';
import { routeConfig } from '@/router';
import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';

vi.mock('@/pages/Dashboard', () => ({ Dashboard: () => <div>Overview</div> }));
const Routes = () => useRoutes(routeConfig);

describe('IAM policy navigation without permission', () => {
  afterEach(() => act(() => useAuthStore.getState().logout()));
  it('navigates from overview when list is denied, offers no creation, and keeps admin closed', async () => {
    let creates = 0;
    server.use(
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
    expect(
      screen.getByText(/do not have permission to manage IAM policies/)
    ).toBeInTheDocument();
    expect(screen.queryByLabelText('Policy ID')).toBeNull();
    expect(screen.queryByLabelText('Cedar content')).toBeNull();
    expect(screen.queryByRole('button', { name: /^Create$/ })).toBeNull();
    expect(screen.queryByRole('status')).toBeNull();
    expect(creates).toBe(0);
    await act(async () => {
      await useAuthStore.getState().probeAdministrativeCapability();
    });
    await waitFor(() =>
      expect(useAuthStore.getState().administrativeCapability).toBe('denied')
    );
  });
});
