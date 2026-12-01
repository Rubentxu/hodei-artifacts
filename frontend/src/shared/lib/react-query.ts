import axios from 'axios';
import { QueryClient } from '@tanstack/react-query';
import { useAuthStore } from '@/shared/stores/auth.store';

const extractErrorStatus = (error: unknown): number | undefined => {
  if (typeof error !== 'object' || error === null) {
    return undefined;
  }
  const candidate = error as {
    status?: unknown;
    response?: { status?: unknown };
  };
  if (typeof candidate.status === 'number') {
    return candidate.status;
  }
  if (typeof candidate.response?.status === 'number') {
    return candidate.response.status;
  }
  return undefined;
};

const shouldRetryRequest = (
  failureCount: number,
  error: unknown,
  maxRetries: number
): boolean => {
  if (axios.isCancel(error)) {
    return false;
  }
  const status = extractErrorStatus(error);
  if (status !== undefined && status >= 400 && status < 500) {
    return false;
  }
  return failureCount < maxRetries;
};

// Single application-wide QueryClient instance shared by console and legacy routes
export const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      // Time in milliseconds after data is considered stale
      staleTime: 5 * 60 * 1000, // 5 minutes
      // Time in milliseconds that unused/inactive cache data remains in memory
      gcTime: 10 * 60 * 1000, // 10 minutes (formerly cacheTime)
      // Retry failed requests (never retry cancellations or 4xx errors)
      retry: (failureCount, error) =>
        shouldRetryRequest(failureCount, error, 3),
      // Retry delay (exponential backoff)
      retryDelay: attemptIndex => Math.min(1000 * 2 ** attemptIndex, 30000),
      // Refetch on window focus
      refetchOnWindowFocus: true,
      // Refetch on reconnect
      refetchOnReconnect: true,
      // Refetch on mount if data is stale
      refetchOnMount: true,
    },
    mutations: {
      // Retry failed mutations only on transient non-4xx, non-cancelled errors
      retry: (failureCount, error) =>
        shouldRetryRequest(failureCount, error, 1),
      // Retry delay for mutations
      retryDelay: 1000,
    },
  },
});

const isolatedClients = new WeakSet<QueryClient>();

const clearQueryStateForSessionChange = (
  client: QueryClient,
  refetchActiveObservers: boolean
): void => {
  void client.cancelQueries();
  client.getMutationCache().clear();

  for (const query of client.getQueryCache().getAll()) {
    if (query.getObserversCount() === 0) {
      client.removeQueries({ queryKey: query.queryKey, exact: true });
    } else {
      query.setState({
        data: undefined,
        dataUpdatedAt: 0,
        error: null,
        errorUpdatedAt: 0,
        status: 'pending',
        fetchStatus: 'idle',
      });
    }
  }

  if (refetchActiveObservers) {
    void client.resetQueries({ type: 'active' });
  }
};

/**
 * Cancels in-flight queries and evicts all cached query and mutation state
 * whenever the auth session epoch advances (login, logout, or principal/token switch).
 */
export const attachQueryClientSessionIsolation = (
  client: QueryClient
): (() => void) => {
  if (isolatedClients.has(client)) {
    return () => {};
  }
  isolatedClients.add(client);

  let lastEpoch = useAuthStore.getState().sessionEpoch;
  const unsubscribe = useAuthStore.subscribe(nextState => {
    if (nextState.sessionEpoch !== lastEpoch) {
      lastEpoch = nextState.sessionEpoch;
      clearQueryStateForSessionChange(client, nextState.isAuthenticated);
    }
  });

  return () => {
    unsubscribe();
    isolatedClients.delete(client);
  };
};

// Always isolate the singleton QueryClient across auth transitions
attachQueryClientSessionIsolation(queryClient);

// Query invalidation helpers
export const invalidateQueries = {
  // Invalidate all queries
  all: () => queryClient.invalidateQueries(),

  // Invalidate specific query patterns
  users: () => queryClient.invalidateQueries({ queryKey: ['users'] }),
  user: (id: string) =>
    queryClient.invalidateQueries({ queryKey: ['users', id] }),

  repositories: () =>
    queryClient.invalidateQueries({ queryKey: ['repositories'] }),
  repository: (id: string) =>
    queryClient.invalidateQueries({ queryKey: ['repositories', id] }),

  artifacts: () => queryClient.invalidateQueries({ queryKey: ['artifacts'] }),
  artifact: (id: string) =>
    queryClient.invalidateQueries({ queryKey: ['artifacts', id] }),

  search: () => queryClient.invalidateQueries({ queryKey: ['search'] }),
};

// Cache management helpers
export const cacheHelpers = {
  // Cancel in-flight queries and clear all cache (notifying active observers)
  clear: () => {
    clearQueryStateForSessionChange(queryClient, false);
  },

  // Remove specific queries from cache
  remove: (queryKey: any[]) => queryClient.removeQueries({ queryKey }),

  // Get cached data
  getData: <T>(queryKey: any[]): T | undefined => {
    return queryClient.getQueryData<T>(queryKey);
  },

  // Set cached data
  setData: <T>(queryKey: any[], data: T) => {
    queryClient.setQueryData<T>(queryKey, data);
  },

  // Prefetch data
  prefetch: async (queryKey: any[], queryFn: () => Promise<any>) => {
    await queryClient.prefetchQuery({
      queryKey,
      queryFn,
    });
  },
};
