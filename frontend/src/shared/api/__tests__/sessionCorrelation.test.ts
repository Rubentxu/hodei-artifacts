/**
 * Correlation of the session stack: the verifier and the
 * administrative probe stamp every request with its own x-request-id,
 * and a refused verification resolves its correlation id from the
 * body first, then the response header, then the id that was sent.
 */

import { http, HttpResponse } from 'msw';
import { afterEach, describe, expect, it } from 'vitest';

import {
  SessionRefusalError,
  theAdministrativeCapabilityOf,
  verifyCredential,
} from '@/shared/api/session';
import { server } from '@/shared/test/mocks/server';

/** A credential with the claims the service would accept. */
const aCredential = () => {
  const encode = (value: unknown) =>
    Buffer.from(JSON.stringify(value)).toString('base64url');
  const header = encode({ alg: 'HS256', typ: 'JWT' });
  const payload = encode({
    sub: 'hrn:hodei:iam::acme:User/alice',
    account: 'acme',
  });
  return `${header}.${payload}.signature`;
};

const refusalOf = async (promise: Promise<unknown>) =>
  promise.catch((error: unknown) => error);

describe('session correlation', () => {
  afterEach(() => {
    server.events.removeAllListeners();
  });

  it('stamps a fresh x-request-id on every verification, distinct per request', async () => {
    const sentIds: Array<string | null> = [];
    server.use(
      http.get('/api/v1/account/usage', ({ request }) => {
        sentIds.push(request.headers.get('x-request-id'));
        return HttpResponse.json({ account: 'acme' });
      })
    );

    await verifyCredential(aCredential());
    await verifyCredential(aCredential());

    expect(sentIds).toHaveLength(2);
    expect(sentIds[0]).toBeTypeOf('string');
    expect(sentIds[0]?.trim()).not.toBe('');
    expect(sentIds[1]).toBeTypeOf('string');
    expect(sentIds[1]).not.toBe(sentIds[0]);
  });

  it('stamps a fresh x-request-id on every administrative probe', async () => {
    const sentIds: Array<string | null> = [];
    server.use(
      http.get('/api/v1/iam/policies', ({ request }) => {
        sentIds.push(request.headers.get('x-request-id'));
        return HttpResponse.json({ policies: [] });
      })
    );

    expect(await theAdministrativeCapabilityOf(aCredential())).toBe('granted');
    expect(await theAdministrativeCapabilityOf(aCredential())).toBe('granted');

    expect(sentIds).toHaveLength(2);
    expect(sentIds[0]).toBeTypeOf('string');
    expect(sentIds[0]?.trim()).not.toBe('');
    expect(sentIds[1]).not.toBe(sentIds[0]);
  });

  it('prefers a non-empty body correlation_id over header and sent id', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json(
          {
            error: 'unauthorized',
            message: 'unauthorized',
            correlation_id: 'body-correlation',
          },
          { status: 401, headers: { 'x-request-id': 'header-correlation' } }
        )
      )
    );

    const error = await refusalOf(verifyCredential(aCredential()));

    expect(error).toBeInstanceOf(SessionRefusalError);
    expect(error).toMatchObject({
      reason: 'refused',
      correlationId: 'body-correlation',
    });
  });

  it('prefers the response header over the sent id when the body carries none', async () => {
    const sentIds: Array<string | null> = [];
    server.use(
      http.get('/api/v1/account/usage', ({ request }) => {
        sentIds.push(request.headers.get('x-request-id'));
        return HttpResponse.json(
          { error: 'unauthorized', message: 'unauthorized' },
          { status: 401, headers: { 'x-request-id': 'header-correlation' } }
        );
      })
    );

    const error = await refusalOf(verifyCredential(aCredential()));

    expect(error).toMatchObject({ correlationId: 'header-correlation' });
    expect(sentIds[0]).toBeTypeOf('string');
    expect(sentIds[0]).not.toBe('header-correlation');
  });

  it('resolves correlationId to the sent id when body and header carry none', async () => {
    const sentIds: Array<string | null> = [];
    server.use(
      http.get('/api/v1/account/usage', ({ request }) => {
        sentIds.push(request.headers.get('x-request-id'));
        return HttpResponse.json(
          { error: 'unauthorized', message: 'unauthorized' },
          { status: 401 }
        );
      })
    );

    const error = await refusalOf(verifyCredential(aCredential()));

    expect(sentIds[0]).toBeTypeOf('string');
    expect(sentIds[0]?.trim()).not.toBe('');
    expect(error).toMatchObject({ correlationId: sentIds[0] });
  });

  it('treats a blank body correlation_id as absent', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json(
          {
            error: 'unauthorized',
            message: 'unauthorized',
            correlation_id: '   ',
          },
          { status: 401, headers: { 'x-request-id': 'header-correlation' } }
        )
      )
    );

    const error = await refusalOf(verifyCredential(aCredential()));

    expect(error).toMatchObject({ correlationId: 'header-correlation' });
  });

  it('keeps working with the refusal shape when no correlation was resolved', () => {
    const error = new SessionRefusalError('refused', 401);

    expect(error.reason).toBe('refused');
    expect(error.status).toBe(401);
    expect(error.correlationId).toBeUndefined();
  });
});
