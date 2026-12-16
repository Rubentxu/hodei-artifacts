/**
 * Correlation of the console stack, through the session guard every
 * console and studio client shares: each request carries its own
 * x-request-id, and a failure resolves its correlation id from the
 * body first, then the response header, then the id that was sent.
 */

import axios, {
  AxiosError,
  type AxiosInstance,
  type InternalAxiosRequestConfig,
} from 'axios';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import { useAuthStore } from '@/shared/stores/auth.store';

import { attachSessionGuard } from '../../api/consoleApi';
import { failureOf } from '../../api/errors';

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

const guardedInstance = (): AxiosInstance => {
  const instance = axios.create({ baseURL: '/api/v1' });
  attachSessionGuard(instance);
  return instance;
};

const okAdapter =
  (capture: (sent: string | undefined) => void) =>
  async (config: InternalAxiosRequestConfig) => {
    capture(sentRequestId(config));
    return {
      status: 200,
      statusText: 'OK',
      headers: {},
      config,
      data: { items: [] },
    };
  };

describe('console api correlation', () => {
  beforeEach(() => {
    useAuthStore.getState().logout();
  });

  afterEach(() => {
    useAuthStore.getState().logout();
  });

  it('stamps a fresh x-request-id on every request, distinct per request', async () => {
    const instance = guardedInstance();
    const sentIds: Array<string | undefined> = [];

    await instance.get('/catalog/repositories', {
      adapter: okAdapter(sent => sentIds.push(sent)),
    });
    await instance.get('/catalog/repositories', {
      adapter: okAdapter(sent => sentIds.push(sent)),
    });

    expect(sentIds).toHaveLength(2);
    expect(sentIds[0]).toBeTypeOf('string');
    expect(sentIds[0]?.trim()).not.toBe('');
    expect(sentIds[1]).toBeTypeOf('string');
    expect(sentIds[1]).not.toBe(sentIds[0]);
  });

  it('keeps a caller-supplied x-request-id untouched', async () => {
    const instance = guardedInstance();
    let sent: string | undefined;

    await instance.get('/catalog/repositories', {
      headers: { 'x-request-id': 'caller-correlation-1' },
      adapter: okAdapter(value => {
        sent = value;
      }),
    });

    expect(sent).toBe('caller-correlation-1');
  });

  it('resolves correlationId to the sent id when body and header carry none', async () => {
    const instance = guardedInstance();
    let sent: string | undefined;
    const error = await instance
      .get('/catalog/repositories', {
        adapter: config => {
          sent = sentRequestId(config);
          return Promise.reject(
            makeHttpError(config, 404, { error: 'absence' })
          );
        },
      })
      .catch(error => error);

    expect(sent).toBeTypeOf('string');
    expect(sent?.trim()).not.toBe('');
    expect(correlationOf(error)).toBe(sent);
    expect(failureOf(error)).toMatchObject({
      kind: 'absence',
      status: 404,
      correlationId: sent,
    });
  });

  it('prefers a non-empty body correlation_id over header and sent id', async () => {
    const instance = guardedInstance();
    const error = await instance
      .get('/catalog/repositories', {
        adapter: config =>
          Promise.reject(
            makeHttpError(
              config,
              404,
              { error: 'absence', correlation_id: 'body-correlation' },
              { 'x-request-id': 'header-correlation' }
            )
          ),
      })
      .catch(error => error);

    expect(correlationOf(error)).toBe('body-correlation');
    expect(failureOf(error).correlationId).toBe('body-correlation');
  });

  it('prefers the response header over the sent id when the body carries none', async () => {
    const instance = guardedInstance();
    const error = await instance
      .get('/catalog/repositories', {
        adapter: config =>
          Promise.reject(
            makeHttpError(
              config,
              404,
              { error: 'absence' },
              { 'x-request-id': 'header-correlation' }
            )
          ),
      })
      .catch(error => error);

    expect(correlationOf(error)).toBe('header-correlation');
    expect(failureOf(error).correlationId).toBe('header-correlation');
  });

  it.each(['', '   '])(
    'treats a blank body correlation_id %j as absent and falls back to the sent id',
    async blank => {
      const instance = guardedInstance();
      let sent: string | undefined;
      const error = await instance
        .get('/catalog/repositories', {
          adapter: config => {
            sent = sentRequestId(config);
            return Promise.reject(
              makeHttpError(config, 404, {
                error: 'absence',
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
    const instance = guardedInstance();
    const error = await instance
      .get('/catalog/repositories', {
        adapter: config =>
          Promise.reject(
            makeHttpError(
              config,
              404,
              { error: 'absence', correlation_id: '   ' },
              { 'x-request-id': 'header-correlation' }
            )
          ),
      })
      .catch(error => error);

    expect(correlationOf(error)).toBe('header-correlation');
  });

  it('resolves a network failure to the sent id', async () => {
    const instance = guardedInstance();
    let sent: string | undefined;
    const error = await instance
      .get('/catalog/repositories', {
        adapter: config => {
          sent = sentRequestId(config);
          return Promise.reject(
            new AxiosError(
              'Network Error',
              AxiosError.ERR_NETWORK,
              config,
              undefined,
              undefined
            )
          );
        },
      })
      .catch(error => error);

    expect(sent).toBeTypeOf('string');
    expect(correlationOf(error)).toBe(sent);
    expect(failureOf(error)).toMatchObject({
      kind: 'unavailable',
      correlationId: sent,
    });
  });

  it('preserves caller cancellation without attaching a correlation id', async () => {
    const instance = guardedInstance();
    const error = await instance
      .get('/catalog/repositories', {
        adapter: () => Promise.reject(new axios.CanceledError('canceled')),
      })
      .catch(error => error);

    expect(axios.isCancel(error)).toBe(true);
    expect(correlationOf(error)).toBeUndefined();
  });

  it('keeps working for an error that carries no correlation id', () => {
    const failure = failureOf({
      response: { status: 404, data: { error: 'absence' } },
    });

    expect(failure.kind).toBe('absence');
    expect(failure.status).toBe(404);
    expect(failure.correlationId).toBeUndefined();
  });
});
