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
 * The credential stays in the memory of the page. It is not written to a
 * storage, it is not put in the address bar and it is not put in a cookie:
 * what a page can read from a cookie or from a query string is what a
 * third party can take from it.
 */

import axios, { type AxiosInstance } from 'axios';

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

/** A credential that did not open a session. */
export class SessionRefusalError extends Error {
  /** Whether the service refused the credential or could not answer. */
  readonly reason: SessionRefusalReason;
  /** The status the service answered with, when it answered at all. */
  readonly status?: number;

  constructor(reason: SessionRefusalReason, status?: number) {
    super(
      reason === 'refused'
        ? 'The service did not accept the credential.'
        : 'The service cannot answer right now.'
    );
    this.name = 'SessionRefusalError';
    this.reason = reason;
    this.status = status;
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
const verifier: AxiosInstance = axios.create({
  baseURL: apiBaseUrl(),
  timeout: 30000,
  headers: { 'Content-Type': 'application/json' },
});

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
 * The profile of the session, in the shape the application knows.
 *
 * The service discloses no profile: it says which principal a credential
 * belongs to and what that credential may do, and nothing else. The fields
 * that the application expects and that the service does not carry are
 * therefore empty, and the role is the reader: what the principal may do
 * is decided by the service on every call, and not by a role that a
 * browser could write.
 */
export const theUserOf = (session: VerifiedSession): User => ({
  id: session.subject || session.account,
  email: '',
  name: theNameOf(session),
  role: 'viewer',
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
  if (status === 401 || status === 403 || status === 400 || status === 422) {
    return new SessionRefusalError('refused', status);
  }
  return new SessionRefusalError('unavailable', status);
};

/** The status of a failed answer, when there was one. */
const theStatusOf = (error: unknown): number | undefined => {
  if (typeof error !== 'object' || error === null) return undefined;
  const response = (error as { response?: { status?: unknown } }).response;
  const status = response?.status;
  return typeof status === 'number' ? status : undefined;
};
