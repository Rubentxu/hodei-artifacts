/**
 * The administrative capability of the console, against the service.
 *
 * The console asks the service what the principal may do, because the
 * service is the only authority on it: it discloses no role, and a
 * browser that named one would be naming a privilege it never received.
 * What is measured here is that the question is asked at a read-only
 * route the service really serves, that a refusal (403) is read as a
 * refusal, that anything else is read as the absence of an answer, that
 * the credential travels in the header the service reads and stays out of
 * the storages, and that the answer of one principal never reaches the
 * session of another principal of the same account.
 */

import { http, HttpResponse } from 'msw';
import { afterEach, beforeEach, describe, expect, it, type Mock } from 'vitest';

import {
  ADMINISTRATIVE_PROBE_PATH,
  theAdministrativeCapabilityOf,
  theUserOf,
  verifyCredential,
} from '@/shared/api/session';
import {
  selectPrincipalSessionKey,
  useAuthStore,
} from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';
import type { User } from '@/shared/types';

/** A credential with the claims the service would accept. */
const aCredential = (subject: string) => {
  const encode = (value: unknown) =>
    Buffer.from(JSON.stringify(value)).toString('base64url');
  const header = encode({ alg: 'HS256', typ: 'JWT' });
  const payload = encode({ sub: subject, account: 'acme' });
  return `${header}.${payload}.signature`;
};

/** Two principals of the same account. */
const principalA: User = {
  id: 'hrn:hodei:iam::acme:User/alice',
  email: 'alice@acme.example',
  name: 'Alice',
  role: 'unknown',
  createdAt: '2026-01-01T00:00:00Z',
};

const principalB: User = {
  id: 'hrn:hodei:iam::acme:User/bob',
  email: 'bob@acme.example',
  name: 'Bob',
  role: 'unknown',
  createdAt: '2026-01-01T00:00:00Z',
};

const createDeferred = <T>() => {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(r => {
    resolve = r;
  });
  return { promise, resolve };
};

describe('the administrative capability of the console', () => {
  /** Every path the application asked the service for. */
  let askedPaths: string[] = [];

  beforeEach(() => {
    askedPaths = [];
    server.events.on('request:start', ({ request }) => {
      askedPaths.push(new URL(request.url).pathname);
    });
    useAuthStore.getState().logout();
  });

  afterEach(() => {
    server.events.removeAllListeners();
    useAuthStore.getState().logout();
  });

  it('asks the service at a read-only route of the administrative surface', async () => {
    server.use(
      http.get('/api/v1/iam/policies', () =>
        HttpResponse.json({ policies: [], page_info: { total_count: 0 } })
      )
    );

    const verdict = await theAdministrativeCapabilityOf(aCredential('alice'));

    expect(verdict).toBe('granted');
    expect(askedPaths).toEqual([`/api/v1${ADMINISTRATIVE_PROBE_PATH}`]);
  });

  it('reads a refusal as a refusal and not as an error', async () => {
    server.use(
      http.get('/api/v1/iam/policies', () =>
        HttpResponse.json(
          { error: 'forbidden', message: 'administrative API disabled' },
          { status: 403 }
        )
      )
    );

    const verdict = await theAdministrativeCapabilityOf(aCredential('bob'));

    expect(verdict).toBe('denied');
  });

  it('never reads a route that is not there as a refusal', async () => {
    server.use(
      http.get('/api/v1/iam/policies', () =>
        HttpResponse.json(
          { error: 'not_found', message: 'no route' },
          { status: 404 }
        )
      )
    );

    const verdict = await theAdministrativeCapabilityOf(aCredential('bob'));

    // A route that does not exist is not a decision about the principal.
    expect(verdict).toBe('undetermined');
    expect(verdict).not.toBe('denied');
  });

  it('cannot answer when the service cannot answer', async () => {
    server.use(
      http.get('/api/v1/iam/policies', () =>
        HttpResponse.json(
          { error: 'unavailable', message: 'the service is busy' },
          { status: 503 }
        )
      )
    );

    const verdict = await theAdministrativeCapabilityOf(aCredential('bob'));

    expect(verdict).toBe('undetermined');
  });

  it('offers the credential in the header the service reads and keeps it out of the storages', async () => {
    const credential = aCredential('alice');
    let observed: string | null = null;

    server.use(
      http.get('/api/v1/iam/policies', ({ request }) => {
        observed = request.headers.get('authorization');
        return HttpResponse.json({ policies: [] });
      })
    );

    await theAdministrativeCapabilityOf(credential);

    expect(observed).toBe(`Bearer ${credential}`);

    const written = (
      globalThis.localStorage.setItem as unknown as Mock
    ).mock.calls
      .map(call => String(call[1] ?? ''))
      .filter(value => value.includes(credential));
    expect(written).toEqual([]);
  });

  it('never names a role the service did not disclose', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );

    const session = await verifyCredential(aCredential('alice'));

    expect(theUserOf(session).role).toBe('unknown');
  });

  it('tells two sessions of the same account apart even when the credential names no principal', () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({ account: 'acme' })
      )
    );

    // A credential that names no principal: the account is all that the
    // service says about it, and the two sessions are still two.
    const withoutSubject = {
      id: 'acme',
      email: '',
      name: 'acme',
      role: 'unknown' as const,
      createdAt: '',
    };

    useAuthStore.getState().login(withoutSubject, 'token-a');
    const keyA = selectPrincipalSessionKey(useAuthStore.getState());

    useAuthStore.getState().login(withoutSubject, 'token-b');
    const keyB = selectPrincipalSessionKey(useAuthStore.getState());

    expect(keyA).not.toBe(keyB);
  });

  it('keeps the answer of one principal out of the session of another principal of the same account', async () => {
    const delayedAnswer = createDeferred<void>();

    server.use(
      http.get('/api/v1/iam/policies', async ({ request }) => {
        const authorization = request.headers.get('authorization') ?? '';
        if (authorization === 'Bearer token-a') {
          await delayedAnswer.promise;
          return HttpResponse.json({ policies: [] });
        }
        return HttpResponse.json(
          { error: 'forbidden', message: 'not allowed' },
          { status: 403 }
        );
      })
    );

    useAuthStore.getState().login(principalA, 'token-a');
    const keyA = selectPrincipalSessionKey(useAuthStore.getState());

    // The service is still answering for the first principal when the
    // session changes to the second one.
    const answerOfA = useAuthStore.getState().probeAdministrativeCapability();

    useAuthStore.getState().login(principalB, 'token-b');
    const keyB = selectPrincipalSessionKey(useAuthStore.getState());

    expect(keyA).not.toBe(keyB);

    delayedAnswer.resolve();
    expect(await answerOfA).toBe('granted');

    // The answer of the first principal is not the answer of the second.
    expect(useAuthStore.getState().administrativeCapability).toBe('unknown');

    const answerOfB = await useAuthStore
      .getState()
      .probeAdministrativeCapability();
    expect(answerOfB).toBe('denied');
    expect(useAuthStore.getState().administrativeCapability).toBe('denied');
  });
});
