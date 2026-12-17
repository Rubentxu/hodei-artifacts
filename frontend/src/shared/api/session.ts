/**
 * The session of the console.
 *
 * The service knows no user and no password: the only credential it holds
 * is a bearer token, and the service is the only one that may say whether
 * a token is a good one. A session is therefore opened the only way it can
 * be opened honestly: the credential is offered to an operation the
 * service really serves, the service answers for the account the
 * credential belongs to, and only then does the browser hold a session.
 *
 * This client holds no credential between calls. The session it opens is
 * kept by the auth store, bounded to the tab storage (`sessionStorage`)
 * so a reload or a direct link keeps it and closing the tab ends it; it
 * is never written to `localStorage`, the address bar or a cookie: what a
 * page can read from a cookie or from a query string is what a third
 * party can take from it.
 */

import axios, {
  type AxiosInstance,
  type InternalAxiosRequestConfig,
} from 'axios';

import { apiBaseUrl } from '@/shared/lib/runtimeConfig';
import type { User } from '@/shared/types';

/** The session the service opened for a credential. */
export interface VerifiedSession {
  /** The canonical HRN of the principal the credential belongs to. */
  subject: string;
  /** The account the service answered for. */
  account: string;
}

/** Why a credential did not open a session. */
export type SessionRefusalReason = 'refused' | 'unavailable';

/**
 * What the service said about the administrative surface of the console.
 *
 * The service discloses no role and no list of permissions: the only
 * authority on what a principal may do is the decision the service makes
 * on every call, with the credential in the header. The console therefore
 * asks, instead of assuming:
 *
 * - `unknown`: the service has not been asked yet.
 * - `granted`: the service admitted this principal to the administrative
 *   surface.
 * - `denied`: the service refused this principal with a 403. A 403 that
 *   answers for the whole deployment --the administrative surface closed
 *   for everybody-- is a refusal too, and not an error.
 * - `undetermined`: the service could not answer, so nothing is known.
 *   A route that does not exist (404) is in this group and not in
 *   `denied`: a missing route is not a decision about the principal, and
 *   counting it as a refusal would tell the console something the
 *   service never said.
 */
export type AdministrativeCapability =
  | 'unknown'
  | 'granted'
  | 'denied'
  | 'undetermined';

/** The answer of the service, once it has answered. */
export type AdministrativeVerdict = Exclude<
  AdministrativeCapability,
  'unknown'
>;

/** A credential that did not open a session. */
export class SessionRefusalError extends Error {
  /** Whether the service refused the credential or could not answer. */
  readonly reason: SessionRefusalReason;
  /** The status the service answered with, when it answered at all. */
  readonly status?: number;
  /** The correlation id of the failed verification, when one was resolved. */
  readonly correlationId?: string;

  constructor(
    reason: SessionRefusalReason,
    status?: number,
    correlationId?: string
  ) {
    super(
      reason === 'refused'
        ? 'The service did not accept the credential.'
        : 'The service cannot answer right now.'
    );
    this.name = 'SessionRefusalError';
    this.reason = reason;
    this.status = status;
    if (correlationId) {
      this.correlationId = correlationId;
    }
  }
}

/**
 * The client of the verification.
 *
 * The base is relative on purpose: the versioned surface of the service
 * lives under `/api/v1` of the origin that serves the console, and that is
 * the same origin in the development server, in the end-to-end lane and in
 * a deployment.
 *
 * The instance does not read the session of the store: the credential that
 * is being verified is not a session yet, and a session must not be able
 * to pass its own verification.
 */
type CorrelatedRequestConfig = InternalAxiosRequestConfig & {
  _correlationId?: string;
};

let correlationFallbackCounter = 0;

// Reuses the platform generator (crypto.randomUUID) when present and
// falls back to a counter-stamped id, mirroring the shared API client.
const newCorrelationId = (): string => {
  const platformCrypto = (globalThis as { crypto?: Crypto }).crypto;
  if (platformCrypto && typeof platformCrypto.randomUUID === 'function') {
    return platformCrypto.randomUUID();
  }
  correlationFallbackCounter += 1;
  return `req-${Date.now().toString(36)}-${correlationFallbackCounter.toString(36)}-${Math.random().toString(36).slice(2, 11)}`;
};

