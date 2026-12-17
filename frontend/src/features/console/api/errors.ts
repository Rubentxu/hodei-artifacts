/**
 * What the API answered, translated into what the console says.
 *
 * The answers are different and the console has to tell them apart:
 *
 * - a **permission** that was refused: the resource exists, and this
 *   caller may not touch it.
 * - an **absence**: there is nothing there. The API answers the same way
 *   when the resource belongs to another account, and the console does
 *   not get to know which of the two it was.
 * - a **corruption**: what is stored cannot be read, and somebody has to
 *   fix it.
 * - an **indeterminacy**: the decision could not be taken. Nobody said
 *   no, and nobody said yes either.
 *
 * A console that answers "nothing here" to all four is lying about three
 * of them, and the lie is the one that costs the most: a page that says
 * "there is no package here" when what happened is that the catalog
 * could not be read sends somebody looking for a package that is there.
 */

/** The kinds of failure the API tells apart. */
export type FailureKind =
  | 'unauthenticated'
  | 'permission'
  | 'absence'
  | 'invalid'
  | 'conflict'
  | 'limit'
  | 'stale'
  | 'corruption'
  | 'indeterminate'
  | 'unavailable'
  | 'refused';

/** A failure, with what the console says about it. */
export interface Failure {
  kind: FailureKind;
  /** What the console says. It never names a resource of another account. */
  message: string;
  /** The status the API answered with, when there was one. */
  status?: number;
  /** The correlation id of the failed request, when one was resolved. */
  correlationId?: string;
}

/** What the console says about each kind of failure. */
const MESSAGES: Record<FailureKind, string> = {
  unauthenticated: 'Your credential is not valid. Sign in again.',
  permission: 'You are not allowed to do this.',
  absence: 'There is nothing here.',
  invalid: 'The request was not understood.',
  conflict: 'It already exists.',
  limit: 'The maximum number has been reached.',
  stale:
    'The configuration changed since you read it. Nothing was written: read the current configuration and try again.',
  corruption: 'What is stored cannot be read.',
  indeterminate: 'The decision could not be taken.',
  unavailable: 'The service cannot answer right now.',
  refused: 'The trust policy did not allow it.',
};

/** The kind of a status, when the body does not say one. */
const BY_STATUS: Record<number, FailureKind> = {
  400: 'invalid',
  401: 'unauthenticated',
  403: 'permission',
  404: 'absence',
  409: 'conflict',
  412: 'stale',
  422: 'refused',
  500: 'indeterminate',
  501: 'unavailable',
  502: 'indeterminate',
  503: 'unavailable',
  504: 'unavailable',
};

/** Whether the body carries a kind the console knows. */
const isKnownKind = (value: unknown): value is FailureKind =>
  typeof value === 'string' && value in MESSAGES;

/**
 * The failure of a request.
 *
 * The body of the API says the kind when it can: a corrupt row and a
 * decision that could not be taken are both a 500, and the status alone
 * cannot tell them apart. The status is the fallback, and the fallback
 * of a 500 is the indeterminacy: what the API could not decide is what
 * the console cannot either.
 */
export const failureOf = (error: unknown): Failure => {
  const correlationId = theCorrelationOf(error);
  const correlationField = correlationId ? { correlationId } : {};
  const response = theResponse(error);
  if (!response) {
    return {
      kind: 'unavailable',
      message: MESSAGES.unavailable,
      ...correlationField,
    };
  }
  const status = response.status;
  const kind = theKindOf(response.data) ?? BY_STATUS[status] ?? 'indeterminate';
  return {
    kind,
    // A validation failure carries the precise reason the server gave
    // for this caller's own request, so the person can fix it. Every
    // other kind keeps its generic message: what the server says there
    // may name a principal or a resource, and the console never does.
    message:
      kind === 'invalid'
        ? (theServerMessageOf(response.data) ?? MESSAGES[kind])
        : MESSAGES[kind],
    status,
    ...correlationField,
  };
};

