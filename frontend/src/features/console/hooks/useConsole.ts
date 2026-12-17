/**
 * The hooks of the console.
 *
 * They ask the API and they say what happened. The failure of a request
 * is kept as a failure —with its kind— and not flattened into a
 * message: the console has to be able to tell a permission that was
 * refused from a thing that is not there.
 */

import { useEffect, useRef } from 'react';
import axios from 'axios';
import {
  useInfiniteQuery,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query';

import {
  selectPrincipalSessionKey,
  useAuthStore,
} from '@/shared/stores/auth.store';
import * as api from '../api/consoleApi';
import type { RevokeBody, SearchParams } from '../api/consoleApi';
import type {
  CreateRepositoryBody,
  PatchRepositoryConfigurationBody,
  PublisherSpecBody,
  RepositoryFreezeDeclaration,
} from '../api/types';
import { isTransientFailure } from '../api/errors';
import {
  deploymentFeatureAvailability,
  type DeploymentFeature,
  type DeploymentFeatureAvailability,
} from '../lib/deploymentFeatures';

const KEYS = {
  /** Everything the console asks for, scoped by principal session. */
  root: (session: string) => ['console', session] as const,
  repositories: (session: string) =>
    ['console', session, 'repositories'] as const,
  capabilities: (session: string) =>
    ['console', session, 'capabilities'] as const,
  accountUsage: (session: string) =>
    ['console', session, 'account-usage'] as const,
  search: (session: string, params: SearchParams) =>
    ['console', session, 'search', params] as const,
  package: (session: string, repository: string, path: string) =>
    ['console', session, 'package', repository, path] as const,
  repositoryConfiguration: (session: string, name: string) =>
    ['console', session, 'repository-configuration', name] as const,
  auditEvents: (session: string, limit: number) =>
    ['console', session, 'audit-events', limit] as const,
  auditSources: (session: string) =>
    ['console', session, 'audit-sources'] as const,
  riskAssessment: (session: string, artifactHrn: string) =>
    ['console', session, 'risk-assessment', artifactHrn] as const,
  runtimeObservations: (session: string, artifactHrn: string) =>
    ['console', session, 'runtime-observations', artifactHrn] as const,
  artifactUsage: (session: string, repository: string, digest: string) =>
    ['console', session, 'artifact-usage', repository, digest] as const,
  trustedPublishers: (session: string, name: string) =>
    ['console', session, 'trusted-publishers', name] as const,
};

/**
 * Tracks the active principal session and cancels/evicts queries from any
 * previous session as soon as logout or principal switch occurs.
 */
const useConsoleSessionGuard = (): string => {
  const client = useQueryClient();
  const session = useAuthStore(selectPrincipalSessionKey);
  const prevSessionRef = useRef(session);

  useEffect(() => {
    const prevSession = prevSessionRef.current;
    if (prevSession !== session) {
      prevSessionRef.current = session;
      void client.cancelQueries({ queryKey: KEYS.root(prevSession) });
      client.removeQueries({ queryKey: KEYS.root(prevSession) });
    }
  }, [client, session]);

  return session;
};

/**
 * Resets mutation state and aborts in-flight work if the session changes.
 */
const useSessionMutationGuard = (reset: () => void) => {
  const session = useConsoleSessionGuard();
  const prevSessionRef = useRef(session);
  const resetRef = useRef(reset);
  resetRef.current = reset;

  useEffect(() => {
    if (prevSessionRef.current !== session) {
      prevSessionRef.current = session;
      resetRef.current();
    }
  }, [session]);

  return session;
};

const runGuardedMutation = async <T>(
  execute: (signal: AbortSignal) => Promise<T>
): Promise<T> => {
  const startEpoch = useAuthStore.getState().sessionEpoch;
  const controller = new AbortController();

  const unsubscribe = useAuthStore.subscribe(nextState => {
    if (nextState.sessionEpoch !== startEpoch) {
      controller.abort();
    }
  });

  try {
    const data = await execute(controller.signal);
    if (useAuthStore.getState().sessionEpoch !== startEpoch) {
      throw new axios.CanceledError(
        'Session changed while mutation was in flight'
      );
    }
    return data;
  } finally {
    unsubscribe();
  }
};

const captureMutationSession = () => {
  const state = useAuthStore.getState();
  return {
    epoch: state.sessionEpoch,
    session: selectPrincipalSessionKey(state),
  };
};

/** The repositories of the account that the principal may read. */
export const useRepositories = (enabled = true) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.repositories(session),
    queryFn: ({ signal }) => api.listRepositories(signal),
    enabled,
  });
};

/**
 * The usage and quota limits of the authenticated principal's own account.
 *
 * Scoped by the active principal/session so switching accounts never leaks
 * cached usage data from a previous principal.
 */
export const useAccountUsage = () => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.accountUsage(session),
    queryFn: ({ signal }) => api.accountUsage(signal),
  });
};

/**
 * What can be created.
 *
 * It is asked once and kept: the answer is a fact of the deployment, and
 * it does not change while the console is open.
 */
