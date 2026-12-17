/**
 * The client of the console.
 *
 * It talks to the real API: there is no mock behind it and no adapter
 * that renames what the API says. The credential travels in the header,
 * the account is the one of the verified principal, and what comes back
 * is what the API answered.
 *
 * The paths are relative on purpose: the development server proxies
 * `/api` to the service, and the service that serves the console is the
 * same one that serves the API. The address of the API is the one the
 * service wrote into the document that opened the console, and not a
 * value compiled here: a build that carried an address would only be
 * valid on the machine that built it.
 */

import axios, {
  type AxiosInstance,
  type InternalAxiosRequestConfig,
} from 'axios';

import { apiBaseUrl } from '@/shared/lib/runtimeConfig';
import { useAuthStore } from '@/shared/stores/auth.store';
import type { components, paths } from '@/shared/types/api-contract.generated';
import { encodeAssetPath } from '../lib/packageReference';
import type {
  AccountUsage,
  ArtifactUsage,
  AuditEventsPage,
  AuditSources,
  Capabilities,
  CitationView,
  DownloadAction,
  FreshnessRequest,
  FreshnessResponse,
  InvestigationReport,
  InvestigationRequest,
  PackageView,
  PatchRepositoryConfigurationBody,
  PromotionResult,
  PublisherSpecBody,
  RepositoryConfiguration,
  RepositoryFreezeDeclaration,
  RepositoryFreezeResult,
  RepositoryList,
  RepositorySummary,
  RevokeResult,
  RiskAssessment,
  RuntimeObservations,
  SearchPage,
  TrustedPublisher,
} from './types';

/** The filters of the search, as the client writes them. */
export interface SearchParams {
  repository?: string;
  package?: string;
  version?: string;
  digest?: string;
  tag?: string;
  attribute?: string;
  text?: string;
  limit?: number;
  offset?: number;
}

/** The body of a revocation. */
export type RevokeBody = components['schemas']['RevokeRequestBody'];

