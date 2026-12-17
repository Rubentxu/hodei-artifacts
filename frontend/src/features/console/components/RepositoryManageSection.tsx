/**
 * The management of a repository, inside its own card.
 *
 * The card is the single door of the repository: opening it reads the
 * effective configuration before anything is edited, and the outcomes
 * are claimed only after a re-read confirms them — a save the re-read
 * contradicts is shown as the re-read state, never as saved.
 *
 * The editable fields are the ones the edit contract accepts today:
 * `tags` and `admission` through the configuration PATCH, and the
 * publication freeze through its dedicated operations. Every other
 * served setting is shown read-only with that reason, never hidden.
 * The trusted publishers of the repository live in this same card
 * (HSP-527): who may publish here is read from its own registry, and
 * registering or removing a publisher is confirmed and then judged
 * against a re-read, like every other write of the card.
 *
 * A refusal is a motive, not a dead button: when the service refuses
 * a change with a permission failure, the refused action stops being
 * offered in this card.
 *
 * The configuration read also previews, separately for the tags, the
 * admission and the freeze, whether this principal may ask for each
 * change: an action the preview does not permit is presented without
 * its form, disabled with its reason beside it, and the served values
 * stay visible —reading never needed the permission to write. The
 * preview governs the presentation only, as the promotion preview
 * does: it grants nothing, every write still decides when it is
 * sent, and a payload without a conclusive preview presents every
 * action without authorization.
 */

import { useEffect, useMemo, useRef, useState } from 'react';
import { ChevronDown, ChevronRight } from 'lucide-react';

import { Button } from '@/components/ui/Button';
import { Input } from '@/components/ui/Input';
import { Spinner } from '@/components/ui/Spinner';

import {
  availabilityOfFailure,
  failureOf,
  theServerMessageOf,
} from '../api/errors';
import { deploymentFeatureReason } from '../lib/deploymentFeatures';
import type { Failure } from '../api/errors';
import type {
  ConfigurationAction,
  PatchRepositoryConfigurationBody,
  PublisherSpecBody,
  RepositoryAdmissionDeclaration,
  RepositoryConfiguration,
  RepositoryFreezeDeclaration,
  RepositorySummary,
  TrustedPublisher,
} from '../api/types';
import {
  useCapabilities,
  useDeleteTrustedPublisher,
  useDeploymentFeature,
  useFreezeRepository,
  usePatchRepositoryConfiguration,
  usePutTrustedPublisher,
  useReleaseRepositoryFreeze,
  useRepositoryConfiguration,
  useTrustedPublishers,
} from '../hooks/useConsole';
import { AvailabilityNotice } from './AvailabilityNotice';
import { ConfirmDialog } from './ConfirmDialog';
import { FailureNotice } from './FailureNotice';

/** What a settled write left behind, as the re-read allows saying it. */
interface Outcome {
  kind: 'saved' | 'unconfirmed';
  message: string;
}

/** The settings of a served configuration, when they are an object. */
const settingsOf = (
  data: RepositoryConfiguration | undefined
): Record<string, unknown> | null =>
  data !== undefined &&
  typeof data.settings === 'object' &&
  data.settings !== null &&
  !Array.isArray(data.settings)
    ? (data.settings as Record<string, unknown>)
    : null;

/** A list of strings, when the served value is one. */
const stringListOf = (value: unknown): string[] | null =>
  Array.isArray(value) && value.every(item => typeof item === 'string')
    ? (value as string[])
    : null;

/** The tags the configuration declares, or null when it declares none readable. */
const tagsOf = (settings: Record<string, unknown> | null): string[] | null =>
  settings ? stringListOf(settings.tags) : null;

/** One admission provider, as the served declaration carries it. */
interface AdmissionProvider {
  url: string;
  id: string;
  version: string;
}

/** The admission the configuration declares, in the shape an edit declares. */
interface CurrentAdmission {
  required: string[];
  policy_version?: string;
  provider?: AdmissionProvider;
  budget?: unknown;
  unknownRequired: string[];
}

const MEASURED_REQUIREMENTS = ['integrity', 'scan'] as const;

/** The admission declaration, or null when none is declared; malformed stays malformed. */
const admissionOf = (
  settings: Record<string, unknown> | null
): { current: CurrentAdmission | null; malformed: boolean } => {
  if (!settings || settings.admission === undefined) {
    return { current: null, malformed: false };
  }
  const declared = settings.admission;
  if (
    typeof declared !== 'object' ||
    declared === null ||
    Array.isArray(declared)
  ) {
    return { current: null, malformed: true };
  }
  const record = declared as Record<string, unknown>;
  const required = stringListOf(record.required);
  if (!required) return { current: null, malformed: true };
  let provider: AdmissionProvider | undefined;
  if (record.provider !== undefined && record.provider !== null) {
    if (typeof record.provider !== 'object' || Array.isArray(record.provider)) {
      return { current: null, malformed: true };
    }
    const candidate = record.provider as Record<string, unknown>;
    if (
      typeof candidate.url !== 'string' ||
      typeof candidate.id !== 'string' ||
      typeof candidate.version !== 'string'
    ) {
      return { current: null, malformed: true };
    }
    provider = {
      url: candidate.url,
      id: candidate.id,
      version: candidate.version,
    };
  }
  return {
    current: {
      required,
      ...(typeof record.policy_version === 'string'
        ? { policy_version: record.policy_version }
        : {}),
      ...(provider ? { provider } : {}),
      ...(record.budget !== undefined ? { budget: record.budget } : {}),
      unknownRequired: required.filter(
        requirement =>
          !(MEASURED_REQUIREMENTS as readonly string[]).includes(requirement)
      ),
    },
    malformed: false,
  };
};

/** The freeze the configuration declares, or null when none is declared. */
const freezeOf = (
  settings: Record<string, unknown> | null
): { current: RepositoryFreezeDeclaration | null; malformed: boolean } => {
  if (!settings || settings.freeze === undefined) {
    return { current: null, malformed: false };
  }
  const declared = settings.freeze;
  if (
    typeof declared !== 'object' ||
    declared === null ||
    Array.isArray(declared)
  ) {
    return { current: null, malformed: true };
  }
  const record = declared as Record<string, unknown>;
  if (typeof record.scope !== 'string' || typeof record.reason !== 'string') {
    return { current: null, malformed: true };
  }
  return {
    current: {
      scope: record.scope,
      reason: record.reason,
      ...(typeof record.until === 'string' ? { until: record.until } : {}),
    },
    malformed: false,
  };
};

/** The tags of a comma-separated input, trimmed and without empties. */
const parseTagsInput = (value: string): string[] =>
  value
    .split(',')
    .map(tag => tag.trim())
    .filter(tag => tag.length > 0);

/** An RFC 3339 instant as the value of a datetime-local input, in local time. */
const toLocalInputValue = (instant: string): string => {
  const date = new Date(instant);
  if (Number.isNaN(date.getTime())) return '';
  const pad = (part: number): string => String(part).padStart(2, '0');
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
};

/** What a scope blocks, said before it is confirmed. */
const SCOPE_CONSEQUENCES: Record<string, string> = {
  all: 'every publication will be refused',
  existing:
    'changes to what is already published will be refused; new names are still admitted',
};

/** The equality of two JSON values as the service stores them. */
const sameJson = (left: unknown, right: unknown): boolean =>
  JSON.stringify(left) === JSON.stringify(right);

/** The pinned claims of one publisher, absent read as none declared. */
const claimsOf = (
  claims: TrustedPublisher['claims'] | PublisherSpecBody['claims']
): Record<string, string> => claims ?? {};

/** Whether two pinned-claim maps declare exactly the same claims. */
const sameClaims = (
  left: Record<string, string>,
  right: Record<string, string>
): boolean =>
  sameJson(
    Object.fromEntries(
      Object.entries(left).sort(([a], [b]) => a.localeCompare(b))
    ),
    Object.fromEntries(
      Object.entries(right).sort(([a], [b]) => a.localeCompare(b))
    )
  );

/**
 * The pinned claims of the claims input, one `name=value` per line,
 * or the reason the input does not read as claims.
 */
const parseClaimsInput = (
  value: string
): { claims: Record<string, string>; error: string | null } => {
  const claims: Record<string, string> = {};
  for (const rawLine of value.split('\n')) {
    const line = rawLine.trim();
    if (line.length === 0) continue;
    const separator = line.indexOf('=');
    const name = separator > 0 ? line.slice(0, separator).trim() : '';
    const claimValue = separator > 0 ? line.slice(separator + 1).trim() : '';
    if (!name || !claimValue) {
      return {
        claims,
        error: `The pinned claim line "${line}" is not name=value.`,
      };
    }
    if (name in claims) {
      return { claims, error: `The pinned claim "${name}" is declared twice.` };
    }
    claims[name] = claimValue;
  }
  if (Object.keys(claims).length > 8) {
    return { claims, error: 'At most 8 pinned claims can be declared.' };
  }
  return { claims, error: null };
};

