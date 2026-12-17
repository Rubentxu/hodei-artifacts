/**
 * One chronological line out of the observability reads.
 *
 * The question a person brings is "what happened", not "show me table
 * X". So the reads are composed here into a single line, newest first:
 *
 * - audit events are the account-wide spine: the only read that lists
 *   a whole account history, cursor-paginated by the service;
 * - a risk assessment is one fact about one artifact, dated at
 *   `generated_at` — the contract requires the artifact HRN and has no
 *   account-wide list, so it joins the line only when scoped;
 * - a runtime observation is dated at `last_seen_at`, likewise
 *   per-artifact only;
 * - an artifact-usage window is dated at `window_start`, likewise
 *   per exact repository/digest triple only.
 *
 * What cannot be composed is not invented: at account scope the line
 * is the audit history alone, and the per-artifact reads join it when
 * the screen is opened scoped from an artifact's detail. The audit
 * delivery sources carry no per-event source key (an audit event has
 * no source field), so they facet the line as declared queue state
 * beside it, and the event-side facet is each event's own
 * `delivery_state`.
 *
 * Filtering is client-side over the entries actually loaded: the
 * audit contract paginates by cursor and offers no time, entity or
 * action parameter, and the per-artifact reads do not paginate at
 * all. The view says so where the filters are.
 */

import type {
  ArtifactUsage,
  AuditEvent,
  PackageView,
  RiskAssessment,
  RuntimeObservations,
} from '../api/types';

/** The kind of one entry of the line. */
export type ActivityEntryKind = 'audit' | 'risk' | 'runtime' | 'usage';

/** One labelled fact of an entry, stated as the read stated it. */
export interface ActivityFact {
  label: string;
  value: string;
}

/** One entry of the composed line. */
export interface ActivityEntry {
  /** Stable identity within the line. */
  id: string;
  kind: ActivityEntryKind;
  /** When it happened, RFC 3339. */
  at: string;
  title: string;
  facts: readonly ActivityFact[];
  /** Audit only: how the operation ended. */
  result?: string;
  /** Audit only: the delivery state the outbox holds. */
  deliveryState?: string;
  /** Lowercase haystack the text filter matches against. */
  searchText: string;
}

const fact = (label: string, value: string): ActivityFact => ({ label, value });

const haystackOf = (parts: readonly (string | null | undefined)[]): string =>
  parts
    .filter((part): part is string => typeof part === 'string' && part !== '')
    .join(' ')
    .toLowerCase();

/** The audit event as one entry of the line. */
export const auditEntryOf = (event: AuditEvent): ActivityEntry => {
  const facts: ActivityFact[] = [
    fact('Action', event.action),
    fact('Resource', event.resource),
    fact('Actor', event.actor),
    fact('Result', event.result),
    fact('Delivery', event.delivery_state),
    fact('Attempts', String(event.attempts)),
  ];
  if (event.digest !== null) {
    facts.push(fact('Digest', event.digest));
  }
  if (event.last_error !== null) {
    facts.push(fact('Last error', event.last_error));
  }
  if (event.delivered_at !== null) {
    facts.push(fact('Delivered at', event.delivered_at));
  }
  facts.push(fact('Correlation', event.correlation_id));
  return {
    id: `audit:${event.event_id}`,
    kind: 'audit',
    at: event.occurred_at,
    title: event.action,
    facts,
    result: event.result,
    deliveryState: event.delivery_state,
    searchText: haystackOf([
      event.action,
      event.resource,
      event.actor,
      event.result,
      event.delivery_state,
      event.digest,
      event.correlation_id,
      event.last_error,
    ]),
  };
};

/** The risk assessment as one entry, dated when it was read. */
export const riskEntryOf = (risk: RiskAssessment): ActivityEntry => {
  const facts: ActivityFact[] = [
    fact(
      'Dependency',
      `${risk.dependency.state} (${risk.dependency.coverage})`
    ),
    fact(
      'Code reachability',
      `${risk.code_reachability.state} (${risk.code_reachability.coverage})`
    ),
    fact(
      'Exposure',
      risk.exposure.observed === null
        ? `${risk.exposure.state} (${risk.exposure.coverage})`
        : `${risk.exposure.state}: ${risk.exposure.observed}`
    ),
  ];
  const dep = risk.dependency;
  if (dep.criticals !== null) {
    facts.push(fact('Reachable criticals', String(dep.criticals)));
  }
  if (dep.reaching !== null) {
    facts.push(fact('Reaching advisories', String(dep.reaching)));
  }
  if (dep.critical_known !== null) {
    facts.push(fact('Known criticals', String(dep.critical_known)));
  }
  for (const reason of risk.reasons) {
    facts.push(fact(`Reason (${reason.dimension})`, reason.detail));
  }
  return {
    id: `risk:${risk.artifact_hrn}`,
    kind: 'risk',
    at: risk.generated_at,
    title: 'Risk assessment',
    facts,
    searchText: haystackOf([
      'risk',
      risk.artifact_hrn,
      ...facts.map(f => `${f.label} ${f.value}`),
    ]),
  };
};