type SessionGuardedConfig = InternalAxiosRequestConfig & {
  _sessionEpoch?: number;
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

/** The correlation id an error resolves to: body, then header, then sent. */
const resolveCorrelation = (
  error: unknown,
  config?: SessionGuardedConfig
): string | undefined => {
  const response = (
    error as {
      response?: { data?: unknown; headers?: unknown };
    } | null
  )?.response;
  const data = response?.data;
  const body =
    data !== null && typeof data === 'object' && !Array.isArray(data)
      ? (data as Record<string, unknown>)
      : undefined;
  return (
    nonBlankCorrelation(body?.correlation_id) ??
    headerCorrelation(response?.headers) ??
    nonBlankCorrelation(config?._correlationId)
  );
};

/** Binds a client to the session: the credential and the epoch guard. */
export const attachSessionGuard = (instance: AxiosInstance): void => {
  instance.interceptors.request.use(config => {
    const guarded = config as SessionGuardedConfig;
    const { token, sessionEpoch } = useAuthStore.getState();
    guarded._sessionEpoch = sessionEpoch;
    if (token) {
      guarded.headers.Authorization = `Bearer ${token}`;
    }
    // A caller-supplied x-request-id travels untouched; otherwise this
    // guard stamps a fresh one, owned by this single request.
    const callerCorrelation = headerCorrelation(guarded.headers);
    if (callerCorrelation) {
      guarded._correlationId = callerCorrelation;
    } else {
      const generatedCorrelationId = newCorrelationId();
      guarded._correlationId = generatedCorrelationId;
      guarded.headers.set('x-request-id', generatedCorrelationId);
    }
    return guarded;
  });

  instance.interceptors.response.use(
    response => {
      const startEpoch = (response.config as SessionGuardedConfig)
        ._sessionEpoch;
      if (
        startEpoch !== undefined &&
        startEpoch !== useAuthStore.getState().sessionEpoch
      ) {
        return Promise.reject(
          new axios.CanceledError('Session changed while request was in flight')
        );
      }
      return response;
    },
    (error: unknown) => {
      const config = (error as { config?: SessionGuardedConfig } | null)
        ?.config;
      const startEpoch = config?._sessionEpoch;
      if (
        startEpoch !== undefined &&
        startEpoch !== useAuthStore.getState().sessionEpoch
      ) {
        return Promise.reject(
          new axios.CanceledError('Session changed while request was in flight')
        );
      }
      if (axios.isCancel(error)) {
        return Promise.reject(error);
      }
      // The raw error travels unchanged except for the resolved
      // correlation id, attached additively for failureOf and callers.
      const correlationId = resolveCorrelation(error, config);
      if (correlationId && error !== null && typeof error === 'object') {
        (error as { correlationId?: string }).correlationId = correlationId;
      }
      return Promise.reject(error);
    }
  );
};

const client: AxiosInstance = axios.create({
  baseURL: apiBaseUrl(),
  timeout: 30000,
  headers: { 'Content-Type': 'application/json' },
});
attachSessionGuard(client);

/**
 * The client of the content surface.
 *
 * The content is not under `/api/v1`: it is served where the protocol
 * says it is, at the root of the service. The credential travels the
 * same way, because a download that needs a link with the token in it
 * would put the token in a place where it ends up in the history of
 * somebody's browser.
 */
const content: AxiosInstance = axios.create({
  baseURL: '/',
  timeout: 120000,
});
attachSessionGuard(content);

/** The repositories of the account that the principal may read. */
export const listRepositories = async (
  signal?: AbortSignal
): Promise<
  paths['/api/v1/catalog/repositories']['get']['responses'][200]['content']['application/json']
> => {
  const response = await client.get<RepositoryList>('/catalog/repositories', {
    signal,
  });
  return response.data;
};

/** What can be created. */
export const capabilities = async (
  signal?: AbortSignal
): Promise<
  paths['/api/v1/capabilities']['get']['responses'][200]['content']['application/json']
> => {
  const response = await client.get<Capabilities>('/capabilities', { signal });
  return response.data;
};

/**
 * The usage and quota limits of the authenticated principal's own account.
 *
 * There is no account parameter: the server derives the account from the
 * verified credential in the Authorization header.
 */
export const accountUsage = async (
  signal?: AbortSignal
): Promise<
  paths['/api/v1/account/usage']['get']['responses'][200]['content']['application/json']
> => {
  const response = await client.get<AccountUsage>('/account/usage', { signal });
  return response.data;
};

/** The parameters of one audit history page, as the client writes them. */
export interface AuditEventsParams {
  limit?: number;
  cursor?: string;
}

/**
 * One page of the caller's durable audit history.
 *
 * The contract paginates by cursor only: there is no time, entity or
 * action filter parameter. `limit` is capped by the service at 100 and
 * zero is refused.
 */
export const auditEvents = async (
  params: AuditEventsParams,
  signal?: AbortSignal
): Promise<AuditEventsPage> => {
  const response = await client.get<AuditEventsPage>('/audit/events', {
    params,
    signal,
  });
  return response.data;
};

/** The state of the audit delivery sources: queue counts, no entries. */
export const auditSources = async (
  signal?: AbortSignal
): Promise<AuditSources> => {
  const response = await client.get<AuditSources>('/observability/sources', {
    signal,
  });
  return response.data;
};

/**
 * The contextual risk assessment of one artifact of the caller's account.
 *
 * `artifact_hrn` is required: absent or malformed is a 400.
 */
export const riskAssessment = async (
  artifactHrn: string,
  signal?: AbortSignal
): Promise<RiskAssessment> => {
  const response = await client.get<RiskAssessment>('/risk/assessments', {
    params: { artifact_hrn: artifactHrn },
    signal,
  });
  return response.data;
};

/**
 * The admitted runtime observations of one artifact of the caller's account.
 *
 * `artifact_hrn` is required: absent or malformed is a 400.
 */
export const runtimeObservations = async (
  artifactHrn: string,
  signal?: AbortSignal
): Promise<RuntimeObservations> => {
  const response = await client.get<RuntimeObservations>(
    '/runtime/observations',
    { params: { artifact_hrn: artifactHrn }, signal }
  );
  return response.data;
};

/**
 * The registered use of one exact repository/digest triple.
 *
 * Both parameters are required: absent, empty or a malformed digest is
 * a 400.
 */
export const artifactUsage = async (
  repository: string,
  digest: string,
  signal?: AbortSignal
): Promise<ArtifactUsage> => {
  const response = await client.get<ArtifactUsage>(
    '/observability/artifact-usage',
    { params: { repository, digest }, signal }
  );
  return response.data;
};

/** The creation of a repository of the catalog. */
export const createRepository = async (
  body: paths['/api/v1/catalog/repositories']['post']['requestBody']['content']['application/json'],
  signal?: AbortSignal
): Promise<
  paths['/api/v1/catalog/repositories']['post']['responses'][201]['content']['application/json']
> => {
  const response = await client.post<RepositorySummary>(
    '/catalog/repositories',
    body,
    { signal }
  );
  return response.data;
};

/** The configuration path of a repository, as the client writes it. */
const configurationPath = (name: string): string =>
  `/catalog/repositories/${encodeURIComponent(name)}/configuration`;

/** The freeze path of a repository, as the client writes it. */
const freezePath = (name: string): string =>
  `/catalog/repositories/${encodeURIComponent(name)}/freeze`;

/**
 * The `If-Match` header of a conditional write, when the caller read a
 * configuration version: the version the service served, quoted as an
 * ETag carries it.
 */
const versionHeader = (
  expectedVersion?: number
): Record<string, string> | undefined =>
  expectedVersion === undefined
    ? undefined
    : { 'If-Match': `"${expectedVersion}"` };

/** The effective, redacted configuration of a repository. */
export const repositoryConfiguration = async (
  name: string,
  signal?: AbortSignal
): Promise<
  paths['/api/v1/catalog/repositories/{name}/configuration']['get']['responses'][200]['content']['application/json']
> => {
  const response = await client.get<RepositoryConfiguration>(
    configurationPath(name),
    { signal }
  );
  return response.data;
};

/**
 * An edit of the declared configuration.
 *
 * The body names only what the contract accepts — tags, admission,
 * freeze — plus the version the editor read; a field the body omits
 * is preserved by the service exactly as it is.
 */
export const patchRepositoryConfiguration = async (
  name: string,
  body: PatchRepositoryConfigurationBody,
  signal?: AbortSignal
): Promise<
  paths['/api/v1/catalog/repositories/{name}/configuration']['patch']['responses'][200]['content']['application/json']
> => {
  const response = await client.patch<RepositoryConfiguration>(
    configurationPath(name),
    body,
    { signal }
  );
  return response.data;
};

/** The declaration of a publication freeze, conditionally on the read version. */
export const freezeRepository = async (
  name: string,
  declaration: RepositoryFreezeDeclaration,
  expectedVersion?: number,
  signal?: AbortSignal
): Promise<
  paths['/api/v1/catalog/repositories/{name}/freeze']['put']['responses'][200]['content']['application/json']
> => {
  const response = await client.put<RepositoryFreezeResult>(
    freezePath(name),
    declaration,
    { signal, headers: versionHeader(expectedVersion) }
  );
  return response.data;
};

/** The release of a publication freeze, conditionally on the read version. */
export const releaseRepositoryFreeze = async (
  name: string,
  expectedVersion?: number,
  signal?: AbortSignal
): Promise<
  paths['/api/v1/catalog/repositories/{name}/freeze']['delete']['responses'][200]['content']['application/json']
> => {
  const response = await client.delete<RepositoryFreezeResult>(
    freezePath(name),
    { signal, headers: versionHeader(expectedVersion) }
  );
  return response.data;
};

/** The trusted publishers path of a repository, as the client writes it. */
const trustedPublishersPath = (repository: string): string =>
  `/trusted-publishers/${encodeURIComponent(repository)}`;

/** The path of one trusted publisher, as the client writes it. */
const trustedPublisherPath = (repository: string, id: string): string =>
  `${trustedPublishersPath(repository)}/${encodeURIComponent(id)}`;

/** The trusted publishers registered for a repository of the account. */
export const listTrustedPublishers = async (
  repository: string,
  signal?: AbortSignal
): Promise<
  paths['/api/v1/trusted-publishers/{repository}']['get']['responses'][200]['content']['application/json']
> => {
  const response = await client.get<TrustedPublisher[]>(
    trustedPublishersPath(repository),
    { signal }
  );
  return response.data;
};

/**
 * The registration of a trusted publisher under a caller-chosen id.
 *
 * Registering an id that already exists replaces its binding; the
 * answer is the publisher exactly as it was stored.
 */
export const putTrustedPublisher = async (
  repository: string,
  id: string,
  body: PublisherSpecBody,
  signal?: AbortSignal
): Promise<
  paths['/api/v1/trusted-publishers/{repository}/{id}']['put']['responses'][200]['content']['application/json']
> => {
  const response = await client.put<TrustedPublisher>(
    trustedPublisherPath(repository, id),
    body,
    { signal }
  );
  return response.data;
};

/** The removal of a trusted publisher: its OIDC identity stops publishing here. */
export const deleteTrustedPublisher = async (
  repository: string,
  id: string,
  signal?: AbortSignal
): Promise<void> => {
  await client.delete(trustedPublisherPath(repository, id), { signal });
};

/** A page of the search of the catalog. */
export const search = async (
  params: SearchParams,
  signal?: AbortSignal
): Promise<SearchPage> => {
  const response = await client.get<SearchPage>('/search', { params, signal });
  return response.data;
};

/** The detail of a package. */
export const packageDetail = async (
  repository: string,
  path: string,
  signal?: AbortSignal
): Promise<PackageView> => {
  const response = await client.get<PackageView>(
    `/packages/${encodeURIComponent(repository)}/${encodeAssetPath(path)}`,
    { signal }
  );
  return response.data;
};

/** The promotion of a content to the trusted channel. */
export const promote = async (
  repository: paths['/api/v1/promotions']['post']['requestBody']['content']['application/json']['repository'],
  path: paths['/api/v1/promotions']['post']['requestBody']['content']['application/json']['path'],
  digest: paths['/api/v1/promotions']['post']['requestBody']['content']['application/json']['digest'],
  signal?: AbortSignal
): Promise<
  paths['/api/v1/promotions']['post']['responses'][200]['content']['application/json']
> => {
  const response = await client.post<PromotionResult>(
    '/promotions',
    {
      repository,
      path,
      digest,
    },
    { signal }
  );
  return response.data;
};

/** The revocation of a concession. */
export const revoke = async (
  body: paths['/api/v1/promotions/revoke']['post']['requestBody']['content']['application/json'],
  signal?: AbortSignal
): Promise<
  paths['/api/v1/promotions/revoke']['post']['responses'][200]['content']['application/json']
> => {
  const response = await client.post<RevokeResult>('/promotions/revoke', body, {
    signal,
  });
  return response.data;
};

/**
 * A read-only investigation of an artefact.
 *
 * The subject is the canonical HRN provided by the service, and the
 * question is optional and bounded. Nothing is written or promoted.
 */
export const investigate = async (
  body: InvestigationRequest
): Promise<InvestigationReport> => {
  const response = await client.post<InvestigationReport>(
    '/investigations',
    body
  );
  return response.data;
};

/**
 * On-demand freshness verification of an investigation report.
 *
 * Sends the report's original `subject` and `read_set` verbatim without
 * mutating or reconstructing them. Nothing is written or invalidated.
 */
export const investigateFreshness = async (
  body: FreshnessRequest
): Promise<FreshnessResponse> => {
  const response = await client.post<FreshnessResponse>(
    '/investigations/freshness',
    body
  );
  return response.data;
};

/** Revalidates access and resolves an opaque citation; no client-supplied URL is followed. */
export const resolveCitation = async (
  body: paths['/api/v1/investigations/citations']['post']['requestBody']['content']['application/json'],
  signal?: AbortSignal
): Promise<
  paths['/api/v1/investigations/citations']['post']['responses'][200]['content']['application/json']
> => {
  const response = await client.post<CitationView>(
    '/investigations/citations',
    body,
    { signal }
  );
  return response.data;
};

/**
 * The bytes of an asset.
 *
 * The content is served by the content surface and not by the API, and it
 * needs the credential: the console asks for it and hands it to the
 * browser, instead of building a link with the token inside it.
 */
export const downloadAsset = async (
  action: Extract<DownloadAction, { kind: 'direct' }>,
  signal?: AbortSignal
): Promise<Blob> => {
  if (action.surface !== 'repository' && action.surface !== 'npm') {
    throw new Error('Unsupported content surface');
  }
  const encodedPath = encodeAssetPath(action.path);
  // The npm route parses the original URI and requires literal build-metadata
  // separators. Other content surfaces still decode the usual escaped path.
  const protocolPath =
    action.surface === 'npm' ? encodedPath.replace(/%2B/g, '+') : encodedPath;
  const response = await content.get(
    `/${action.surface}/${encodeURIComponent(action.repository)}/${protocolPath}`,
    { responseType: 'blob', signal }
  );
  return response.data as Blob;
};