/** An identifier as the publisher registry accepts one, in the path. */
const PUBLISHER_ID = /^[A-Za-z0-9._-]+$/;

/** Whether a re-read list shows the binding a registration intended. */
const publisherRegistered = (
  served: readonly TrustedPublisher[],
  id: string,
  spec: PublisherSpecBody
): boolean => {
  const found = served.find(publisher => publisher.id === id);
  return (
    found !== undefined &&
    found.issuer === spec.issuer &&
    found.audience === spec.audience &&
    found.jwks_url === spec.jwks_url &&
    found.subject === spec.subject &&
    sameClaims(claimsOf(found.claims), claimsOf(spec.claims))
  );
};

/** The body of a failed request, when there was one. */
const responseDataOf = (error: unknown): unknown => {
  if (typeof error !== 'object' || error === null) return undefined;
  return (error as { response?: { data?: unknown } }).response?.data;
};

/** What this section says when the registry is full and the server said no motive. */
const PUBLISHER_LIMIT_MESSAGE =
  'This repository has reached the maximum number of trusted publishers. Remove an existing publisher before registering a new one.';

/**
 * What a refused publisher registration says in this section.
 *
 * On this endpoint a 409 never means a duplicate: the service answers
 * it only when the registry already holds the maximum number of
 * trusted publishers and the ID is new — replacing an existing ID
 * never counts against the maximum — and it carries that precise
 * motive as plain text. The generic conflict wording ("It already
 * exists.") would say the opposite of the truth, so a 409 here is
 * read as the specific `limit` failure, with the server motive when
 * it brought one and the quota sentence when it did not. Every other
 * answer keeps the generic translation of `failureOf`, unchanged.
 */
const publisherRegistrationFailureOf = (error: unknown): Failure => {
  const failure = failureOf(error);
  if (failure.status !== 409) return failure;
  return {
    ...failure,
    kind: 'limit',
    message:
      theServerMessageOf(responseDataOf(error)) ?? PUBLISHER_LIMIT_MESSAGE,
  };
};

/**
 * What a failed publisher read says, told apart by availability.
 *
 * A denial, an unconfirmed availability and an absence each get their
 * own motive and next step; only a transient failure offers a retry,
 * because only an interruption can heal by asking again. In every
 * state here no publisher is registered or removed: the form lives
 * only behind a successfully read registry.
 */
const PublishersFailure = ({
  failure,
  onRetry,
  retryPending,
}: {
  failure: Failure;
  onRetry: () => void;
  retryPending: boolean;
}) => {
  const availability = availabilityOfFailure(failure);

  if (availability === 'unknown') {
    return (
      <AvailabilityNotice
        state="unknown"
        title="Trusted publisher availability could not be confirmed"
        motive={`The service answered ${failure.status ?? 'an error'} without declaring trusted publishers unavailable in its capabilities. That answer alone does not prove the service is disabled.`}
        nextStep="Check that this deployment configures trusted publishers, or open this section again once the deployment declares them. No publisher is listed, registered or removed from here in the meantime."
        failure={failure}
        operation="Loading the trusted publishers"
        testId="trusted-publishers-unknown"
      />
    );
  }

  if (availability === 'transient') {
    return (
      <AvailabilityNotice
        state="transient"
        title="The service cannot answer right now"
        motive="The trusted publishers could not be read."
        nextStep="Try again; nothing was registered or removed."
        onRetry={onRetry}
        retryPending={retryPending}
        failure={failure}
        operation="Loading the trusted publishers"
        testId="trusted-publishers-transient"
      />
    );
  }

  if (availability === 'denied') {
    return (
      <div className="flex flex-col gap-2">
        <FailureNotice
          failure={failure}
          operation="Loading the trusted publishers"
        />
        <p className="text-xs text-[var(--hodei-text-muted)]">
          {failure.kind === 'unauthenticated'
            ? 'Sign in again and open the trusted publishers of this repository from here.'
            : 'Your account may not manage trusted publishers for this repository. Ask an administrator; registering and removing publishers is not offered while the service refuses it.'}
        </p>
      </div>
    );
  }

  if (availability === 'absence') {
    return (
      <div className="flex flex-col gap-2">
        <FailureNotice
          failure={failure}
          operation="Loading the trusted publishers"
        />
        <p className="text-xs text-[var(--hodei-text-muted)]">
          The repository was not found under your account, or it does not serve
          trusted publishers. Missing data is not a permission refusal.
        </p>
      </div>
    );
  }

  return (
    <FailureNotice
      failure={failure}
      operation="Loading the trusted publishers"
    />
  );
};

/** A served setting value, as text: scalars plainly, structures as JSON. */
const ServedValue = ({ value }: { value: unknown }) => {
  if (value === null || typeof value !== 'object') {
    return <span>{String(value)}</span>;
  }
  return (
    <pre className="max-h-40 overflow-auto whitespace-pre-wrap break-words text-xs">
      {JSON.stringify(value, null, 2)}
    </pre>
  );
};

/** The outcome of a write, once the re-read has settled what can be claimed. */
const OutcomeNotice = ({ outcome }: { outcome: Outcome | null }) => {
  if (!outcome) return null;
  return (
    <div
      role="status"
      className={
        outcome.kind === 'saved'
          ? 'rounded-md border border-emerald-200 bg-emerald-50 p-3 text-sm text-emerald-900'
          : 'rounded-md border border-[var(--hodei-warning-border)] bg-[var(--hodei-warning-surface)] p-3 text-sm text-[var(--hodei-warning-text)]'
      }
    >
      <p>{outcome.message}</p>
    </div>
  );
};

/**
 * The reason an action is presented without authorization, or null
 * when the preview permits it.
 *
 * Only an explicit `available` preview permits: an absent preview, a
 * malformed one or an unavailable one all present the action without
 * authorization —the unavailable one with the reason the service
 * served, the others with the unchecked reason—, because the absence
 * of a conclusive answer is not a permit.
 */
const permissionReasonOf = (
  action: ConfigurationAction | undefined,
  uncheckedReason: string
): string | null => {
  if (action?.kind === 'available') return null;
  if (
    action?.kind === 'unavailable' &&
    typeof action.reason === 'string' &&
    action.reason.trim().length > 0
  ) {
    return action.reason;
  }
  return uncheckedReason;
};

interface RepositoryManageSectionProps {
  repository: RepositorySummary;
}

/** The section a configuration edit belongs to, for its errors and denials. */
type PatchTarget = 'tags' | 'admission' | 'removeAdmission';

