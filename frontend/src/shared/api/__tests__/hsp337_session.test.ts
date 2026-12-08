/**
 * The session of the console, against the operation the service really
 * serves.
 *
 * The service knows no user and no password: the only credential it holds
 * is a bearer token, and the service is the only one that may say whether
 * a token is a good one. What is measured here is that the session is
 * opened through a real operation, that a credential the service refuses
 * never opens one, and that the credential travels in the header the
 * service reads.
 */

import { http, HttpResponse } from 'msw';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import {
  SessionRefusalError,
  theUserOf,
  verifyCredential,
} from '@/shared/api/session';
import { server } from '@/shared/test/mocks/server';

/** A credential with the claims the service would accept. */
const aCredential = (claims: Record<string, unknown> = {}) => {
  const encode = (value: unknown) =>
    Buffer.from(JSON.stringify(value)).toString('base64url');
  const header = encode({ alg: 'HS256', typ: 'JWT' });
  const payload = encode({
    sub: 'hrn:hodei:iam::acme:User/alice',
    account: 'acme',
    ...claims,
  });
  return `${header}.${payload}.signature`;
};

describe('the session of the console', () => {
  /** Every path the application asked the service for. */
  let askedPaths: string[] = [];

  beforeEach(() => {
    askedPaths = [];
    server.events.on('request:start', ({ request }) => {
      askedPaths.push(new URL(request.url).pathname);
    });
  });

  afterEach(() => {
    server.events.removeAllListeners();
  });

  it('asks the service at an operation it really serves', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );

    const session = await verifyCredential(aCredential());

    expect(askedPaths).toEqual(['/api/v1/account/usage']);
    expect(session.account).toBe('acme');
  });

  it('never asks a route that the service does not serve', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );

    await verifyCredential(aCredential());

    const ghosts = askedPaths.filter(path => !path.startsWith('/api/v1/'));
    expect(ghosts).toEqual([]);
  });

  it('offers the credential in the header the service reads', async () => {
    const credential = aCredential();
    let observed: string | null = null;

    server.use(
      http.get('/api/v1/account/usage', ({ request }) => {
        observed = request.headers.get('authorization');
        return HttpResponse.json({ account: 'acme' });
      })
    );

    await verifyCredential(credential);

    expect(observed).toBe(`Bearer ${credential}`);
  });

  it('refuses a credential that the service does not accept', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json(
          { error: 'unauthorized', message: 'unauthorized' },
          { status: 401 }
        )
      )
    );

    await expect(verifyCredential(aCredential())).rejects.toBeInstanceOf(
      SessionRefusalError
    );
  });

  it('does not open a session when the service cannot answer', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json(
          { error: 'unavailable', message: 'the usage is not available' },
          { status: 503 }
        )
      )
    );

    await expect(verifyCredential(aCredential())).rejects.toMatchObject({
      reason: 'unavailable',
    });
  });

  it('names the principal the service accepted', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );

    const session = await verifyCredential(
      aCredential({ sub: 'hrn:hodei:iam::acme:User/carol' })
    );

    expect(session.subject).toBe('hrn:hodei:iam::acme:User/carol');
    expect(theUserOf(session)).toMatchObject({
      id: 'hrn:hodei:iam::acme:User/carol',
      name: 'carol',
    });
  });
});