export const useCapabilities = (enabled = true) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.capabilities(session),
    queryFn: ({ signal }) => api.capabilities(signal),
    staleTime: 300_000,
    enabled,
  });
};

/**
 * Whether the deployment declares `feature` (see
 * `deploymentFeatures`): `pending` while the capabilities answer is
 * in flight, `unknown` when it could not be read, and otherwise the
 * verdict the answer itself gives.
 */
export const useDeploymentFeature = (
  feature: DeploymentFeature
): DeploymentFeatureAvailability | 'pending' => {
  const capabilities = useCapabilities();
  if (capabilities.isPending) {
    return 'pending';
  }
  if (capabilities.error) {
    return 'unknown';
  }
  return deploymentFeatureAvailability(capabilities.data, feature);
};

/** A page of the search of the catalog. */
export const useSearch = (params: SearchParams, enabled = true) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.search(session, params),
    queryFn: ({ signal }) => api.search(params, signal),
    enabled,
  });
};

/** The detail of a package. */
export const usePackage = (repository: string, path: string) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.package(session, repository, path),
    queryFn: ({ signal }) => api.packageDetail(repository, path, signal),
    enabled: repository.length > 0 && path.length > 0,
  });
};

/**
 * The caller's durable audit history, walked by cursor.
 *
 * The cursor is opaque: the walk continues only with the `next_cursor`
 * the previous page served, and stops where the service serves none.
 */
export const useAuditEvents = (limit = 50) => {
  const session = useConsoleSessionGuard();
  return useInfiniteQuery({
    queryKey: KEYS.auditEvents(session, limit),
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam, signal }) =>
      api.auditEvents({ limit, cursor: pageParam }, signal),
    getNextPageParam: lastPage => lastPage.next_cursor ?? undefined,
  });
};

/** The state of the audit delivery sources of this deployment. */
export const useAuditSources = () => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.auditSources(session),
    queryFn: ({ signal }) => api.auditSources(signal),
  });
};

/** The contextual risk assessment of one artifact, when one is scoped. */
export const useRiskAssessment = (artifactHrn: string, enabled = true) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.riskAssessment(session, artifactHrn),
    queryFn: ({ signal }) => api.riskAssessment(artifactHrn, signal),
    enabled: enabled && artifactHrn.length > 0,
  });
};

/** The admitted runtime observations of one artifact, when scoped. */
export const useRuntimeObservations = (artifactHrn: string, enabled = true) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.runtimeObservations(session, artifactHrn),
    queryFn: ({ signal }) => api.runtimeObservations(artifactHrn, signal),
    enabled: enabled && artifactHrn.length > 0,
  });
};

/** The registered use of one exact triple, when repository and digest scope it. */
export const useArtifactUsage = (
  repository: string,
  digest: string,
  enabled = true
) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.artifactUsage(session, repository, digest),
    queryFn: ({ signal }) => api.artifactUsage(repository, digest, signal),
    enabled: enabled && repository.length > 0 && digest.length > 0,
  });
};

/** The creation of a repository of the catalog. */
export const useCreateRepository = () => {
  const client = useQueryClient();
  const mutation = useMutation({
    onMutate: captureMutationSession,
    mutationFn: (body: CreateRepositoryBody) =>
      runGuardedMutation(signal => api.createRepository(body, signal)),
    onSuccess: (_data, _variables, context) => {
      if (context && useAuthStore.getState().sessionEpoch === context.epoch) {
        void client.invalidateQueries({
          queryKey: KEYS.repositories(context.session),
        });
      }
    },
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/**
 * The effective configuration of a repository.
 *
 * It is asked when the management of the repository is opened, and
 * re-read after every accepted edit: what the card shows is what the
 * service serves now, never what an edit hoped to leave behind.
 */
export const useRepositoryConfiguration = (name: string, enabled = true) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.repositoryConfiguration(session, name),
    queryFn: ({ signal }) => api.repositoryConfiguration(name, signal),
    enabled: enabled && name.length > 0,
  });
};

/** Invalidates the configuration now read, keeping the mutation pending. */
const useConfigurationRefresh = (name: string) => {
  const client = useQueryClient();
  return (_data: unknown, _variables: unknown, context: unknown) => {
    const captured = context as { epoch: number; session: string } | undefined;
    if (captured && useAuthStore.getState().sessionEpoch === captured.epoch) {
      return client.invalidateQueries({
        queryKey: KEYS.repositoryConfiguration(captured.session, name),
      });
    }
  };
};