export const RepositoryManageSection = ({
  repository,
}: RepositoryManageSectionProps) => {
  const [open, setOpen] = useState(false);
  const configuration = useRepositoryConfiguration(repository.name, open);
  const patch = usePatchRepositoryConfiguration(repository.name);
  const freeze = useFreezeRepository(repository.name);
  const release = useReleaseRepositoryFreeze(repository.name);
  // The registry only serves raw and Maven 2 repositories; on any other
  // format it answers absence, so the section says so instead of asking.
  const publishersEligible =
    repository.format === 'raw' || repository.format === 'maven2';
  // What this deployment declares about trusted publishers, asked
  // before the registry is read: a declared absence is explained in
  // the section and the registry is never called. Unknown
  // availability (a partial answer, an older deployment, a
  // capabilities failure) keeps the section reading as it did; only
  // the declaration itself closes it.
  const publishersFeature = useDeploymentFeature('trustedPublishers');
  const capabilities = useCapabilities();
  const publishersFeatureReason = deploymentFeatureReason(
    capabilities.data,
    'trustedPublishers'
  );
  const publishersServiceDeclared =
    publishersFeature === 'available' || publishersFeature === 'unknown';
  const publishers = useTrustedPublishers(
    repository.name,
    open && publishersEligible && publishersServiceDeclared
  );
  const putPublisher = usePutTrustedPublisher(repository.name);
  const removePublisher = useDeleteTrustedPublisher(repository.name);

  const [tagsInput, setTagsInput] = useState('');
  const [requireIntegrity, setRequireIntegrity] = useState(false);
  const [requireScan, setRequireScan] = useState(false);
  const [policyVersion, setPolicyVersion] = useState('');
  const [providerUrl, setProviderUrl] = useState('');
  const [providerId, setProviderId] = useState('');
  const [providerVersion, setProviderVersion] = useState('');
  const [freezeScope, setFreezeScope] = useState<'all' | 'existing'>('all');
  const [freezeReason, setFreezeReason] = useState('');
  const [freezeUntil, setFreezeUntil] = useState('');

  const [patchTarget, setPatchTarget] = useState<PatchTarget>('tags');
  const [tagsOutcome, setTagsOutcome] = useState<Outcome | null>(null);
  const [admissionOutcome, setAdmissionOutcome] = useState<Outcome | null>(
    null
  );
  const [freezeOutcome, setFreezeOutcome] = useState<Outcome | null>(null);
  const [tagsDenied, setTagsDenied] = useState(false);
  const [admissionDenied, setAdmissionDenied] = useState(false);
  const [freezeDenied, setFreezeDenied] = useState(false);
  const [freezing, setFreezing] = useState(false);
  const [releasing, setReleasing] = useState(false);
  const [removingAdmission, setRemovingAdmission] = useState(false);

  const [publisherId, setPublisherId] = useState('');
  const [publisherIssuer, setPublisherIssuer] = useState('');
  const [publisherAudience, setPublisherAudience] = useState('');
  const [publisherJwksUrl, setPublisherJwksUrl] = useState('');
  const [publisherSubject, setPublisherSubject] = useState('');
  const [publisherClaims, setPublisherClaims] = useState('');
  const [confirmingPublisher, setConfirmingPublisher] = useState(false);
  const [removingPublisher, setRemovingPublisher] =
    useState<TrustedPublisher | null>(null);
  const [publishersOutcome, setPublishersOutcome] = useState<Outcome | null>(
    null
  );
  const [publishersDenied, setPublishersDenied] = useState(false);

  // The version the forms were last synced from. A re-read that moves
  // the version re-syncs the forms: what is served wins over what was
  // typed against an older read.
  const syncedVersion = useRef<number | null>(null);

  const data = configuration.data;
  const settings = useMemo(() => settingsOf(data), [data]);
  const currentTags = tagsOf(settings);
  const admission = admissionOf(settings);
  const currentFreeze = freezeOf(settings);
  // Each action is governed by its own preview, before anything is
  // edited: a missing or inconclusive preview presents the action
  // without authorization, never with it.
  const tagsPermissionReason = permissionReasonOf(
    data?.actions?.tags,
    'Tags change permission could not be checked.'
  );
  const admissionPermissionReason = permissionReasonOf(
    data?.actions?.admission,
    'Admission change permission could not be checked.'
  );
  const freezePermissionReason = permissionReasonOf(
    data?.actions?.freeze,
    'Freeze permission could not be checked.'
  );

  /** Loads a re-read configuration into the forms, exactly as served. */
  const syncForms = (served: RepositoryConfiguration) => {
    syncedVersion.current = served.version;
    const servedSettings = settingsOf(served);
    setTagsInput((tagsOf(servedSettings) ?? []).join(', '));
    const servedAdmission = admissionOf(servedSettings).current;
    setRequireIntegrity(
      servedAdmission?.required.includes('integrity') ?? false
    );
    setRequireScan(servedAdmission?.required.includes('scan') ?? false);
    setPolicyVersion(servedAdmission?.policy_version ?? '');
    setProviderUrl(servedAdmission?.provider?.url ?? '');
    setProviderId(servedAdmission?.provider?.id ?? '');
    setProviderVersion(servedAdmission?.provider?.version ?? '');
    const servedFreeze = freezeOf(servedSettings).current;
    setFreezeScope(servedFreeze?.scope === 'existing' ? 'existing' : 'all');
    setFreezeReason(servedFreeze?.reason ?? '');
    setFreezeUntil(
      servedFreeze?.until ? toLocalInputValue(servedFreeze.until) : ''
    );
  };

  useEffect(() => {
    if (data && syncedVersion.current !== data.version) {
      syncForms(data);
    }
    // syncForms reads only the served configuration it is handed.
  }, [data]);

  /**
   * Re-reads the configuration after an accepted write and settles what
   * may be claimed: the re-read state, synced into the forms, is the
   * truth the outcome is judged against.
   */
  const settle = async (
    matches: (fresh: RepositoryConfiguration) => boolean,
    savedMessage: string,
    subject: string
  ): Promise<Outcome> => {
    const fresh = await configuration.refetch();
    if (fresh.isError || !fresh.data) {
      return {
        kind: 'unconfirmed',
        message: `${subject} was answered by the service, but the configuration could not be re-read, so its new state is not claimed here.`,
      };
    }
    syncForms(fresh.data);
    if (matches(fresh.data)) {
      return { kind: 'saved', message: savedMessage };
    }
    return {
      kind: 'unconfirmed',
      message: `${subject} was answered by the service, but re-reading the configuration does not show the change. What is shown is the re-read state; the change is not claimed as saved.`,
    };
  };

  /** A refused edit: a permission refusal stops offering the action; a stale one re-reads. */
  const onPatchFailure = async (error: unknown, target: PatchTarget) => {
    const failure = failureOf(error);
    if (failure.kind === 'permission') {
      if (target === 'tags') setTagsDenied(true);
      else setAdmissionDenied(true);
    }
    if (failure.status === 412) {
      const fresh = await configuration.refetch();
      if (fresh.data) syncForms(fresh.data);
    }
  };

  const saveTags = async () => {
    if (!data || tagsPermissionReason !== null) return;
    const parsed = parseTagsInput(tagsInput);
    const intended: string[] | null = parsed.length > 0 ? parsed : null;
    const body: PatchRepositoryConfigurationBody = {
      tags: intended,
      expected_version: data.version,
    };
    setPatchTarget('tags');
    setTagsOutcome(null);
    patch.reset();
    try {
      await patch.mutateAsync(body);
      setTagsOutcome(
        await settle(
          fresh => {
            const served = tagsOf(settingsOf(fresh));
            return intended === null
              ? served === null || served.length === 0
              : sameJson(served, intended);
          },
          'Tags saved. The configuration was re-read and shows the new tags.',
          'The tags edit'
        )
      );
    } catch (error) {
      await onPatchFailure(error, 'tags');
    }
  };

  const intendedAdmission = (): RepositoryAdmissionDeclaration => {
    const required = [
      ...(requireIntegrity ? ['integrity'] : []),
      ...(requireScan ? ['scan'] : []),
    ];
    const providerFields = [providerUrl, providerId, providerVersion].map(
      value => value.trim()
    );
    return {
      required,
      ...(policyVersion.trim() ? { policy_version: policyVersion.trim() } : {}),
      ...(providerFields.some(value => value.length > 0)
        ? {
            provider: {
              url: providerFields[0],
              id: providerFields[1],
              version: providerFields[2],
            },
          }
        : {}),
    };
  };

  const saveAdmission = async () => {
    if (!data || admissionPermissionReason !== null) return;
    const declaration = intendedAdmission();
    setPatchTarget('admission');
    setAdmissionOutcome(null);
    patch.reset();
    try {
      await patch.mutateAsync({
        admission: declaration,
        expected_version: data.version,
      });
      setAdmissionOutcome(
        await settle(
          fresh => {
            const served = admissionOf(settingsOf(fresh)).current;
            return (
              served !== null &&
              sameJson(
                {
                  required: served.required,
                  ...(served.policy_version
                    ? { policy_version: served.policy_version }
                    : {}),
                  ...(served.provider ? { provider: served.provider } : {}),
                },
                declaration
              )
            );
          },
          'Admission saved. The configuration was re-read and shows the new declaration.',
          'The admission edit'
        )
      );
    } catch (error) {
      await onPatchFailure(error, 'admission');
    }
  };

  const removeAdmission = async () => {
    if (!data || admissionPermissionReason !== null) return;
    setPatchTarget('removeAdmission');
    setAdmissionOutcome(null);
    patch.reset();
    try {
      await patch.mutateAsync({
        admission: null,
        expected_version: data.version,
      });
      const outcome = await settle(
        fresh => settingsOf(fresh)?.admission === undefined,
        'Admission removed. The configuration was re-read and confirms no admission is declared.',
        'The admission removal'
      );
      setAdmissionOutcome(outcome);
      setRemovingAdmission(false);
    } catch (error) {
      await onPatchFailure(error, 'removeAdmission');
    }
  };

  /** The freeze declaration the form currently describes. */
  const intendedFreeze = (): RepositoryFreezeDeclaration => ({
    scope: freezeScope,
    reason: freezeReason.trim(),
    ...(freezeUntil && !Number.isNaN(new Date(freezeUntil).getTime())
      ? { until: new Date(freezeUntil).toISOString() }
      : {}),
  });

  const confirmFreeze = async () => {
    if (!data || freezePermissionReason !== null) return;
    const declaration = intendedFreeze();
    setFreezeOutcome(null);
    freeze.reset();
    release.reset();
    try {
      await freeze.mutateAsync({
        declaration,
        expectedVersion: data.version,
      });
      const outcome = await settle(
        fresh => sameJson(freezeOf(settingsOf(fresh)).current, declaration),
        'The repository is frozen. The configuration was re-read and confirms it.',
        'The freeze'
      );
      setFreezeOutcome(outcome);
      setFreezing(false);
    } catch (error) {
      if (failureOf(error).kind === 'permission') setFreezeDenied(true);
      if (failureOf(error).status === 412) {
        const fresh = await configuration.refetch();
        if (fresh.data) syncForms(fresh.data);
      }
      // The dialog stays open and shows the failure, as the other
      // confirmations of the console do.
    }
  };

  const confirmRelease = async () => {
    if (!data || freezePermissionReason !== null) return;
    setFreezeOutcome(null);
    release.reset();
    freeze.reset();
    try {
      await release.mutateAsync(data.version);
      const outcome = await settle(
        fresh => settingsOf(fresh)?.freeze === undefined,
        'The freeze was released. The configuration was re-read and confirms no freeze is declared.',
        'The freeze release'
      );
      setFreezeOutcome(outcome);
      setReleasing(false);
    } catch (error) {
      if (failureOf(error).kind === 'permission') setFreezeDenied(true);
      if (failureOf(error).status === 412) {
        const fresh = await configuration.refetch();
        if (fresh.data) syncForms(fresh.data);
      }
    }
  };

  /**
   * Re-reads the trusted publishers after an accepted write and settles
   * what may be claimed: the re-read registry is the truth the outcome
   * is judged against, exactly as with the configuration above.
   */
  const settlePublishers = async (
    matches: (fresh: readonly TrustedPublisher[]) => boolean,
    savedMessage: string,
    subject: string
  ): Promise<Outcome> => {
    const fresh = await publishers.refetch();
    if (fresh.isError || !fresh.data) {
      return {
        kind: 'unconfirmed',
        message: `${subject} was answered by the service, but the trusted publishers could not be re-read, so its new state is not claimed here.`,
      };
    }
    if (matches(fresh.data)) {
      return { kind: 'saved', message: savedMessage };
    }
    return {
      kind: 'unconfirmed',
      message: `${subject} was answered by the service, but re-reading the trusted publishers does not show the change. What is shown is the re-read state; the change is not claimed as saved.`,
    };
  };

  /** The publisher binding the registration form currently describes. */
  const intendedPublisher = (): PublisherSpecBody => {
    const { claims } = parseClaimsInput(publisherClaims);
    return {
      issuer: publisherIssuer.trim(),
      audience: publisherAudience.trim(),
      jwks_url: publisherJwksUrl.trim(),
      subject: publisherSubject.trim(),
      ...(Object.keys(claims).length > 0 ? { claims } : {}),
    };
  };

  /** Clears the registration form, once a re-read confirmed the binding. */
  const clearPublisherForm = () => {
    setPublisherId('');
    setPublisherIssuer('');
    setPublisherAudience('');
    setPublisherJwksUrl('');
    setPublisherSubject('');
    setPublisherClaims('');
  };

  const confirmRegisterPublisher = async () => {
    const id = publisherId.trim();
    const spec = intendedPublisher();
    setPublishersOutcome(null);
    putPublisher.reset();
    removePublisher.reset();
    try {
      await putPublisher.mutateAsync({ id, body: spec });
      const outcome = await settlePublishers(
        fresh => publisherRegistered(fresh, id, spec),
        'Publisher registered. The trusted publishers were re-read and confirm the binding.',
        'The publisher registration'
      );
      setPublishersOutcome(outcome);
      setConfirmingPublisher(false);
      if (outcome.kind === 'saved') clearPublisherForm();
    } catch (error) {
      if (failureOf(error).kind === 'permission') setPublishersDenied(true);
      // The dialog stays open and shows the failure, as the other
      // confirmations of the console do.
    }
  };

  const confirmRemovePublisher = async () => {
    const target = removingPublisher;
    if (!target) return;
    setPublishersOutcome(null);
    removePublisher.reset();
    putPublisher.reset();
    try {
      await removePublisher.mutateAsync(target.id);
      const outcome = await settlePublishers(
        fresh => !fresh.some(publisher => publisher.id === target.id),
        'Publisher removed. The trusted publishers were re-read and confirm it is gone.',
        'The publisher removal'
      );
      setPublishersOutcome(outcome);
      setRemovingPublisher(null);
    } catch (error) {
      if (failureOf(error).kind === 'permission') setPublishersDenied(true);
    }
  };

  /** Closing the management forgets refusals and outcomes of this opening. */
  const toggleOpen = () => {
    if (open) {
      patch.reset();
      freeze.reset();
      release.reset();
      putPublisher.reset();
      removePublisher.reset();
      setTagsOutcome(null);
      setAdmissionOutcome(null);
      setFreezeOutcome(null);
      setTagsDenied(false);
      setAdmissionDenied(false);
      setFreezeDenied(false);
      setFreezing(false);
      setReleasing(false);
      setRemovingAdmission(false);
      setPublishersOutcome(null);
      setPublishersDenied(false);
      setConfirmingPublisher(false);
      setRemovingPublisher(null);
    }
    setOpen(current => !current);
  };

  const freezeEligible =
    repository.mode === 'hosted' &&
    (repository.format === 'raw' || repository.format === 'npm');

  const publisherClaimsParsed = parseClaimsInput(publisherClaims);
  const publisherFormProblem =
    publisherId.trim().length === 0
      ? 'A publisher ID is required.'
      : publisherId.trim().length > 64 || !PUBLISHER_ID.test(publisherId.trim())
        ? 'The publisher ID must be 1 to 64 characters: letters, digits, dot, underscore or hyphen.'
        : publisherIssuer.trim().length === 0 ||
            publisherAudience.trim().length === 0 ||
            publisherJwksUrl.trim().length === 0 ||
            publisherSubject.trim().length === 0
          ? 'Issuer, audience, JWKS URL and subject are all required.'
          : publisherClaimsParsed.error;
  // The read binding this registration would replace, when the typed ID
  // is already in the registry as read.
  const existingPublisher =
    publishers.data?.find(publisher => publisher.id === publisherId.trim()) ??
    null;

  const parsedTags = parseTagsInput(tagsInput);
  const tagsUnchanged = sameJson(parsedTags, currentTags ?? []);
  const providerPartial =
    [providerUrl, providerId, providerVersion].some(value => value.trim()) &&
    ![providerUrl, providerId, providerVersion].every(value => value.trim());
  const admissionInvalid =
    !requireIntegrity && !requireScan
      ? 'Select at least one required evidence: a declaration that requires nothing would admit everything.'
      : providerPartial
        ? 'Provider URL, ID and version are all required when a provider is declared; leave all three empty for none.'
        : null;
  const admissionUnchanged =
    admission.current !== null &&
    sameJson(
      {
        required: admission.current.required,
        ...(admission.current.policy_version
          ? { policy_version: admission.current.policy_version }
          : {}),
        ...(admission.current.provider
          ? { provider: admission.current.provider }
          : {}),
      },
      intendedAdmission()
    );
  const freezeReasonProblem =
    freezeReason.trim().length === 0
      ? 'A reason of 1 to 200 characters is required.'
      : freezeReason.trim().length > 200
        ? 'The reason is longer than 200 characters.'
        : freezeUntil && Number.isNaN(new Date(freezeUntil).getTime())
          ? 'The end instant is not readable.'
          : null;
  const declaredUntil = currentFreeze.current?.until;
  const declaredFreezeActive = declaredUntil
    ? new Date(declaredUntil).getTime() > Date.now()
    : false;
  const patchFailure =
    patch.error && patchTarget !== 'removeAdmission'
      ? failureOf(patch.error)
      : null;

  const otherSettings = settings
    ? Object.entries(settings).filter(
        ([key]) => key !== 'tags' && key !== 'admission' && key !== 'freeze'
      )
    : [];

  return (
    <div className="flex flex-col gap-4">
      <Button
        type="button"
        variant="outline"
        size="sm"
        onClick={toggleOpen}
        aria-expanded={open}
        aria-label={`Manage repository ${repository.name}`}
        data-testid="repository-manage-toggle"
        leftIcon={
          open ? (
            <ChevronDown className="h-3.5 w-3.5" aria-hidden="true" />
          ) : (
            <ChevronRight className="h-3.5 w-3.5" aria-hidden="true" />
          )
        }
      >
        Manage repository
      </Button>

      {open && (
        <div
          className="flex flex-col gap-5 border-t border-[var(--hodei-border)] pt-4"
          aria-label={`Configuration of ${repository.name}`}
          data-testid="repository-manage-panel"
        >
          {configuration.isLoading ? (
            <div
              className="flex items-center gap-2 text-sm text-[var(--hodei-text-muted)]"
              role="status"
            >
              <Spinner />
              <span>Loading the configuration…</span>
            </div>
          ) : configuration.error ? (
            <FailureNotice
              failure={failureOf(configuration.error)}
              operation="Loading the repository configuration"
            />
          ) : data ? (
            <>
              <p className="text-xs text-[var(--hodei-text-muted)]">
                Configuration version {data.version} · Last written{' '}
                {data.updated_at}
              </p>

              <section
                aria-labelledby={`tags-${repository.name}`}
                className="flex flex-col gap-2"
                data-testid="repository-manage-tags-section"
              >
                <h3
                  id={`tags-${repository.name}`}
                  className="text-sm font-semibold text-[var(--hodei-text)]"
                >
                  Tags
                </h3>
                <p className="text-xs text-[var(--hodei-text-muted)]">
                  {currentTags && currentTags.length > 0
                    ? `Current tags: ${currentTags.join(', ')}`
                    : 'No tags are declared.'}
                </p>
                {settings && settings.tags !== undefined && !currentTags && (
                  <div className="flex flex-col gap-1">
                    <p className="text-xs text-[var(--hodei-warning-text)]">
                      The stored tags do not read as a list of tags; saving
                      replaces them:
                    </p>
                    <ServedValue value={settings.tags} />
                  </div>
                )}
                {tagsDenied ? (
                  <div className="flex flex-col gap-2">
                    <FailureNotice
                      failure={
                        patchFailure?.kind === 'permission'
                          ? patchFailure
                          : {
                              kind: 'permission',
                              message: 'You are not allowed to do this.',
                            }
                      }
                      operation="Saving the tags"
                    />
                    <p className="text-xs text-[var(--hodei-text-muted)]">
                      Editing tags is not offered while the service refuses it.
                    </p>
                  </div>
                ) : tagsPermissionReason ? (
                  <div className="flex flex-col gap-2">
                    <div>
                      <Button
                        type="button"
                        size="sm"
                        disabled
                        aria-describedby="repository-manage-tags-permission-reason"
                        data-testid="repository-manage-save-tags"
                      >
                        Save tags
                      </Button>
                    </div>
                    <p
                      id="repository-manage-tags-permission-reason"
                      className="text-xs text-[var(--hodei-text-muted)]"
                      data-testid="repository-manage-tags-permission-reason"
                    >
                      {tagsPermissionReason}
                    </p>
                  </div>
                ) : (
                  <>
                    {patchFailure && patchTarget === 'tags' && (
                      <FailureNotice
                        failure={patchFailure}
                        operation="Saving the tags"
                      />
                    )}
                    <OutcomeNotice outcome={tagsOutcome} />
                    <Input
                      label="Tags (comma-separated)"
                      data-testid="repository-manage-tags-input"
                      value={tagsInput}
                      onChange={event => {
                        setTagsInput(event.target.value);
                        setTagsOutcome(null);
                      }}
                      placeholder="stable, release"
                      helperText="ABAC labels the policies read. Saving replaces the whole list; an empty list clears the tags."
                      disabled={patch.isPending}
                    />
                    <div>
                      <Button
                        type="button"
                        size="sm"
                        onClick={saveTags}
                        isLoading={patch.isPending && patchTarget === 'tags'}
                        disabled={tagsUnchanged || patch.isPending}
                        data-testid="repository-manage-save-tags"
                      >
                        Save tags
                      </Button>
                    </div>
                  </>
                )}
              </section>

              <section
                aria-labelledby={`admission-${repository.name}`}
                className="flex flex-col gap-2 border-t border-[var(--hodei-border)] pt-4"
                data-testid="repository-manage-admission-section"
              >
                <h3
                  id={`admission-${repository.name}`}
                  className="text-sm font-semibold text-[var(--hodei-text)]"
                >
                  Admission
                </h3>
                {admission.current ? (
                  <div className="flex flex-col gap-1 text-xs text-[var(--hodei-text-muted)]">
                    <p>
                      Current admission: requires{' '}
                      {admission.current.required.join(', ')}
                    </p>
                    {admission.current.policy_version && (
                      <p>Policy version: {admission.current.policy_version}</p>
                    )}
                    {admission.current.provider && (
                      <p>
                        Provider: {admission.current.provider.id} (
                        {admission.current.provider.url}, version{' '}
                        {admission.current.provider.version})
                      </p>
                    )}
                    {admission.current.unknownRequired.length > 0 && (
                      <p className="text-[var(--hodei-warning-text)]">
                        Also requires:{' '}
                        {admission.current.unknownRequired.join(', ')} — a
                        requirement the pipeline cannot measure fails closed.
                        Saving replaces the requirement list with the checked
                        evidence.
                      </p>
                    )}
                    {admission.current.budget !== undefined && (
                      <div className="flex flex-col gap-1">
                        <p>
                          Declared budget, read-only here: the editable
                          declaration carries no budget, so saving applies the
                          service defaults.
                        </p>
                        <ServedValue value={admission.current.budget} />
                      </div>
                    )}
                  </div>
                ) : admission.malformed ? (
                  <div className="flex flex-col gap-1">
                    <p className="text-xs text-[var(--hodei-warning-text)]">
                      The stored admission declaration does not read as one;
                      saving a new declaration replaces it:
                    </p>
                    <ServedValue value={settings?.admission} />
                  </div>
                ) : (
                  <p className="text-xs text-[var(--hodei-text-muted)]">
                    No admission is declared.
                  </p>
                )}
                {admissionDenied ? (
                  <div className="flex flex-col gap-2">
                    <FailureNotice
                      failure={
                        patchFailure?.kind === 'permission'
                          ? patchFailure
                          : {
                              kind: 'permission',
                              message: 'You are not allowed to do this.',
                            }
                      }
                      operation="Saving the admission settings"
                    />
                    <p className="text-xs text-[var(--hodei-text-muted)]">
                      Editing admission is not offered while the service refuses
                      it.
                    </p>
                  </div>
                ) : admissionPermissionReason ? (
                  <div className="flex flex-col gap-2">
                    <div className="flex flex-wrap gap-2">
                      <Button
                        type="button"
                        size="sm"
                        disabled
                        aria-describedby="repository-manage-admission-permission-reason"
                        data-testid="repository-manage-save-admission"
                      >
                        Save admission
                      </Button>
                      {(admission.current !== null || admission.malformed) && (
                        <Button
                          type="button"
                          variant="destructive"
                          size="sm"
                          disabled
                          aria-describedby="repository-manage-admission-permission-reason"
                          data-testid="repository-manage-remove-admission"
                        >
                          Remove admission
                        </Button>
                      )}
                    </div>
                    <p
                      id="repository-manage-admission-permission-reason"
                      className="text-xs text-[var(--hodei-text-muted)]"
                      data-testid="repository-manage-admission-permission-reason"
                    >
                      {admissionPermissionReason}
                    </p>
                  </div>
                ) : (
                  <>
                    {patchFailure && patchTarget === 'admission' && (
                      <FailureNotice
                        failure={patchFailure}
                        operation="Saving the admission settings"
                      />
                    )}
                    <OutcomeNotice outcome={admissionOutcome} />
                    <fieldset className="flex flex-col gap-2">
                      <legend className="text-sm font-medium">
                        Required evidence
                      </legend>
                      <label className="flex items-start gap-2 text-sm">
                        <input
                          type="checkbox"
                          data-testid="repository-manage-admission-integrity"
                          checked={requireIntegrity}
                          onChange={event => {
                            setRequireIntegrity(event.target.checked);
                            setAdmissionOutcome(null);
                          }}
                          className="mt-1"
                        />
                        <span>
                          integrity{' '}
                          <span className="text-xs text-[var(--hodei-text-muted)]">
                            — the digest must match its bytes
                          </span>
                        </span>
                      </label>
                      <label className="flex items-start gap-2 text-sm">
                        <input
                          type="checkbox"
                          data-testid="repository-manage-admission-scan"
                          checked={requireScan}
                          onChange={event => {
                            setRequireScan(event.target.checked);
                            setAdmissionOutcome(null);
                          }}
                          className="mt-1"
                        />
                        <span>
                          scan{' '}
                          <span className="text-xs text-[var(--hodei-text-muted)]">
                            — a vulnerability report must hold
                          </span>
                        </span>
                      </label>
                    </fieldset>
                    <Input
                      label="Policy version (optional)"
                      data-testid="repository-manage-admission-policy-version"
                      value={policyVersion}
                      onChange={event => setPolicyVersion(event.target.value)}
                      placeholder="1"
                      helperText="The version of the admission policy; the service default applies when empty."
                      disabled={patch.isPending}
                    />
                    <Input
                      label="Provider URL (optional)"
                      data-testid="repository-manage-admission-provider-url"
                      value={providerUrl}
                      onChange={event => setProviderUrl(event.target.value)}
                      placeholder="https://scanner.example.org/report"
                      helperText="The external evidence provider. Its address must be in the egress allow-list of the service."
                      disabled={patch.isPending}
                    />
                    <Input
                      label="Provider ID"
                      data-testid="repository-manage-admission-provider-id"
                      value={providerId}
                      onChange={event => setProviderId(event.target.value)}
                      placeholder="scanner"
                      disabled={patch.isPending}
                    />
                    <Input
                      label="Provider version"
                      data-testid="repository-manage-admission-provider-version"
                      value={providerVersion}
                      onChange={event => setProviderVersion(event.target.value)}
                      placeholder="7"
                      disabled={patch.isPending}
                    />
                    {admissionInvalid && (
                      <p className="text-xs text-[var(--hodei-warning-text)]">
                        {admissionInvalid}
                      </p>
                    )}
                    <div className="flex flex-wrap gap-2">
                      <Button
                        type="button"
                        size="sm"
                        onClick={saveAdmission}
                        data-testid="repository-manage-save-admission"
                        isLoading={
                          patch.isPending && patchTarget === 'admission'
                        }
                        disabled={
                          admissionInvalid !== null ||
                          admissionUnchanged ||
                          patch.isPending
                        }
                      >
                        Save admission
                      </Button>
                      {(admission.current !== null || admission.malformed) && (
                        <Button
                          type="button"
                          variant="destructive"
                          size="sm"
                          onClick={() => setRemovingAdmission(true)}
                          disabled={patch.isPending}
                          data-testid="repository-manage-remove-admission"
                        >
                          Remove admission
                        </Button>
                      )}
                    </div>
                  </>
                )}
              </section>

              <section
                aria-labelledby={`freeze-${repository.name}`}
                className="flex flex-col gap-2 border-t border-[var(--hodei-border)] pt-4"
                data-testid="repository-manage-freeze-section"
              >
                <h3
                  id={`freeze-${repository.name}`}
                  className="text-sm font-semibold text-[var(--hodei-text)]"
                >
                  Publication freeze
                </h3>
                {currentFreeze.current ? (
                  <div className="flex flex-col gap-1">
                    <p className="text-xs text-[var(--hodei-text-muted)]">
                      Declared freeze: scope {currentFreeze.current.scope} ·
                      Reason: {currentFreeze.current.reason}
                      {currentFreeze.current.until
                        ? ` · until ${currentFreeze.current.until}`
                        : ''}
                    </p>
                    {currentFreeze.current.until ? (
                      <p className="text-xs text-[var(--hodei-text-muted)]">
                        {declaredFreezeActive
                          ? 'Active: it blocks publications until its end instant.'
                          : 'Declared but expired: it no longer blocks publications.'}
                      </p>
                    ) : (
                      <p className="text-xs text-[var(--hodei-text-muted)]">
                        Active: it blocks publications until it is released.
                      </p>
                    )}
                  </div>
                ) : currentFreeze.malformed ? (
                  <div className="flex flex-col gap-1">
                    <p className="text-xs text-[var(--hodei-warning-text)]">
                      The stored freeze declaration does not read as one; a new
                      freeze replaces it:
                    </p>
                    <ServedValue value={settings?.freeze} />
                  </div>
                ) : (
                  <p className="text-xs text-[var(--hodei-text-muted)]">
                    No publication freeze is declared.
                  </p>
                )}
                {!freezeEligible ? (
                  <p className="text-xs text-[var(--hodei-text-muted)]">
                    Freeze changes are only served on hosted raw and npm
                    repositories; this repository is {repository.format}/
                    {repository.mode}, so no freeze action is offered.
                  </p>
                ) : freezeDenied ? (
                  <div className="flex flex-col gap-2">
                    <FailureNotice
                      failure={
                        (freeze.error ?? release.error)
                          ? failureOf(freeze.error ?? release.error)
                          : {
                              kind: 'permission',
                              message: 'You are not allowed to do this.',
                            }
                      }
                      operation="Managing the publication freeze"
                    />
                    <p className="text-xs text-[var(--hodei-text-muted)]">
                      Freezing and releasing the freeze are not offered while
                      the service refuses them.
                    </p>
                  </div>
                ) : freezePermissionReason ? (
                  <div className="flex flex-col gap-2">
                    <div className="flex flex-wrap gap-2">
                      <Button
                        type="button"
                        size="sm"
                        disabled
                        aria-describedby="repository-manage-freeze-permission-reason"
                        data-testid="repository-manage-freeze-button"
                      >
                        Freeze publications
                      </Button>
                      {currentFreeze.current && (
                        <Button
                          type="button"
                          variant="destructive"
                          size="sm"
                          disabled
                          aria-describedby="repository-manage-freeze-permission-reason"
                          data-testid="repository-manage-release-freeze-button"
                        >
                          Release freeze
                        </Button>
                      )}
                    </div>
                    <p
                      id="repository-manage-freeze-permission-reason"
                      className="text-xs text-[var(--hodei-text-muted)]"
                      data-testid="repository-manage-freeze-permission-reason"
                    >
                      {freezePermissionReason}
                    </p>
                  </div>
                ) : (
                  <>
                    <OutcomeNotice outcome={freezeOutcome} />
                    <label className="flex flex-col gap-1 text-sm font-medium">
                      Scope
                      <select
                        data-testid="repository-manage-freeze-scope"
                        value={freezeScope}
                        onChange={event =>
                          setFreezeScope(
                            event.target.value as 'all' | 'existing'
                          )
                        }
                        className="rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text)] px-3 py-2 text-sm"
                      >
                        <option value="all">
                          All publications (every write)
                        </option>
                        <option value="existing">
                          Existing content only (new names admitted)
                        </option>
                      </select>
                    </label>
                    <p className="text-xs text-[var(--hodei-text-muted)]">
                      Scope {freezeScope}: {SCOPE_CONSEQUENCES[freezeScope]}.
                    </p>
                    <Input
                      label="Reason"
                      data-testid="repository-manage-freeze-reason"
                      value={freezeReason}
                      onChange={event => {
                        setFreezeReason(event.target.value);
                        setFreezeOutcome(null);
                      }}
                      placeholder="release audit"
                      helperText="1 to 200 characters. It stays in the operator log."
                      disabled={freeze.isPending || release.isPending}
                    />
                    <Input
                      label="Freeze until (optional)"
                      data-testid="repository-manage-freeze-until"
                      type="datetime-local"
                      value={freezeUntil}
                      onChange={event => setFreezeUntil(event.target.value)}
                      helperText="When the freeze ends by itself. Empty: the freeze lasts until it is released."
                      disabled={freeze.isPending || release.isPending}
                    />
                    {freezeReasonProblem && (
                      <p className="text-xs text-[var(--hodei-warning-text)]">
                        {freezeReasonProblem}
                      </p>
                    )}
                    {currentFreeze.current && (
                      <p className="text-xs text-[var(--hodei-text-muted)]">
                        Declaring again replaces the current freeze.
                      </p>
                    )}
                    <div className="flex flex-wrap gap-2">
                      <Button
                        type="button"
                        size="sm"
                        onClick={() => setFreezing(true)}
                        disabled={freezeReasonProblem !== null}
                        data-testid="repository-manage-freeze-button"
                      >
                        Freeze publications
                      </Button>
                      {currentFreeze.current && (
                        <Button
                          type="button"
                          variant="destructive"
                          size="sm"
                          onClick={() => setReleasing(true)}
                          data-testid="repository-manage-release-freeze-button"
                        >
                          Release freeze
                        </Button>
                      )}
                    </div>
                  </>
                )}
              </section>

              <section
                aria-labelledby={`other-${repository.name}`}
                className="flex flex-col gap-2 border-t border-[var(--hodei-border)] pt-4"
                data-testid="repository-manage-other-settings-section"
              >
                <h3
                  id={`other-${repository.name}`}
                  className="text-sm font-semibold text-[var(--hodei-text)]"
                >
                  Other settings (read-only)
                </h3>
                <p className="text-xs text-[var(--hodei-text-muted)]">
                  The configuration API accepts changes only to tags, admission
                  and freeze. These settings are shown exactly as the service
                  serves them — credential values arrive redacted — and cannot
                  be changed here.
                </p>
                {settings === null ? (
                  <div className="flex flex-col gap-1">
                    <p className="text-xs text-[var(--hodei-text-muted)]">
                      The served settings are not an object:
                    </p>
                    <ServedValue value={data.settings} />
                  </div>
                ) : otherSettings.length === 0 ? (
                  <p className="text-xs text-[var(--hodei-text-muted)]">
                    The service reports no other settings.
                  </p>
                ) : (
                  <dl className="flex flex-col gap-2">
                    {otherSettings.map(([key, value]) => (
                      <div key={key} className="flex flex-col gap-1">
                        <dt className="text-xs font-medium text-[var(--hodei-text)]">
                          {key}
                        </dt>
                        <dd className="text-xs text-[var(--hodei-text-muted)]">
                          <ServedValue value={value} />
                        </dd>
                      </div>
                    ))}
                  </dl>
                )}
              </section>
            </>
          ) : null}

          <section
            aria-labelledby={`publishers-${repository.name}`}
            className="flex flex-col gap-2 border-t border-[var(--hodei-border)] pt-4"
            data-testid="repository-manage-publishers-section"
          >
            <h3
              id={`publishers-${repository.name}`}
              className="text-sm font-semibold text-[var(--hodei-text)]"
            >
              Trusted publishers
            </h3>
            <p className="text-xs text-[var(--hodei-text-muted)]">
              Who can publish in {repository.name} without long-lived
              credentials: each publisher binds one exact OIDC identity to this
              repository, exactly as the registry serves it.
            </p>
            {!publishersEligible ? (
              <p className="text-xs text-[var(--hodei-text-muted)]">
                Trusted publishers are only served on raw and Maven 2
                repositories; this repository is {repository.format}/
                {repository.mode}, so no trusted publisher is listed or offered
                here.
              </p>
            ) : publishersFeature === 'pending' ? (
              <div
                className="flex items-center gap-2 text-sm text-[var(--hodei-text-muted)]"
                role="status"
              >
                <Spinner />
                <span>Checking what this deployment offers…</span>
              </div>
            ) : publishersFeature === 'unavailable' ? (
              <AvailabilityNotice
                state="disabled"
                title="Trusted publishers are not available in this deployment"
                motive={
                  publishersFeatureReason ??
                  'This deployment does not declare trusted publishers as available.'
                }
                nextStep="No publisher is listed, registered or removed from here while the service is unavailable. The rest of this repository's settings remain usable; ask the deployment administrator to configure trusted publishers to manage them here."
                testId="trusted-publishers-service-disabled"
              />
            ) : publishers.isLoading ? (
              <div
                className="flex items-center gap-2 text-sm text-[var(--hodei-text-muted)]"
                role="status"
              >
                <Spinner />
                <span>Loading the trusted publishers…</span>
              </div>
            ) : publishers.data ? (
              <>
                <OutcomeNotice outcome={publishersOutcome} />
                {/* A failed re-read keeps the list already read, beside
                    the notice; writes wait until a re-read succeeds. */}
                {publishers.error && (
                  <PublishersFailure
                    failure={failureOf(publishers.error)}
                    onRetry={() => void publishers.refetch()}
                    retryPending={publishers.isFetching}
                  />
                )}
                {publishersDenied && (
                  <div className="flex flex-col gap-2">
                    <FailureNotice
                      failure={
                        (putPublisher.error ?? removePublisher.error)
                          ? failureOf(
                              putPublisher.error ?? removePublisher.error
                            )
                          : {
                              kind: 'permission',
                              message: 'You are not allowed to do this.',
                            }
                      }
                      operation="Managing the trusted publishers"
                    />
                    <p className="text-xs text-[var(--hodei-text-muted)]">
                      Registering and removing publishers is not offered while
                      the service refuses it.
                    </p>
                  </div>
                )}
                {publishers.data.length === 0 ? (
                  <p className="text-xs text-[var(--hodei-text-muted)]">
                    No trusted publisher is registered for this repository.
                  </p>
                ) : (
                  <ul className="flex flex-col gap-3">
                    {publishers.data.map(publisher => (
                      <li
                        key={publisher.id}
                        className="flex flex-col gap-2 rounded-md border border-[var(--hodei-border)] p-3"
                        data-testid="repository-publisher-item"
                      >
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <p className="text-sm font-semibold text-[var(--hodei-text)]">
                            {publisher.id}
                          </p>
                          {!publishersDenied && !publishers.error && (
                            <Button
                              type="button"
                              variant="destructive"
                              size="sm"
                              aria-label={`Remove publisher ${publisher.id}`}
                              data-testid="repository-publisher-remove"
                              onClick={() => {
                                setRemovingPublisher(publisher);
                                removePublisher.reset();
                              }}
                            >
                              Remove publisher
                            </Button>
                          )}
                        </div>
                        <dl className="flex flex-col gap-1 text-xs">
                          <div>
                            <dt className="inline font-medium text-[var(--hodei-text)]">
                              Issuer{' '}
                            </dt>
                            <dd className="inline break-words text-[var(--hodei-text-muted)]">
                              {publisher.issuer}
                            </dd>
                          </div>
                          <div>
                            <dt className="inline font-medium text-[var(--hodei-text)]">
                              Audience{' '}
                            </dt>
                            <dd className="inline break-words text-[var(--hodei-text-muted)]">
                              {publisher.audience}
                            </dd>
                          </div>
                          <div>
                            <dt className="inline font-medium text-[var(--hodei-text)]">
                              Subject{' '}
                            </dt>
                            <dd className="inline break-words text-[var(--hodei-text-muted)]">
                              {publisher.subject}
                            </dd>
                          </div>
                          <div>
                            <dt className="inline font-medium text-[var(--hodei-text)]">
                              JWKS URL{' '}
                            </dt>
                            <dd className="inline break-words text-[var(--hodei-text-muted)]">
                              {publisher.jwks_url}
                            </dd>
                          </div>
                          {Object.entries(claimsOf(publisher.claims)).length >
                            0 && (
                            <div>
                              <dt className="inline font-medium text-[var(--hodei-text)]">
                                Pinned claims{' '}
                              </dt>
                              <dd className="inline break-words text-[var(--hodei-text-muted)]">
                                {Object.entries(claimsOf(publisher.claims))
                                  .map(([name, value]) => `${name}=${value}`)
                                  .join(', ')}
                              </dd>
                            </div>
                          )}
                          <div>
                            <dt className="inline font-medium text-[var(--hodei-text)]">
                              Account{' '}
                            </dt>
                            <dd className="inline break-words text-[var(--hodei-text-muted)]">
                              {publisher.account}
                            </dd>
                          </div>
                          <div>
                            <dt className="inline font-medium text-[var(--hodei-text)]">
                              Repository{' '}
                            </dt>
                            <dd className="inline break-words text-[var(--hodei-text-muted)]">
                              {publisher.repository}
                            </dd>
                          </div>
                          <div>
                            <dt className="inline font-medium text-[var(--hodei-text)]">
                              Registered by{' '}
                            </dt>
                            <dd className="inline break-words text-[var(--hodei-text-muted)]">
                              {publisher.created_by}
                            </dd>
                          </div>
                          <div>
                            <dt className="inline font-medium text-[var(--hodei-text)]">
                              Created at{' '}
                            </dt>
                            <dd className="inline break-words text-[var(--hodei-text-muted)]">
                              {publisher.created_at}
                            </dd>
                          </div>
                        </dl>
                      </li>
                    ))}
                  </ul>
                )}
                {!publishersDenied && !publishers.error && (
                  <div className="flex flex-col gap-2 border-t border-[var(--hodei-border)] pt-3">
                    <h4 className="text-sm font-medium text-[var(--hodei-text)]">
                      Register a publisher
                    </h4>
                    <p className="text-xs text-[var(--hodei-text-muted)]">
                      The binding is registered under the ID below; using an
                      existing ID replaces its binding.
                    </p>
                    <Input
                      label="Publisher ID"
                      data-testid="repository-publisher-id-input"
                      value={publisherId}
                      onChange={event => {
                        setPublisherId(event.target.value);
                        setPublishersOutcome(null);
                      }}
                      placeholder="ci-release"
                      helperText="1 to 64 characters: letters, digits, dot, underscore or hyphen."
                      disabled={
                        putPublisher.isPending || removePublisher.isPending
                      }
                    />
                    <Input
                      label="Issuer"
                      data-testid="repository-publisher-issuer-input"
                      value={publisherIssuer}
                      onChange={event => {
                        setPublisherIssuer(event.target.value);
                        setPublishersOutcome(null);
                      }}
                      placeholder="https://token.actions.githubusercontent.com"
                      helperText="The exact iss the token must carry."
                      disabled={
                        putPublisher.isPending || removePublisher.isPending
                      }
                    />
                    <Input
                      label="Audience"
                      data-testid="repository-publisher-audience-input"
                      value={publisherAudience}
                      onChange={event => {
                        setPublisherAudience(event.target.value);
                        setPublishersOutcome(null);
                      }}
                      placeholder="hodei"
                      helperText="The exact aud the token must carry."
                      disabled={
                        putPublisher.isPending || removePublisher.isPending
                      }
                    />
                    <Input
                      label="JWKS URL"
                      data-testid="repository-publisher-jwks-url-input"
                      value={publisherJwksUrl}
                      onChange={event => {
                        setPublisherJwksUrl(event.target.value);
                        setPublishersOutcome(null);
                      }}
                      placeholder="https://token.actions.githubusercontent.com/.well-known/jwks.json"
                      helperText="Where the issuer keys are fetched from, through the egress of the service."
                      disabled={
                        putPublisher.isPending || removePublisher.isPending
                      }
                    />
                    <Input
                      label="Subject"
                      data-testid="repository-publisher-subject-input"
                      value={publisherSubject}
                      onChange={event => {
                        setPublisherSubject(event.target.value);
                        setPublishersOutcome(null);
                      }}
                      placeholder="repo:owner/repo:ref:refs/tags/v1"
                      helperText="The exact sub the token must carry."
                      disabled={
                        putPublisher.isPending || removePublisher.isPending
                      }
                    />
                    <div className="flex flex-col gap-1">
                      <label
                        htmlFor={`publisher-claims-${repository.name}`}
                        className="text-sm font-medium text-[var(--hodei-text)]"
                      >
                        Pinned claims (optional)
                      </label>
                      <textarea
                        id={`publisher-claims-${repository.name}`}
                        data-testid="repository-publisher-claims-input"
                        value={publisherClaims}
                        onChange={event => {
                          setPublisherClaims(event.target.value);
                          setPublishersOutcome(null);
                        }}
                        rows={3}
                        placeholder="ref=refs/heads/main"
                        className="block w-full rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] px-3 py-2 text-sm text-[var(--hodei-text)] shadow-sm disabled:bg-[var(--hodei-surface-muted)] disabled:text-[var(--hodei-text-muted)]"
                        disabled={
                          putPublisher.isPending || removePublisher.isPending
                        }
                      />
                      <p className="text-xs text-[var(--hodei-text-muted)]">
                        One per line as name=value: further claims the token
                        must carry with exactly these values. Empty: none.
                      </p>
                    </div>
                    {publisherFormProblem && (
                      <p className="text-xs text-[var(--hodei-warning-text)]">
                        {publisherFormProblem}
                      </p>
                    )}
                    <div>
                      <Button
                        type="button"
                        size="sm"
                        data-testid="repository-publisher-register-button"
                        onClick={() => {
                          setConfirmingPublisher(true);
                          putPublisher.reset();
                        }}
                        disabled={
                          publisherFormProblem !== null ||
                          putPublisher.isPending ||
                          removePublisher.isPending
                        }
                      >
                        Register publisher
                      </Button>
                    </div>
                  </div>
                )}
              </>
            ) : publishers.error ? (
              <PublishersFailure
                failure={failureOf(publishers.error)}
                onRetry={() => void publishers.refetch()}
                retryPending={publishers.isFetching}
              />
            ) : null}
          </section>
        </div>
      )}

      <ConfirmDialog
        open={freezing}
        title={`Freeze publications in ${repository.name}`}
        description={`While the freeze is declared on ${repository.name}, ${SCOPE_CONSEQUENCES[freezeScope]}. Reads and downloads are not affected.`}
        confirmLabel="Freeze publications"
        destructive={freezeScope === 'all'}
        pending={freeze.isPending}
        disabled={freezeReasonProblem !== null}
        onClose={() => {
          if (freeze.isPending) return;
          setFreezing(false);
          freeze.reset();
        }}
        onConfirm={confirmFreeze}
      >
        <div className="flex flex-col gap-3">
          <dl className="grid gap-2 rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface-muted)] p-3 text-sm">
            <div>
              <dt className="inline text-[var(--hodei-text-muted)]">
                Repository{' '}
              </dt>
              <dd className="inline font-medium">{repository.name}</dd>
            </div>
            <div>
              <dt className="inline text-[var(--hodei-text-muted)]">Scope </dt>
              <dd className="inline font-medium">{freezeScope}</dd>
            </div>
            <div>
              <dt className="inline text-[var(--hodei-text-muted)]">Reason </dt>
              <dd className="inline font-medium">{freezeReason.trim()}</dd>
            </div>
            {intendedFreeze().until && (
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Until{' '}
                </dt>
                <dd className="inline font-medium">{intendedFreeze().until}</dd>
              </div>
            )}
          </dl>
          {freeze.error && (
            <FailureNotice
              failure={failureOf(freeze.error)}
              operation="Freezing the repository"
            />
          )}
        </div>
      </ConfirmDialog>

      <ConfirmDialog
        open={releasing}
        title="Release the publication freeze"
        description={`The publication freeze of ${repository.name} will be released and ${repository.name} will accept publications again.`}
        confirmLabel="Release freeze"
        destructive
        pending={release.isPending}
        onClose={() => {
          if (release.isPending) return;
          setReleasing(false);
          release.reset();
        }}
        onConfirm={confirmRelease}
      >
        <div className="flex flex-col gap-3">
          {currentFreeze.current && (
            <dl className="grid gap-2 rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface-muted)] p-3 text-sm">
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Repository{' '}
                </dt>
                <dd className="inline font-medium">{repository.name}</dd>
              </div>
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Declared scope{' '}
                </dt>
                <dd className="inline font-medium">
                  {currentFreeze.current.scope} (
                  {SCOPE_CONSEQUENCES[currentFreeze.current.scope] ??
                    'as declared'}
                  )
                </dd>
              </div>
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Declared reason{' '}
                </dt>
                <dd className="inline font-medium">
                  {currentFreeze.current.reason}
                </dd>
              </div>
            </dl>
          )}
          {release.error && (
            <FailureNotice
              failure={failureOf(release.error)}
              operation="Releasing the publication freeze"
            />
          )}
        </div>
      </ConfirmDialog>

      <ConfirmDialog
        open={removingAdmission}
        title="Remove admission"
        description={`The evidence admission of ${repository.name} will be removed: publications will no longer be gated by the declared evidence requirements before they are published.`}
        confirmLabel="Remove admission"
        destructive
        pending={patch.isPending && patchTarget === 'removeAdmission'}
        onClose={() => {
          if (patch.isPending) return;
          setRemovingAdmission(false);
          patch.reset();
        }}
        onConfirm={removeAdmission}
      >
        <div className="flex flex-col gap-3">
          {patch.error && patchTarget === 'removeAdmission' && (
            <FailureNotice
              failure={failureOf(patch.error)}
              operation="Removing the admission"
            />
          )}
        </div>
      </ConfirmDialog>

      <ConfirmDialog
        open={confirmingPublisher}
        title={`Register publisher in ${repository.name}`}
        description={`Registering this publisher will let the identity with issuer ${publisherIssuer.trim()} and subject ${publisherSubject.trim()} publish in ${repository.name}.`}
        confirmLabel="Register publisher"
        pending={putPublisher.isPending}
        onClose={() => {
          if (putPublisher.isPending) return;
          setConfirmingPublisher(false);
          putPublisher.reset();
        }}
        onConfirm={confirmRegisterPublisher}
      >
        <div className="flex flex-col gap-3">
          {existingPublisher && (
            <p className="text-xs font-medium text-[var(--hodei-warning-text)]">
              An existing publisher with this ID will be replaced. Its current
              binding is issuer {existingPublisher.issuer}, subject{' '}
              {existingPublisher.subject}.
            </p>
          )}
          <dl className="grid gap-2 rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface-muted)] p-3 text-sm">
            <div>
              <dt className="inline text-[var(--hodei-text-muted)]">
                Publisher ID{' '}
              </dt>
              <dd className="inline font-medium">{publisherId.trim()}</dd>
            </div>
            <div>
              <dt className="inline text-[var(--hodei-text-muted)]">Issuer </dt>
              <dd className="inline font-medium">{publisherIssuer.trim()}</dd>
            </div>
            <div>
              <dt className="inline text-[var(--hodei-text-muted)]">
                Audience{' '}
              </dt>
              <dd className="inline font-medium">{publisherAudience.trim()}</dd>
            </div>
            <div>
              <dt className="inline text-[var(--hodei-text-muted)]">
                JWKS URL{' '}
              </dt>
              <dd className="inline font-medium">{publisherJwksUrl.trim()}</dd>
            </div>
            <div>
              <dt className="inline text-[var(--hodei-text-muted)]">
                Subject{' '}
              </dt>
              <dd className="inline font-medium">{publisherSubject.trim()}</dd>
            </div>
            {Object.keys(intendedPublisher().claims ?? {}).length > 0 && (
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Pinned claims{' '}
                </dt>
                <dd className="inline font-medium">
                  {Object.entries(intendedPublisher().claims ?? {})
                    .map(([name, value]) => `${name}=${value}`)
                    .join(', ')}
                </dd>
              </div>
            )}
          </dl>
          {putPublisher.error && (
            <FailureNotice
              failure={publisherRegistrationFailureOf(putPublisher.error)}
              operation="Registering the publisher"
            />
          )}
        </div>
      </ConfirmDialog>

      <ConfirmDialog
        open={removingPublisher !== null}
        title="Remove trusted publisher"
        description={
          removingPublisher
            ? `Removing this publisher means the identity with issuer ${removingPublisher.issuer} and subject ${removingPublisher.subject} will no longer be able to publish in ${repository.name}: publications presenting that token will be refused.`
            : ''
        }
        confirmLabel="Remove publisher"
        destructive
        pending={removePublisher.isPending}
        onClose={() => {
          if (removePublisher.isPending) return;
          setRemovingPublisher(null);
          removePublisher.reset();
        }}
        onConfirm={confirmRemovePublisher}
      >
        <div className="flex flex-col gap-3">
          {removingPublisher && (
            <dl className="grid gap-2 rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface-muted)] p-3 text-sm">
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Publisher ID{' '}
                </dt>
                <dd className="inline font-medium">{removingPublisher.id}</dd>
              </div>
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Issuer{' '}
                </dt>
                <dd className="inline font-medium">
                  {removingPublisher.issuer}
                </dd>
              </div>
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Subject{' '}
                </dt>
                <dd className="inline font-medium">
                  {removingPublisher.subject}
                </dd>
              </div>
              <div>
                <dt className="inline text-[var(--hodei-text-muted)]">
                  Audience{' '}
                </dt>
                <dd className="inline font-medium">
                  {removingPublisher.audience}
                </dd>
              </div>
            </dl>
          )}
          {removePublisher.error && (
            <FailureNotice
              failure={failureOf(removePublisher.error)}
              operation="Removing the publisher"
            />
          )}
        </div>
      </ConfirmDialog>
    </div>
  );
};