// Empty or blank counts as absent at every resolution step: body
// correlation_id, then response header, then the id this client sent.
const nonBlankCorrelation = (value: unknown): string | undefined => {
  if (typeof value !== 'string') {
    return undefined;
  }
  const trimmed = value.trim();
  return trimmed === '' ? undefined : trimmed;
};

const headerCorrelation = (headers: unknown): string | undefined => {
  if (headers === null || typeof headers !== 'object') {
    return undefined;
  }
  const withGet = headers as { get?: unknown };
  if (typeof withGet.get === 'function') {
    return nonBlankCorrelation(
      (withGet.get as (name: string) => unknown).call(headers, 'x-request-id')
    );
  }
  for (const [name, value] of Object.entries(
    headers as Record<string, unknown>
  )) {
    if (name.toLowerCase() === 'x-request-id') {
      return nonBlankCorrelation(value);
    }
  }
  return undefined;
};

/**
 * Stamps every request of a session client with its own x-request-id:
 * a caller-supplied one travels untouched, otherwise a fresh one is
 * generated for that single request.
 */
const attachCorrelation = (instance: AxiosInstance): void => {
  instance.interceptors.request.use(config => {
    const stamped = config as CorrelatedRequestConfig;
    const callerCorrelation = headerCorrelation(stamped.headers);
    if (callerCorrelation) {
      stamped._correlationId = callerCorrelation;
    } else {
      const generatedCorrelationId = newCorrelationId();
      stamped._correlationId = generatedCorrelationId;
      stamped.headers.set('x-request-id', generatedCorrelationId);
    }
    return stamped;
  });
};

const verifier: AxiosInstance = axios.create({
  baseURL: apiBaseUrl(),
  timeout: 30000,
  headers: { 'Content-Type': 'application/json' },
});
attachCorrelation(verifier);

/**
 * Asks the service whether the credential is one it accepts.
 *
 * The question is asked at `GET /api/v1/account/usage`: an operation the
 * service really serves, which answers with the account of the verified
 * principal, and answers 401 when the credential is not one it accepts.
 */
export const verifyCredential = async (
  token: string,
  signal?: AbortSignal
): Promise<VerifiedSession> => {
  let answer;
  try {
    answer = await verifier.get<{ account?: string }>('/account/usage', {
      signal,
      headers: { Authorization: `Bearer ${token}` },
    });
  } catch (error) {
    throw theRefusalOf(error);
  }

  return {
    subject: theSubjectOf(token),
    account: answer.data?.account ?? '',
  };
};

/**
 * The client of the question about the administrative surface.
 *
 * It is an instance of its own and not the shared client of the console:
 * the shared client answers a 401 by ending the session, and the question
 * here must never end it. A principal that may not administer is still a
 * principal that is signed in, and a refusal is not the end of the
 * session.
 */
const administrativeProbe: AxiosInstance = axios.create({
  baseURL: apiBaseUrl(),
  timeout: 30000,
  headers: { 'Content-Type': 'application/json' },
});
attachCorrelation(administrativeProbe);

/**
 * The read-only route of the administrative surface that the console asks
 * about.
 *
 * The service authorizes the administrative surface route by route, so no
 * single route speaks for all of it. This one is used because it exists
 * in the versioned surface of the service, because reading it changes
 * nothing, and because it is behind the administrative gate: its 403 is
 * therefore a decision about the principal and not an accident of the
 * routing.
 */
export const ADMINISTRATIVE_PROBE_PATH = '/iam/policies';

/**
 * Asks the service whether the principal may reach the administrative
 * surface.
 *
 * The question is one of authority and not of identity: the credential is
 * offered in the header the service reads, and the answer is read for
 * what it is. A 403 is a refusal --of this principal, or of everybody
 * when the administrative surface is closed -- and it leaves the session
 * untouched. Everything else (a 404, a 5xx, a network failure, a 401
 * about the credential) is not a decision about the administrative
 * surface, and it is reported as such instead of being turned into a
 * refusal.
 */
export const theAdministrativeCapabilityOf = async (
  token: string,
  signal?: AbortSignal
): Promise<AdministrativeVerdict> => {
  try {
    await administrativeProbe.get(ADMINISTRATIVE_PROBE_PATH, {
      signal,
      headers: { Authorization: `Bearer ${token}` },
    });
    return 'granted';
  } catch (error) {
    return theStatusOf(error) === 403 ? 'denied' : 'undetermined';
  }
};