/** Every listed runtime observation as an entry, dated at its last sight. */
export const runtimeEntriesOf = (view: RuntimeObservations): ActivityEntry[] =>
  view.observations.map(observation => ({
    id: `runtime:${observation.evidence_id}`,
    kind: 'runtime' as const,
    at: observation.last_seen_at,
    title: `${observation.deployment_name} · ${observation.container}`,
    facts: [
      fact('Deployment', observation.deployment_name),
      fact('Container', observation.container),
      fact('Cluster', observation.cluster),
      fact('Namespace', observation.namespace),
      fact('State', observation.state),
      fact('Effective digest', observation.effective_digest),
      fact('Desired image', observation.desired_image),
      fact('First seen', observation.first_seen_at),
      fact(
        'Expiry',
        observation.expired
          ? `expired at ${observation.expires_at}`
          : `asserted until ${observation.expires_at}`
      ),
    ],
    searchText: haystackOf([
      'runtime',
      observation.deployment_name,
      observation.container,
      observation.cluster,
      observation.namespace,
      observation.effective_digest,
      observation.desired_image,
      observation.deployment_hrn,
    ]),
  }));

/** Every usage window as an entry, dated at the window start. */
export const usageEntriesOf = (view: ArtifactUsage): ActivityEntry[] =>
  view.windows.map(window => {
    const at = new Date(window.window_start * 1000).toISOString();
    return {
      id: `usage:${view.repository}@${window.window_start}`,
      kind: 'usage' as const,
      at,
      title: 'Artifact usage window',
      facts: [
        fact('Completed', String(window.completed)),
        fact('Started', String(window.started)),
        fact('Failed', String(window.failed)),
        fact('Cancelled', String(window.cancelled)),
        fact('Authorized', String(window.authorized)),
        fact('Bytes emitted', String(window.bytes_emitted)),
        fact('Cache hits', String(window.cache_hits)),
        fact('Cache misses', String(window.cache_misses)),
      ],
      searchText: haystackOf([
        'usage',
        view.repository,
        view.digest,
        at,
        `completed ${window.completed}`,
      ]),
    };
  });

/**
 * The one line: every entry, newest first. Ties keep the order the
 * kinds were composed in (audit, risk, runtime, usage).
 */
export const mergeChronologically = (
  entries: readonly ActivityEntry[]
): ActivityEntry[] =>
  entries
    .map((entry, index) => ({ entry, index }))
    .sort((a, b) => {
      const byTime = Date.parse(b.entry.at) - Date.parse(a.entry.at);
      return byTime !== 0 ? byTime : a.index - b.index;
    })
    .map(({ entry }) => entry);

/** The filters the line offers, applied to the entries already loaded. */
export interface ActivityFilters {
  kind: ActivityEntryKind | 'all';
  /** Matches action, resource, actor, title or digest, case-insensitively. */
  text: string;
  /** Inclusive lower bound, RFC 3339, when set. */
  from?: string;
  /** Inclusive upper bound, RFC 3339, when set. */
  to?: string;
  /** Audit delivery state; other kinds pass only under `all`. */
  deliveryState: string | 'all';
}

/** Whether one entry survives the filters. */
export const entryMatchesFilters = (
  entry: ActivityEntry,
  filters: ActivityFilters
): boolean => {
  if (filters.kind !== 'all' && entry.kind !== filters.kind) {
    return false;
  }
  const needle = filters.text.trim().toLowerCase();
  if (needle !== '' && !entry.searchText.includes(needle)) {
    return false;
  }
  const at = Date.parse(entry.at);
  if (filters.from && at < Date.parse(filters.from)) {
    return false;
  }
  if (filters.to && at > Date.parse(filters.to)) {
    return false;
  }
  if (
    filters.deliveryState !== 'all' &&
    entry.deliveryState !== filters.deliveryState
  ) {
    return false;
  }
  return true;
};

/** The entries of the line that survive the filters, order preserved. */
export const filterEntries = (
  entries: readonly ActivityEntry[],
  filters: ActivityFilters
): ActivityEntry[] =>
  entries.filter(entry => entryMatchesFilters(entry, filters));

/**
 * The canonical artifact HRN of a package, as the service itself
 * translates repository and digest into the artifact name
 * (`artifact/<repository>/<algorithm>-<hex>` in the repository's
 * region and account). The risk and runtime reads require this exact
 * name; the capsule subject names the repository, not the artifact.
 */
export const artifactHrnForPackage = (asset: PackageView): string | null => {
  const subject = asset.capsule?.profile?.subject;
  if (!subject) {
    // Without the capsule subject there is no region/account to name
    // the artifact by: no canonical name is built, and no scoped
    // activity link is offered for this asset.
    return null;
  }
  const region = subject.region ?? 'global';
  return `hrn:${subject.partition}:${subject.service}:${region}:${subject.account_id}:artifact/${asset.repository}/${asset.digest.algorithm}-${asset.digest.value}`;
};