/**
 * What a failure means for the availability of the service behind it.
 *
 * The four answers a panel has to tell apart, because each one asks
 * for a different next step:
 *
 * - `denied`: the caller may not do this (permission or credential).
 * - `unknown`: the service answered 405 or 501 without the
 *   capabilities contract declaring the service disabled. An isolated
 *   405 or 501 never proves a configuration cause, so it is unknown
 *   availability and never "disabled".
 * - `transient`: the service could not answer right now (503, 504,
 *   502, 500 or no answer at all). This is the only state a retry can
 *   solve as an interruption.
 * - `absence`: there is nothing there under this account. Missing
 *   data is not missing permission.
 * - `other`: every remaining kind, told by `FailureNotice` alone.
 */
export type FailureAvailability =
  | 'denied'
  | 'unknown'
  | 'transient'
  | 'absence'
  | 'other';

/** The availability a failure carries, by status before kind. */
export const availabilityOfFailure = (
  failure: Failure
): FailureAvailability => {
  if (failure.status === 405 || failure.status === 501) return 'unknown';
  if (failure.kind === 'permission' || failure.kind === 'unauthenticated') {
    return 'denied';
  }
  if (failure.kind === 'unavailable' || failure.kind === 'indeterminate') {
    return 'transient';
  }
  if (failure.kind === 'absence') return 'absence';
  return 'other';
};

/**
 * Whether retrying this request can solve an interruption.
 *
 * Only a transient failure qualifies: a 405 or 501 must never be
 * retried automatically, because the answer will not change until
 * the deployment does, and retrying it only repeats the same refusal.
 */
export const isTransientFailure = (error: unknown): boolean =>
  availabilityOfFailure(failureOf(error)) === 'transient';

/**
 * The kinds of failure that are the service's to answer for.
 *
 * A validation failure is the caller's to fix, and the expected
 * answers (a refusal, an absence, a conflict) already say what
 * happened: none of them gains a support diagnostic. What is
 * stored cannot be read, what could not be decided and what the
 * service could not answer are the failures a person takes to
 * support, and those are the ones that offer a summary.
 */
const SUPPORT_SUMMARY_KINDS: ReadonlySet<FailureKind> = new Set([
  'corruption',
  'indeterminate',
  'unavailable',
]);

/** Whether a failure offers a summary a person can take to support. */
export const offersSupportSummary = (failure: Failure): boolean =>
  SUPPORT_SUMMARY_KINDS.has(failure.kind);

// The server keeps a caller-supplied x-request-id as the reference
// of a request only when it is at most 128 visible ASCII
// characters; anything else is replaced there before the request
// is traced or audited. A summary quotes an id under the same
// rule, so the reference it carries is the one support can find.
const reliableReference = (value: string | undefined): string | undefined => {
  if (value === undefined) return undefined;
  if (value.length === 0 || value.length > 128) return undefined;
  if (/[^\x21-\x7E]/.test(value)) return undefined;
  return value;
};

/** The status of an answer, when it is a status an answer can carry. */
const validStatus = (status: number | undefined): number | undefined =>
  status !== undefined &&
  Number.isInteger(status) &&
  status >= 100 &&
  status <= 599
    ? status
    : undefined;

// A caller-supplied operation is a closed label the calling
// component owns, never text from the request or the answer. It is
// still flattened to one bounded line before it can enter a summary.
const operationLabel = (operation: string | undefined): string | undefined => {
  if (operation === undefined) return undefined;
  const flattened = operation.replace(/\s+/g, ' ').trim().slice(0, 80);
  return flattened === '' ? undefined : flattened;
};

/** The operation a summary names when the caller does not. */
const DEFAULT_OPERATIONS: Partial<Record<FailureKind, string>> = {
  corruption: 'Reading stored data',
  indeterminate: 'Completing the request',
  unavailable: 'Contacting the service',
};

