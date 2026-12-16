import axios, { AxiosError, type InternalAxiosRequestConfig } from 'axios';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  apiClient,
  apiService,
  setApiRedirectHandler,
} from '@/shared/api/client';
import { cacheHelpers, queryClient } from '@/shared/lib/react-query';
import { useAuthStore } from '@/shared/stores/auth.store';
import type { ApiError, User } from '@/shared/types';
import iamBadRequestWire from './fixtures/iam-bad-request.wire.json';

const principalA: User = {
  id: 'principal-a',
  email: 'alice@example.org',
  name: 'Alice',
  role: 'admin',
  createdAt: '2026-01-01T00:00:00Z',
};

const principalB: User = {
  id: 'principal-b',
  email: 'bob@example.org',
  name: 'Bob',
  role: 'user',
  createdAt: '2026-01-01T00:00:00Z',
};

const createDeferred = <T>() => {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

const makeHttpError = (
  config: InternalAxiosRequestConfig,
  status: number,
  data: unknown,
  headers: Record<string, string> = {}
): AxiosError =>
  new AxiosError(
    `Request failed with status code ${status}`,
    AxiosError.ERR_BAD_REQUEST,
    config,
    undefined,
    {
      status,
      statusText: String(status),
      headers,
      config,
      data,
    }
  );

const sentRequestId = (
  config: InternalAxiosRequestConfig
): string | undefined => {
  const headers = config.headers as unknown as
    | { get?: (name: string) => unknown }
    | undefined;
  const value = headers?.get?.('x-request-id');
  return typeof value === 'string' ? value : undefined;
};

const correlationOf = (error: unknown): string | undefined =>
  (error as { correlationId?: string }).correlationId;

describe('shared api client session isolation & error handling', () => {
  const redirectSpy = vi.fn<(path: string) => void>();

  beforeEach(() => {
    redirectSpy.mockReset();
    setApiRedirectHandler(redirectSpy);
    useAuthStore.getState().logout();
    queryClient.clear();
  });

  afterEach(() => {
    setApiRedirectHandler(undefined);
    useAuthStore.getState().logout();
    queryClient.clear();
  });

  it('does NOT evict active session B when a late 401 arrives from session A', async () => {
    const adapterStarted = createDeferred<void>();
    const lateErrorA = createDeferred<never>();
    let capturedAuthHeader: string | undefined;

    useAuthStore.getState().login(principalA, 'token-a');

    // Use a per-request adapter that delivers a late 401 even after the
    // session switches to B, verifying the response-interceptor epoch guard.
    const requestA = apiClient.get('/repositories', {
      adapter: config => {
        capturedAuthHeader = String(config.headers?.Authorization ?? '');
        adapterStarted.resolve();
        return lateErrorA.promise.catch(() => {
          throw makeHttpError(config, 401, { message: 'token-a expired' });
        });
      },
    });

    // Wait until session A's request has actually been stamped and dispatched.
    await adapterStarted.promise;

    // Switch to principal B while session A's request is still in flight.
    useAuthStore.getState().login(principalB, 'token-b');

    // Deliver the late 401 from session A after session B is already active.
    lateErrorA.reject(new Error('deliver-late-401'));

    let caughtError: unknown;
    try {
      await requestA;
    } catch (error) {
      caughtError = error;
    }

    expect(capturedAuthHeader).toBe('Bearer token-a');
    expect(axios.isCancel(caughtError)).toBe(true);

    // Session B must remain authenticated and no redirect to /login may happen.
    const state = useAuthStore.getState();
    expect(state.isAuthenticated).toBe(true);
    expect(state.user?.id).toBe('principal-b');
    expect(state.token).toBe('token-b');
    expect(redirectSpy).not.toHaveBeenCalled();
  });

  it('rejects a late 200 response from session A after switching to session B', async () => {
    const adapterStarted = createDeferred<void>();
    const lateResponseA = createDeferred<void>();

    useAuthStore.getState().login(principalA, 'token-a');

    const requestA = apiClient.get('/repositories', {
      adapter: async config => {
        adapterStarted.resolve();
        await lateResponseA.promise;
        return {
          status: 200,
          statusText: 'OK',
          headers: {},
          config,
          data: { items: ['alpha-only'] },
        };
      },
    });

    await adapterStarted.promise;

    useAuthStore.getState().login(principalB, 'token-b');
    lateResponseA.resolve();

    let caughtError: unknown;
    try {
      await requestA;
    } catch (error) {
      caughtError = error;
    }

    expect(axios.isCancel(caughtError)).toBe(true);
    expect(useAuthStore.getState().user?.id).toBe('principal-b');
    expect(redirectSpy).not.toHaveBeenCalled();
  });

  it('logs out, clears the shared QueryClient, and redirects once on a current-session 401', async () => {
    useAuthStore.getState().login(principalA, 'token-a');
    cacheHelpers.setData(['repositories'], { items: ['alpha-cached'] });

    const first401 = createDeferred<void>();
    const second401 = createDeferred<void>();

    const req1 = apiClient.get('/repositories', {
      adapter: async config => {
        await first401.promise;
        throw makeHttpError(config, 401, { message: 'Session expired' });
      },
    });
    const req2 = apiClient.get('/users', {
      adapter: async config => {
        await second401.promise;
        throw makeHttpError(config, 401, { message: 'Session expired' });
      },
    });

    first401.resolve();
    const firstResult = await req1.catch(err => err);
    second401.resolve();
    const secondResult = await req2.catch(err => err);

    expect(firstResult).toMatchObject<ApiError>({
      status: 401,
      code: 'UNAUTHORIZED',
      message: 'Session expired',
    });
    expect(axios.isCancel(secondResult)).toBe(true);

    expect(useAuthStore.getState().isAuthenticated).toBe(false);
    expect(useAuthStore.getState().token).toBeNull();
    expect(cacheHelpers.getData(['repositories'])).toBeUndefined();
    expect(redirectSpy).toHaveBeenCalledTimes(1);
    expect(redirectSpy).toHaveBeenCalledWith('/login');
  });

  it('does not trigger a login redirect loop when an unauthenticated request returns 401', async () => {
    let caughtError: unknown;
    try {
      await apiService.post(
        '/catalog/repositories',
        { name: 'repo-alpha' },
        {
          adapter: config =>
            Promise.reject(
              makeHttpError(config, 401, {
                code: 'UNAUTHORIZED',
                message: 'Authentication required',
              })
            ),
        }
      );
    } catch (error) {
      caughtError = error;
    }

    expect(caughtError).toMatchObject<ApiError>({
      status: 401,
      code: 'UNAUTHORIZED',
      message: 'Authentication required',
    });
    expect(redirectSpy).not.toHaveBeenCalled();
  });

  it('rejects HTTP 403 with a typed ApiError without navigating to /unauthorized', async () => {
    useAuthStore.getState().login(principalB, 'token-b');

    let caughtError: unknown;
    try {
      await apiService.get('/admin/policies', {
        adapter: config =>
          Promise.reject(
            makeHttpError(config, 403, {
              code: 'CEDAR_DENIED',
              message: 'Cedar policy denied action',
            })
          ),
      });
    } catch (error) {
      caughtError = error;
    }

    expect(caughtError).toMatchObject<ApiError>({
      status: 403,
      code: 'CEDAR_DENIED',
      message: 'Cedar policy denied action',
    });
    expect(redirectSpy).not.toHaveBeenCalled();
    expect(window.location.pathname).not.toBe('/unauthorized');
    expect(useAuthStore.getState().isAuthenticated).toBe(true);
    expect(useAuthStore.getState().user?.id).toBe('principal-b');
  });

  it.each([
    [400, 'UNKNOWN_ERROR'],
    [401, 'UNAUTHORIZED'],
    [403, 'FORBIDDEN'],
    [404, 'NOT_FOUND'],
    [409, 'UNKNOWN_ERROR'],
    [429, 'RATE_LIMITED'],
    [500, 'SERVER_ERROR'],
  ] as const)(
    'preserves a legacy IAM error string for HTTP %i',
    async (status, code) => {
      await expect(
        apiService.post(
          '/iam/policies',
          {},
          {
            // Only 400 replays the generated IAM formatter response. Other
            // statuses remain deliberate interceptor vectors, not wire evidence.
            adapter: config =>
              Promise.reject(
                status === 400
                  ? makeHttpError(
                      config,
                      iamBadRequestWire.status,
                      iamBadRequestWire.body,
                      iamBadRequestWire.headers
                    )
                  : makeHttpError(config, status, {
                      error: 'Policy content cannot be empty',
                      status,
                    })
              ),
          }
        )
      ).rejects.toEqual({
        status,
        code,
        message: 'Policy content cannot be empty',
        correlationId: expect.any(String),
      });
      expect(redirectSpy).not.toHaveBeenCalled();
    }
  );

  it('preserves an empty current message instead of replacing it with a legacy error', async () => {
    await expect(
      apiService.post(
        '/iam/policies',
        {},
        {
          adapter: config =>
            Promise.reject(
              makeHttpError(config, 400, {
                message: '',
                error: 'Policy content cannot be empty',
              })
            ),
        }
      )
    ).rejects.toMatchObject({
      status: 400,
      message: '',
      code: 'UNKNOWN_ERROR',
    });
  });

  it('logs out and clears cached data on an authenticated legacy 401', async () => {
    useAuthStore.getState().login(principalA, 'token-a');
    cacheHelpers.setData(['policies'], { items: ['private-policy'] });
    const error = await apiService
      .get('/iam/policies', {
        adapter: config =>
          Promise.reject(
            makeHttpError(config, 401, {
              error: 'Insufficient permissions',
              status: 401,
            })
          ),
      })
      .catch(error => error);

    expect(useAuthStore.getState().isAuthenticated).toBe(false);
    expect(useAuthStore.getState().token).toBeNull();
    expect(cacheHelpers.getData(['policies'])).toBeUndefined();
    expect(redirectSpy).toHaveBeenCalledTimes(1);
    expect(redirectSpy).toHaveBeenCalledWith('/login');
    expect(error).toMatchObject({
      status: 401,
      code: 'UNAUTHORIZED',
      message: 'Insufficient permissions',
    });
  });

  it('keeps the HTTP status when the legacy body declares a different status', async () => {
    await expect(
      apiService.post(
        '/iam/policies',
        {},
        {
          adapter: config =>
            Promise.reject(
              makeHttpError(config, 400, {
                error: 'Policy content cannot be empty',
                status: 200,
              })
            ),
        }
      )
    ).rejects.toMatchObject({
      status: 400,
      code: 'UNKNOWN_ERROR',
      message: 'Policy content cannot be empty',
    });
  });

  it('prefers the current message and preserves machine code, details and HTTP status', async () => {
    const details = { field: 'policy_content' };
    await expect(
      apiService.post(
        '/iam/policies',
        {},
        {
          adapter: config =>
            Promise.reject(
              makeHttpError(config, 400, {
                message: 'Current validation message',
                error: 'VALIDATION_FAILED',
                code: 'INVALID_POLICY',
                details,
                status: 200,
              })
            ),
        }
      )
    ).rejects.toEqual({
      status: 400,
      code: 'INVALID_POLICY',
      message: 'Current validation message',
      details,
      correlationId: expect.any(String),
    });
  });

  it.each([
    { body: { error: { message: 'Nested error is not the IAM contract' } } },
    { body: { error: ['Not an IAM string'] } },
    { body: null },
    { body: ['Not a response object'] },
    { body: '<html><body>Proxy failure</body></html>' },
  ])(
    'uses the fallback for an unrecognized error body %j',
    async ({ body }) => {
      await expect(
        apiService.get('/iam/policies', {
          adapter: config => Promise.reject(makeHttpError(config, 400, body)),
        })
      ).rejects.toMatchObject({
        status: 400,
        code: 'UNKNOWN_ERROR',
        message: 'An unexpected error occurred.',
      });
    }
  );

  it('preserves caller cancellation without normalizing it into an HTTP error', async () => {
    const controller = new AbortController();
    controller.abort();
    const error = await apiService
      .get('/iam/policies', {
        signal: controller.signal,
      })
      .catch(error => error);
    expect(axios.isCancel(error)).toBe(true);
    expect(redirectSpy).not.toHaveBeenCalled();
  });

  it('rejects HTTP 404 and 500 with structured ApiError without navigating to non-existent routes', async () => {
    useAuthStore.getState().login(principalB, 'token-b');

    await expect(
      apiService.get('/repositories/missing', {
        adapter: config =>
          Promise.reject(
            makeHttpError(config, 404, { message: 'Repository not found' })
          ),
      })
    ).rejects.toMatchObject({
      status: 404,
      code: 'NOT_FOUND',
      message: 'Repository not found',
    } satisfies ApiError);

    await expect(
      apiService.get('/repositories/boom', {
        adapter: config =>
          Promise.reject(
            makeHttpError(config, 500, { message: 'Internal failure' })
          ),
      })
    ).rejects.toMatchObject({
      status: 500,
      code: 'SERVER_ERROR',
      message: 'Internal failure',
    } satisfies ApiError);

    expect(redirectSpy).not.toHaveBeenCalled();
    expect(window.location.pathname).not.toBe('/not-found');
    expect(window.location.pathname).not.toBe('/server-error');
  });

  it('stamps a fresh x-request-id on every request, distinct per request', async () => {
    const sentIds: Array<string | undefined> = [];
    const adapter = async (config: InternalAxiosRequestConfig) => {
      sentIds.push(sentRequestId(config));
      return {
        status: 200,
        statusText: 'OK',
        headers: {},
        config,
        data: { items: [] },
      };
    };

    await apiService.get('/repositories', { adapter });
    await apiService.get('/repositories', { adapter });

    expect(sentIds).toHaveLength(2);
    expect(sentIds[0]).toBeTypeOf('string');
    expect(sentIds[0]?.trim()).not.toBe('');
    expect(sentIds[1]).toBeTypeOf('string');
    expect(sentIds[1]).not.toBe(sentIds[0]);
  });

  it('keeps a caller-supplied x-request-id untouched', async () => {
    let sent: string | undefined;
    await apiService.get('/repositories', {
      headers: { 'x-request-id': 'caller-correlation-1' },
      adapter: async config => {
        sent = sentRequestId(config);
        return {
          status: 200,
          statusText: 'OK',
          headers: {},
          config,
          data: { items: [] },
        };
      },
    });

    expect(sent).toBe('caller-correlation-1');
  });

  it('resolves correlationId to the sent id when body and header carry none', async () => {
    let sent: string | undefined;
    const error = await apiService
      .get('/repositories', {
        adapter: config => {
          sent = sentRequestId(config);
          return Promise.reject(
            makeHttpError(config, 400, { message: 'Validation failed' })
          );
        },
      })
      .catch(error => error);

    expect(sent).toBeTypeOf('string');
    expect(sent?.trim()).not.toBe('');
    expect(correlationOf(error)).toBe(sent);
  });

  it('prefers a non-empty body correlation_id over header and sent id', async () => {
    const error = await apiService
      .get('/repositories', {
        adapter: config =>
          Promise.reject(
            makeHttpError(
              config,
              400,
              {
                message: 'Validation failed',
                correlation_id: 'body-correlation',
              },
              { 'x-request-id': 'header-correlation' }
            )
          ),
      })
      .catch(error => error);

    expect(correlationOf(error)).toBe('body-correlation');
  });

  it('prefers the response header over the sent id when the body carries none', async () => {
    const error = await apiService
      .get('/repositories', {
        adapter: config =>
          Promise.reject(
            makeHttpError(
              config,
              400,
              { message: 'Validation failed' },
              { 'x-request-id': 'header-correlation' }
            )
          ),
      })
      .catch(error => error);

    expect(correlationOf(error)).toBe('header-correlation');
  });

  it.each(['', '   '])(
    'treats a blank body correlation_id %j as absent and falls back to the sent id',
    async blank => {
      let sent: string | undefined;
      const error = await apiService
        .get('/repositories', {
          adapter: config => {
            sent = sentRequestId(config);
            return Promise.reject(
              makeHttpError(config, 400, {
                message: 'Validation failed',
                correlation_id: blank,
              })
            );
          },
        })
        .catch(error => error);

      expect(sent).toBeTypeOf('string');
      expect(correlationOf(error)).toBe(sent);
    }
  );

  it('falls back to the response header when the body correlation_id is blank', async () => {
    const error = await apiService
      .get('/repositories', {
        adapter: config =>
          Promise.reject(
            makeHttpError(
              config,
              400,
              { message: 'Validation failed', correlation_id: '   ' },
              { 'x-request-id': 'header-correlation' }
            )
          ),
      })
      .catch(error => error);

    expect(correlationOf(error)).toBe('header-correlation');
  });
});