/** An edit of the declared configuration of a repository. */
export const usePatchRepositoryConfiguration = (name: string) => {
  const refresh = useConfigurationRefresh(name);
  const mutation = useMutation({
    onMutate: captureMutationSession,
    mutationFn: (body: PatchRepositoryConfigurationBody) =>
      runGuardedMutation(signal =>
        api.patchRepositoryConfiguration(name, body, signal)
      ),
    onSuccess: refresh,
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/** The declaration of a publication freeze of a repository. */
export const useFreezeRepository = (name: string) => {
  const refresh = useConfigurationRefresh(name);
  const mutation = useMutation({
    onMutate: captureMutationSession,
    mutationFn: ({
      declaration,
      expectedVersion,
    }: {
      declaration: RepositoryFreezeDeclaration;
      expectedVersion?: number;
    }) =>
      runGuardedMutation(signal =>
        api.freezeRepository(name, declaration, expectedVersion, signal)
      ),
    onSuccess: refresh,
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/** The release of the publication freeze of a repository. */
export const useReleaseRepositoryFreeze = (name: string) => {
  const refresh = useConfigurationRefresh(name);
  const mutation = useMutation({
    onMutate: captureMutationSession,
    mutationFn: (expectedVersion?: number) =>
      runGuardedMutation(signal =>
        api.releaseRepositoryFreeze(name, expectedVersion, signal)
      ),
    onSuccess: refresh,
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/**
 * The trusted publishers of a repository.
 *
 * They are asked when the management of the repository is opened, and
 * re-read after every accepted registration or removal: what the card
 * shows is what the registry serves now.
 */
export const useTrustedPublishers = (name: string, enabled = true) => {
  const session = useConsoleSessionGuard();
  return useQuery({
    queryKey: KEYS.trustedPublishers(session, name),
    queryFn: ({ signal }) => api.listTrustedPublishers(name, signal),
    enabled: enabled && name.length > 0,
    // A 405 or 501 is not an interruption: it will not heal by
    // asking again, and an older deployment answers it on every
    // retry. Only a transient failure is retried automatically.
    retry: (failureCount, error) =>
      failureCount < 3 && isTransientFailure(error),
  });
};

/** Invalidates the trusted publishers now read, keeping the mutation pending. */
const useTrustedPublishersRefresh = (name: string) => {
  const client = useQueryClient();
  return (_data: unknown, _variables: unknown, context: unknown) => {
    const captured = context as { epoch: number; session: string } | undefined;
    if (captured && useAuthStore.getState().sessionEpoch === captured.epoch) {
      return client.invalidateQueries({
        queryKey: KEYS.trustedPublishers(captured.session, name),
      });
    }
  };
};

/** The registration of a trusted publisher of a repository. */
export const usePutTrustedPublisher = (name: string) => {
  const refresh = useTrustedPublishersRefresh(name);
  const mutation = useMutation({
    onMutate: captureMutationSession,
    mutationFn: ({ id, body }: { id: string; body: PublisherSpecBody }) =>
      runGuardedMutation(signal =>
        api.putTrustedPublisher(name, id, body, signal)
      ),
    onSuccess: refresh,
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/** The removal of a trusted publisher of a repository. */
export const useDeleteTrustedPublisher = (name: string) => {
  const refresh = useTrustedPublishersRefresh(name);
  const mutation = useMutation({
    onMutate: captureMutationSession,
    mutationFn: (id: string) =>
      runGuardedMutation(signal =>
        api.deleteTrustedPublisher(name, id, signal)
      ),
    onSuccess: refresh,
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/** The promotion of a content to the trusted channel. */
export const usePromote = () => {
  const client = useQueryClient();
  const mutation = useMutation({
    onMutate: captureMutationSession,
    mutationFn: ({
      repository,
      path,
      digest,
    }: {
      repository: string;
      path: string;
      digest: string;
    }) =>
      runGuardedMutation(signal =>
        api.promote(repository, path, digest, signal)
      ),
    onSuccess: (_data, _variables, context) => {
      // Invalidate only the active principal's queries and keep the mutation
      // pending until the refreshed trust state has been fetched.
      if (context && useAuthStore.getState().sessionEpoch === context.epoch) {
        return client.invalidateQueries({
          queryKey: KEYS.root(context.session),
        });
      }
    },
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/** The revocation of a concession. */
export const useRevoke = () => {
  const client = useQueryClient();
  const mutation = useMutation({
    onMutate: captureMutationSession,
    mutationFn: (body: RevokeBody) =>
      runGuardedMutation(signal => api.revoke(body, signal)),
    onSuccess: (_data, _variables, context) => {
      // Keep the mutation pending until the active session sees its refreshed
      // trust state; never invalidate queries belonging to another principal.
      if (context && useAuthStore.getState().sessionEpoch === context.epoch) {
        return client.invalidateQueries({
          queryKey: KEYS.root(context.session),
        });
      }
    },
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/** A read-only investigation of an artefact. */
export const useInvestigate = () => {
  const mutation = useMutation({
    mutationFn: api.investigate,
    // Never repeated automatically: a 405 or 501 answers the same
    // until the deployment changes, and a transient interruption is
    // retried by the person from the panel, which offers it only for
    // that state.
    retry: false,
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};

/** On-demand freshness check for an existing investigation report. */
export const useInvestigateFreshness = () => {
  const mutation = useMutation({
    mutationFn: api.investigateFreshness,
    // As with the investigation itself: no automatic repetition —
    // the freshness check button is the retry a person controls.
    retry: false,
  });
  useSessionMutationGuard(mutation.reset);
  return mutation;
};