/**
 * The profile of the session, in the shape the application knows.
 *
 * The service discloses no profile: it says which principal a credential
 * belongs to and what that credential may do, and nothing else. The fields
 * that the application expects and that the service does not carry are
 * therefore empty, and the role is the reader: what the principal may do
 * is decided by the service on every call, and not by a role that a
 * browser could write.
 *
 * The role of the session is therefore `unknown`, and it stays `unknown`:
 * a browser that named a role would be naming a privilege the service
 * never granted.
 */
export const theUserOf = (session: VerifiedSession): User => ({
  id: session.subject || session.account,
  email: '',
  name: theNameOf(session),
  role: 'unknown',
  createdAt: '',
});

/** The name of the principal, as the credential names it. */
const theNameOf = (session: VerifiedSession): string => {
  const subject = session.subject;
  if (subject.length === 0) return session.account;
  const segments = subject.split('/');
  return segments[segments.length - 1] || session.account;
};

/**
 * The principal the credential names.
 *
 * The service has already said that the credential is a good one, so the
 * claims it carries are read only to say who the session belongs to: the
 * browser shows the name and scopes the cache of the console to it.
 * Nothing is decided here — what the principal may do is decided by the
 * service, on every call, with the credential in the header.
 */
const theSubjectOf = (token: string): string => {
  const claims = theClaimsOf(token);
  const subject = claims?.sub;
  return typeof subject === 'string' ? subject : '';
};

/** The claims of a credential, when it carries readable ones. */
const theClaimsOf = (token: string): Record<string, unknown> | undefined => {
  const parts = token.split('.');
  if (parts.length !== 3) return undefined;
  if (typeof atob !== 'function') return undefined;
  try {
    const normalized = parts[1].replace(/-/g, '+').replace(/_/g, '/');
    const padded = normalized.padEnd(
      normalized.length + ((4 - (normalized.length % 4)) % 4),
      '='
    );
    const decoded = decodeURIComponent(
      Array.from(atob(padded))
        .map(
          character =>
            `%${character.charCodeAt(0).toString(16).padStart(2, '0')}`
        )
        .join('')
    );
    const claims: unknown = JSON.parse(decoded);
    return typeof claims === 'object' && claims !== null
      ? (claims as Record<string, unknown>)
      : undefined;
  } catch {
    return undefined;
  }
};

/**
 * What the answer of the service means for the session.
 *
 * A credential the service does not accept is the caller's problem, and an
 * answer the service could not give is its own: telling somebody to change
 * a credential that was fine is a mistake the console must not make.
 */
const theRefusalOf = (error: unknown): SessionRefusalError => {
  const status = theStatusOf(error);
  const correlationId = theCorrelationOf(error);
  if (status === 401 || status === 403 || status === 400 || status === 422) {
    return new SessionRefusalError('refused', status, correlationId);
  }
  return new SessionRefusalError('unavailable', status, correlationId);
};

/**
 * The correlation id of a failed verification: the body correlation_id
 * when it is not blank, then the response x-request-id header, then
 * the id this client sent.
 */
const theCorrelationOf = (error: unknown): string | undefined => {
  if (typeof error !== 'object' || error === null) return undefined;
  const candidate = error as {
    correlationId?: unknown;
    config?: { headers?: unknown; _correlationId?: unknown };
    response?: { data?: unknown; headers?: unknown };
  };
  const data = candidate.response?.data;
  const body =
    data !== null && typeof data === 'object' && !Array.isArray(data)
      ? (data as Record<string, unknown>)
      : undefined;
  return (
    nonBlankCorrelation(body?.correlation_id) ??
    headerCorrelation(candidate.response?.headers) ??
    nonBlankCorrelation(candidate.correlationId) ??
    nonBlankCorrelation(candidate.config?._correlationId) ??
    headerCorrelation(candidate.config?.headers)
  );
};

/** The status of a failed answer, when there was one. */
const theStatusOf = (error: unknown): number | undefined => {
  if (typeof error !== 'object' || error === null) return undefined;
  const response = (error as { response?: { status?: unknown } }).response;
  const status = response?.status;
  return typeof status === 'number' ? status : undefined;
};
