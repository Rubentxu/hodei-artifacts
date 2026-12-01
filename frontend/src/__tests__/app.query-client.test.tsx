import { act, render, screen } from '@testing-library/react';
import { useQueryClient, type QueryClient } from '@tanstack/react-query';
import { createMemoryRouter } from 'react-router-dom';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  cacheHelpers,
  queryClient as sharedQueryClient,
} from '@/shared/lib/react-query';
import { useAuthStore } from '@/shared/stores/auth.store';
import type { User } from '@/shared/types';

const holder = vi.hoisted(() => ({
  mountedQueryClient: null as QueryClient | null,
}));

vi.mock('@/router', () => {
  const ProbePage = () => {
    holder.mountedQueryClient = useQueryClient();
    return <div data-testid="app-probe">App Probe</div>;
  };
  return {
    router: createMemoryRouter([{ path: '/', element: <ProbePage /> }], {
      initialEntries: ['/'],
    }),
  };
});

import App from '@/App';

const userA: User = {
  id: 'principal-a',
  email: 'alice@example.org',
  name: 'Alice',
  role: 'admin',
  createdAt: '2026-01-01T00:00:00Z',
};

describe('App QueryClient unification', () => {
  afterEach(() => {
    holder.mountedQueryClient = null;
    act(() => {
      useAuthStore.getState().logout();
    });
    sharedQueryClient.clear();
  });

  it('mounts the single shared QueryClient so cacheHelpers and session transitions act on the live cache', async () => {
    render(<App />);
    expect(await screen.findByTestId('app-probe')).toBeInTheDocument();

    // App must provide the exact singleton QueryClient from shared/lib/react-query.ts.
    expect(holder.mountedQueryClient).toBe(sharedQueryClient);

    act(() => {
      useAuthStore.getState().login(userA, 'token-a');
    });

    holder.mountedQueryClient!.setQueryData(['repositories'], ['repo-a']);
    expect(cacheHelpers.getData<string[]>(['repositories'])).toEqual([
      'repo-a',
    ]);

    cacheHelpers.clear();
    expect(
      holder.mountedQueryClient!.getQueryData(['repositories'])
    ).toBeUndefined();

    holder.mountedQueryClient!.setQueryData(['users'], ['alice']);
    act(() => {
      useAuthStore.getState().logout();
    });
    expect(holder.mountedQueryClient!.getQueryData(['users'])).toBeUndefined();
  });
});