/**
 * The brief summary of a failure that a person can copy for support.
 *
 * It is built only from closed fields: the operation, the status
 * when the service answered, and the reference when one resolution
 * step found an id the server keeps. The failure message, the
 * request and the response headers never enter it, so nothing the
 * server or the caller sent can be quoted back. When no answer
 * arrived there is no reference to quote — an id that only this
 * client saw is not a reference support can find — and the summary
 * says so instead of inventing a server identifier.
 */
export const supportSummaryOf = (
  failure: Failure,
  operation?: string
): string | undefined => {
  if (!offersSupportSummary(failure)) return undefined;
  const status = validStatus(failure.status);
  const reference =
    status === undefined ? undefined : reliableReference(failure.correlationId);
  const lines = [
    'Hodei console failure',
    `Operation: ${operationLabel(operation) ?? DEFAULT_OPERATIONS[failure.kind] ?? 'Contacting the service'}`,
  ];
  lines.push(
    status === undefined ? 'Response: none received' : `Status: ${status}`
  );
  lines.push(
    reference === undefined
      ? 'Reference: none available'
      : `Reference: ${reference}`
  );
  return lines.join('\n');
};

/**
 * The reasons of a refusal, when the API gave them.
 *
 * A promotion that the trust policy does not allow comes with the reasons
 * why, and the console shows them: a refusal without its reasons sends the
 * person looking for a mistake that is not theirs.
 */
export const theReasonsOf = (error: unknown): string[] => {
  const response = theResponse(error);
  if (!response) return [];
  const data = response.data;
  if (typeof data !== 'object' || data === null) return [];
  const reasons = (data as { reasons?: unknown }).reasons;
  if (!Array.isArray(reasons)) return [];
  return reasons.filter(
    (reason): reason is string => typeof reason === 'string'
  );
};

/**
 * The precise message the body declares, when it declares a non-blank one.
 * Also read where a section rewords one status with its own precise
 * motive, as the trusted-publishers registration does with its 409.
 */
export const theServerMessageOf = (data: unknown): string | undefined => {
  // Some surfaces answer a validation failure as plain text rather than
  // JSON: the text is the precise reason for this caller's own request.
  if (typeof data === 'string') {
    const trimmed = data.trim();
    return trimmed === '' ? undefined : trimmed;
  }
  if (typeof data !== 'object' || data === null) return undefined;
  const message = (data as { message?: unknown }).message;
  if (typeof message !== 'string') return undefined;
  const trimmed = message.trim();
  return trimmed === '' ? undefined : trimmed;
};

/** The kind that the body declares, when it declares one. */
const theKindOf = (data: unknown): FailureKind | undefined => {
  if (typeof data !== 'object' || data === null) return undefined;
  const body = data as { error?: unknown; kind?: unknown };
  if (isKnownKind(body.kind)) return body.kind;
  if (isKnownKind(body.error)) return body.error;
  return undefined;
};

/** The response of a failed request, when there was one. */
interface FailedResponse {
  status: number;
  data: unknown;
  headers?: unknown;
}

/** The response of an error, without assuming it is an axios error. */
const theResponse = (error: unknown): FailedResponse | undefined => {
  if (typeof error !== 'object' || error === null) return undefined;
  const candidate = error as {
    response?: { status?: unknown; data?: unknown; headers?: unknown };
    isAxiosError?: boolean;
  };
  const response = candidate.response;
  if (!response || typeof response.status !== 'number') return undefined;
  return {
    status: response.status,
    data: response.data,
    headers: response.headers,
  };
};

// Empty or blank counts as absent at every resolution step, mirroring
// the shared API client: body correlation_id, then response header,
// then the id the client sent.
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
 * The correlation id of a failed request: the body correlation_id when
 * it is not blank, then the response x-request-id header, then the id
 * the client sent (attached by the guard, stamped on the config, or
 * carried in the config headers).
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
